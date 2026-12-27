//! Lightweight process and heap memory telemetry.
//!
//! Combines four complementary views so `printstate` can distinguish Rust heap
//! growth, high-frequency allocation churn, macOS CoreFoundation/AppKit
//! allocations (`proc_pid_rusage`), and ECS entity/archetype accumulation:
//!
//! 1. [`TrackingAllocator`]: wraps [`std::alloc::System`] with relaxed atomic
//!    counters (`live_bytes`, `peak_bytes`, `total_allocated_bytes`,
//!    `total_allocations`).
//! 2. [`macos_memory_usage`]: queries the XNU kernel via `proc_pid_rusage` for
//!    the process's `phys_footprint`, peak footprint, and resident set size.

use std::alloc::{GlobalAlloc, Layout, System};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Global allocator wrapper around [`System`] that maintains lock-free atomic
/// counters for live heap usage, high-water mark, and cumulative allocation churn.
pub struct TrackingAllocator;

#[repr(align(64))]
struct CachePadded<T>(T);

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static TOTAL_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static TOTAL_ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
// Kept on its own cache line so rare high-water updates do not contend with
// every allocation/deallocation touching `LIVE_BYTES`.
static PEAK_BYTES: CachePadded<AtomicUsize> = CachePadded(AtomicUsize::new(0));

#[inline]
fn update_peak(live: usize) {
    if live > PEAK_BYTES.0.load(Ordering::Relaxed) {
        PEAK_BYTES.0.fetch_max(live, Ordering::Relaxed);
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: TrackingAllocator = TrackingAllocator;

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let old_size = layout.size();
            if new_size >= old_size {
                let delta = new_size - old_size;
                let prev = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed);
                update_peak(prev.saturating_add(delta));
                TOTAL_ALLOCATED_BYTES.fetch_add(delta as u64, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(old_size - new_size, Ordering::Relaxed);
            }
            TOTAL_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[inline]
fn record_alloc(size: usize) {
    let prev = LIVE_BYTES.fetch_add(size, Ordering::Relaxed);
    update_peak(prev.saturating_add(size));
    TOTAL_ALLOCATED_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    TOTAL_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
}

/// Snapshot of Rust heap allocator counters and OS-level memory footprint.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemorySnapshot {
    /// Current bytes live on the Rust heap.
    pub rust_live_bytes: usize,
    /// Peak bytes ever simultaneously live on the Rust heap.
    pub rust_peak_bytes: usize,
    /// Cumulative bytes allocated on the Rust heap since startup (measures churn).
    pub rust_total_allocated_bytes: u64,
    /// Cumulative number of heap allocations since startup.
    pub rust_total_allocations: u64,
    /// macOS XNU `ri_phys_footprint` (dirty memory across Rust + CF/ObjC/AppKit).
    pub macos_phys_footprint_bytes: u64,
    /// macOS XNU `ri_lifetime_max_phys_footprint`.
    pub macos_peak_footprint_bytes: u64,
    /// macOS XNU `ri_resident_size` (RSS).
    pub macos_resident_bytes: u64,
    /// Current live entity count in the Bevy `World`.
    pub ecs_entities: u32,
}

impl MemorySnapshot {
    /// Captures a point-in-time snapshot of the Rust allocator, macOS kernel
    /// rusage, and current ECS entity count.
    pub fn capture(ecs_entities: u32) -> Self {
        let (phys, peak_phys, rss) = macos_memory_usage().unwrap_or((0, 0, 0));
        let rust_live_bytes = LIVE_BYTES.load(Ordering::Relaxed);
        let rust_peak_bytes = PEAK_BYTES.0.load(Ordering::Relaxed).max(rust_live_bytes);
        Self {
            rust_live_bytes,
            rust_peak_bytes,
            rust_total_allocated_bytes: TOTAL_ALLOCATED_BYTES.load(Ordering::Relaxed),
            rust_total_allocations: TOTAL_ALLOCATIONS.load(Ordering::Relaxed),
            macos_phys_footprint_bytes: phys,
            macos_peak_footprint_bytes: peak_phys,
            macos_resident_bytes: rss,
            ecs_entities,
        }
    }
}

/// Queries macOS kernel `proc_pid_rusage` (`RUSAGE_INFO_V4`) for the current
/// process's `(phys_footprint, lifetime_max_phys_footprint, resident_size)`.
fn macos_memory_usage() -> Option<(u64, u64, u64)> {
    let mut info = MaybeUninit::<libc::rusage_info_v4>::zeroed();
    let pid = unsafe { libc::getpid() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            info.as_mut_ptr().cast::<libc::rusage_info_t>(),
        )
    };
    if rc != 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some((
        info.ri_phys_footprint,
        info.ri_lifetime_max_phys_footprint,
        info.ri_resident_size,
    ))
}

/// Formats a byte count into a compact human-readable string (`KB` or `MB`).
#[allow(clippy::cast_precision_loss)]
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a signed byte delta (`+1.20 MB`, `-42.0 KB`, `0 B`).
#[allow(clippy::cast_precision_loss)]
pub fn format_signed_bytes(delta: i64) -> String {
    if delta == 0 {
        return "0 B".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    format!("{sign}{}", format_bytes(delta.unsigned_abs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocator_tracks_live_and_churn_and_macos_footprint() {
        let before = MemorySnapshot::capture(5);
        // Allocate a 64 KB buffer so it registers above background noise.
        let buf = std::hint::black_box(vec![1_u8; 64 * 1024]);
        let during = MemorySnapshot::capture(5);
        assert!(during.rust_live_bytes > 0);
        assert!(during.rust_peak_bytes >= during.rust_live_bytes);
        assert!(during.rust_total_allocated_bytes >= before.rust_total_allocated_bytes + 64 * 1024);
        assert!(during.rust_total_allocations > before.rust_total_allocations);
        assert!(during.macos_phys_footprint_bytes > 0);
        assert!(during.macos_resident_bytes > 0);
        drop(buf);
    }
}
