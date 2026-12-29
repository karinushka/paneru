//! A window layout as a pure value, in the style of xmonad's `StackSet`: every
//! transform returns a new [`WindowSet`] rather than mutating the one it was
//! given, and records what it did as a [`LayoutOp`] so the host can replay the
//! change against the live layout.
//!
//! Each level is behind an [`Arc`], so cloning is cheap and a transform copies
//! only the spine it touches. `Arc` rather than `Rc` because the value is built
//! on the window manager's thread and handed to the interpreter on another.
//!
//! Only transforms that follow from the layout alone are here (focus,
//! ordering, workspace membership, stacking, floating, width ratios); ops the
//! layout engine decides (centring, equalise, raising a float, ...) stay as
//! imperative `paneru.window.*` verbs instead. The returned tree is a
//! prediction — the layout engine settles the actual geometry.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::types::state::Frame;

/// A window's id, as the accessibility layer reports it.
pub type WinID = i32;

/// What a transform meant, as opposed to what it did to the tree. Replayed
/// against the live world when a handler returns the value carrying it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutOp {
    /// Give `window` the focus.
    Focus(WinID),
    /// Focuses and raises a window with the strip left exactly where it is,
    /// however little of the window that shows: for a client that has just
    /// scrolled the strip there itself.
    FocusInPlace(WinID),
    /// Exchange the two windows' positions in the layout.
    Swap(WinID, WinID),
    /// Send `window` to a virtual workspace, optionally following it there.
    MoveToWorkspace {
        window: WinID,
        workspace: u32,
        follow: bool,
    },
    /// Put `window`'s whole column, a stack with all its windows, into
    /// workspace `workspace` of macOS space `space`: at column `index` (once
    /// the column has left its place, so as it will be numbered afterwards),
    /// or at the end; or, with `onto`, stack a single window (not a multi-window
    /// stack) into that window's column, adopting its width share. A floating
    /// window is tiled as it goes; minimized and hidden windows are refused. A
    /// missing workspace number is created (with `renumber_workspaces`, only
    /// the number right after the last). What workspace is shown stays as it
    /// is; moving the focused window off an active workspace hands focus to a
    /// neighbour.
    Place {
        window: WinID,
        space: u64,
        workspace: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        onto: Option<WinID>,
    },
    /// Show a virtual workspace on its display. With `snap`, it is shown at
    /// once, however `virtual_workspace_animations` is set: for a caller
    /// that has already shown the motion itself, a gesture's own carousel.
    /// With `space`, it is that macOS space's workspace, on the display that
    /// has it, which then becomes the active one; else the active space's.
    /// A workspace already shown on its space is left as it is.
    View {
        workspace: u32,
        #[serde(default)]
        snap: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space: Option<u64>,
    },
    /// Move virtual workspace `workspace` of macOS space `space`, windows and
    /// all, to number `to_workspace` of `to_space`: the same space to reorder
    /// its workspaces, another display's to move it there.
    MoveWorkspace {
        space: u64,
        workspace: u32,
        to_space: u64,
        to_workspace: u32,
    },
    /// Take `window` out of the tiling layout, or put it back in.
    SetFloating { window: WinID, floating: bool },
    /// Let the window manager lay `window` out, or stop doing so.
    SetManaged { window: WinID, managed: bool },
    /// Set the column width `window` occupies, as a fraction of the display.
    SetWidth { window: WinID, ratio: f64 },
    /// Put `window` at an exact frame. Only meaningful for a floating window:
    /// the layout engine owns where a tiled one goes.
    SetFrame { window: WinID, frame: Frame },
    /// Put `window` into `onto`'s column, as a stack entry or a tab.
    Stack {
        window: WinID,
        onto: WinID,
        tabs: bool,
    },
    /// Give `window` a column of its own again.
    Unstack(WinID),
}

impl LayoutOp {
    /// The window this op acts on, if it names one. `None` for ops that act on
    /// a workspace as a whole.
    #[must_use]
    pub fn target(&self) -> Option<WinID> {
        match self {
            LayoutOp::Focus(window)
            | LayoutOp::FocusInPlace(window)
            | LayoutOp::Swap(window, _)
            | LayoutOp::Unstack(window)
            | LayoutOp::MoveToWorkspace { window, .. }
            | LayoutOp::Place { window, .. }
            | LayoutOp::SetFloating { window, .. }
            | LayoutOp::SetManaged { window, .. }
            | LayoutOp::SetWidth { window, .. }
            | LayoutOp::SetFrame { window, .. }
            | LayoutOp::Stack { window, .. } => Some(*window),
            LayoutOp::View { .. } | LayoutOp::MoveWorkspace { .. } => None,
        }
    }
}

/// A rectangle as fractions of a display, in the style of xmonad's
/// `RationalRect`. Proportional rather than absolute, so a scratchpad
/// placement means the same thing on a laptop panel and an external display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RelativeRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl RelativeRect {
    /// Resolves against a display's bounds.
    #[must_use]
    pub fn resolve(self, display: Frame) -> Frame {
        // The clamp is the truncation guard: whatever a script passes lands
        // inside `i32` before the cast, so there is nothing left to truncate.
        #[allow(clippy::cast_possible_truncation)]
        let scale = |fraction: f64, extent: i32| -> i32 {
            let scaled = fraction * f64::from(extent);
            // Saturating rather than wrapping: a script can pass anything.
            if scaled.is_finite() {
                scaled
                    .round()
                    .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
            } else {
                0
            }
        };
        Frame {
            x: display.x + scale(self.x, display.width),
            y: display.y + scale(self.y, display.height),
            width: scale(self.width, display.width).max(1),
            height: scale(self.height, display.height).max(1),
        }
    }
}

/// One link of the recorded op list. A cons list rather than a `Vec` so two
/// values branched off the same parent get independent tails without copying
/// the shared prefix.
#[derive(Debug)]
struct OpNode {
    op: LayoutOp,
    prev: Option<Arc<OpNode>>,
}

/// How a column arranges the windows in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    /// One window filling the column.
    Single,
    /// Windows stacked vertically, all visible.
    Stack,
    /// Windows sharing the column, one visible at a time.
    Tabs,
    /// One window covering the display.
    Fullscreen,
}

/// One window, as a script sees it.
// The four flags are genuinely independent -- a window can be any combination
// of floating, managed, visible and focused -- so there is no enum hiding here.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowRec {
    pub id: WinID,
    pub app_name: String,
    pub bundle_id: String,
    pub title: String,
    /// Accessibility role (e.g. `AXWindow`), when the window reports one.
    pub role: Option<String>,
    /// Accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`), when the
    /// window reports one.
    pub subrole: Option<String>,
    /// Where it is now, in global display coordinates, when known.
    pub frame: Option<Frame>,
    /// Outside the tiling layout, positioned by hand.
    pub floating: bool,
    /// Laid out by the window manager at all.
    pub managed: bool,
    /// More than a sliver of it is actually showing.
    pub visible: bool,
    pub focused: bool,
}

/// One column of a workspace's layout strip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnSet {
    pub kind: ColumnKind,
    /// Width as a fraction of the display, as the layout engine has it.
    pub width_ratio: f64,
    /// Which of `windows` is on top, for tabs and stacks.
    pub selected: usize,
    pub windows: Arc<Vec<WindowRec>>,
}

impl ColumnSet {
    /// A column holding one window.
    #[must_use]
    pub fn single(window: WindowRec, width_ratio: f64) -> Self {
        Self {
            kind: ColumnKind::Single,
            width_ratio,
            selected: 0,
            windows: Arc::new(vec![window]),
        }
    }

    /// The window on top: the only one for a `Single`, the selected one
    /// otherwise.
    #[must_use]
    pub fn top(&self) -> Option<&WindowRec> {
        self.windows
            .get(self.selected)
            .or_else(|| self.windows.first())
    }
}

/// What moving a virtual workspace does to the numbers around it, counted
/// from zero as inside the layout. See [`workspace_move`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceMove {
    /// `(old, new)` for the source space's workspaces whose number changes:
    /// on a reorder, the moved one among them.
    pub source: Vec<(u32, u32)>,
    /// `(old, new)` for the target space's workspaces that make way for it.
    pub target: Vec<(u32, u32)>,
    /// The number the moved workspace ends with.
    pub moved: u32,
    /// The move leaves the source space without a workspace, which every
    /// space keeps: an empty one takes its place.
    pub refill_first: bool,
}

/// Works out moving workspace `from`, of a space with the workspaces
/// numbered `source`, to number `to`: of the same space when `target` is
/// `None`, else of the space with the workspaces numbered `target`. `None` if
/// `from` isn't one of them, or it goes nowhere.
///
/// The numbers are worked out as they are, gaps and all. With
/// `renumber_workspaces` they are closed up afterwards. A reorder onto a number
/// in use shifts the ones between towards where it came from, keeping every
/// number in use. Onto a free number or another space, it takes `to` and
/// shifts any contiguous run starting there up by one.
#[must_use]
pub fn workspace_move(
    source: &[u32],
    from: u32,
    target: Option<&[u32]>,
    to: u32,
) -> Option<WorkspaceMove> {
    if !source.contains(&from) {
        return None;
    }
    let Some(target) = target else {
        if to == from {
            return None;
        }
        if !source.contains(&to) {
            return Some(WorkspaceMove {
                source: vec![(from, to)],
                moved: to,
                ..WorkspaceMove::default()
            });
        }
        let mut slots = source.to_vec();
        slots.sort_unstable();
        slots.dedup();
        let mut order = slots.clone();
        let at = order.iter().position(|&number| number == from)?;
        order.remove(at);
        let at = slots.iter().position(|&number| number == to)?;
        order.insert(at, from);
        return Some(WorkspaceMove {
            source: order
                .into_iter()
                .zip(slots)
                .filter(|(old, new)| old != new)
                .collect(),
            moved: to,
            ..WorkspaceMove::default()
        });
    };
    let mut shifted = Vec::new();
    let mut number = to;
    while target.contains(&number) {
        let next = number.checked_add(1)?;
        shifted.push((number, next));
        number = next;
    }
    Some(WorkspaceMove {
        target: shifted,
        moved: to,
        refill_first: source.iter().all(|&number| number == from),
        ..WorkspaceMove::default()
    })
}

/// Sorts `workspaces` by number and, when `renumbers` is set, closes up gaps
/// within `space` to 1, 2, 3….
fn finalize_space(workspaces: &mut [WorkspaceSet], space: u64, renumbers: bool) {
    workspaces.sort_by_key(|c| (c.native_id, c.number));
    if renumbers {
        let mut next = 0u32;
        for workspace in workspaces.iter_mut() {
            if workspace.native_id == space {
                next += 1;
                workspace.number = next;
            }
        }
    }
}

fn empty_workspace(native_id: u64, active: bool) -> WorkspaceSet {
    WorkspaceSet {
        number: 1,
        native_id,
        active,
        columns: Arc::new(Vec::new()),
        floating: Arc::new(Vec::new()),
    }
}

fn renumber_display_space(display: &mut DisplaySet, space: u64, changes: &[(u32, u32)]) {
    for candidate in Arc::make_mut(&mut display.workspaces) {
        if candidate.native_id != space {
            continue;
        }
        let old = candidate.number.saturating_sub(1);
        if let Some((_, new)) = changes.iter().find(|(from, _)| *from == old) {
            candidate.number = new + 1;
        }
    }
}

fn activate_workspace_neighbour(workspaces: &mut [WorkspaceSet], space: u64, removed: u32) {
    let mut best_before: Option<(u32, usize)> = None;
    let mut best_after: Option<(u32, usize)> = None;
    for (idx, candidate) in workspaces.iter().enumerate() {
        if candidate.native_id != space {
            continue;
        }
        if candidate.number < removed {
            if best_before.is_none_or(|(num, _)| candidate.number > num) {
                best_before = Some((candidate.number, idx));
            }
        } else if candidate.number > removed
            && best_after.is_none_or(|(num, _)| candidate.number < num)
        {
            best_after = Some((candidate.number, idx));
        }
    }
    if let Some((_, idx)) = best_before.or(best_after) {
        workspaces[idx].active = true;
    }
}

/// One virtual workspace: an ordered strip of columns, plus whatever floats
/// above it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSet {
    /// The virtual workspace number a script addresses it by.
    pub number: u32,
    /// The macOS space it lives on.
    pub native_id: u64,
    /// Whether it is the one currently shown on its display.
    pub active: bool,
    pub columns: Arc<Vec<ColumnSet>>,
    pub floating: Arc<Vec<WindowRec>>,
}

impl WorkspaceSet {
    /// Every window on the workspace, tiled first then floating.
    pub fn windows(&self) -> impl Iterator<Item = &WindowRec> {
        self.columns
            .iter()
            .flat_map(|column| column.windows.iter())
            .chain(self.floating.iter())
    }
}

/// One display and the workspaces on it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplaySet {
    pub id: u32,
    pub frame: Frame,
    /// Whether it holds the focus.
    pub active: bool,
    pub workspaces: Arc<Vec<WorkspaceSet>>,
}

/// The whole layout, as a value.
///
/// See the module documentation for what "as a value" buys and what it costs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WindowSet {
    displays: Arc<Vec<DisplaySet>>,
    focused: Option<WinID>,
    /// `renumber_workspaces` is on, so a move closes the numbers up.
    #[serde(default)]
    renumbers: bool,
    /// What has been asked of this value, most recent first. Not part of the
    /// layout: two window sets are equal when they describe the same layout,
    /// however they got there, so this field is excluded from `PartialEq` and
    /// not serialized.
    #[serde(skip)]
    ops: Option<Arc<OpNode>>,
}

impl PartialEq for WindowSet {
    fn eq(&self, other: &Self) -> bool {
        self.displays == other.displays && self.focused == other.focused
    }
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

impl WindowSet {
    /// Builds a window set from an extracted layout.
    #[must_use]
    pub fn new(displays: Vec<DisplaySet>, focused: Option<WinID>) -> Self {
        Self {
            displays: Arc::new(displays),
            focused,
            renumbers: false,
            ops: None,
        }
    }

    /// Whether workspaces are numbered without gaps: `renumber_workspaces`.
    #[must_use]
    pub fn renumbering(mut self, renumbers: bool) -> Self {
        self.renumbers = renumbers;
        self
    }

    #[must_use]
    pub fn displays(&self) -> &[DisplaySet] {
        &self.displays
    }

    /// The focused window's id, if anything is focused.
    #[must_use]
    pub fn focused(&self) -> Option<WinID> {
        self.focused
    }

    /// Every workspace, across every display.
    pub fn workspaces(&self) -> impl Iterator<Item = &WorkspaceSet> {
        self.displays
            .iter()
            .flat_map(|display| display.workspaces.iter())
    }

    /// Every window known to the layout.
    pub fn windows(&self) -> impl Iterator<Item = &WindowRec> {
        self.workspaces().flat_map(WorkspaceSet::windows)
    }

    /// One window by id.
    #[must_use]
    pub fn window(&self, id: WinID) -> Option<&WindowRec> {
        self.windows().find(|window| window.id == id)
    }

    /// The workspace numbered `number`.
    #[must_use]
    pub fn workspace(&self, number: u32) -> Option<&WorkspaceSet> {
        self.workspaces()
            .find(|workspace| workspace.number == number)
    }

    /// The active workspace of the active display — "here", for a script.
    #[must_use]
    pub fn current(&self) -> Option<&WorkspaceSet> {
        self.displays
            .iter()
            .find(|display| display.active)
            .or_else(|| self.displays.first())?
            .workspaces
            .iter()
            .find(|workspace| workspace.active)
    }

    /// The display showing `id`.
    #[must_use]
    pub fn display_of(&self, id: WinID) -> Option<&DisplaySet> {
        self.displays.iter().find(|display| {
            display
                .workspaces
                .iter()
                .any(|workspace| workspace.windows().any(|window| window.id == id))
        })
    }

    /// The workspace holding `id`.
    #[must_use]
    pub fn workspace_of(&self, id: WinID) -> Option<&WorkspaceSet> {
        self.workspaces()
            .find(|workspace| workspace.windows().any(|window| window.id == id))
    }

    /// Which column of its workspace holds `id`, counted from the left.
    #[must_use]
    pub fn column_of(&self, id: WinID) -> Option<usize> {
        let workspace = self.workspace_of(id)?;
        workspace
            .columns
            .iter()
            .position(|column| column.windows.iter().any(|window| window.id == id))
    }

    /// The window one column to the east (right), staying on the workspace.
    #[must_use]
    pub fn east(&self, id: WinID) -> Option<WinID> {
        self.neighbour(id, 1)
    }

    /// The window one column to the west (left), staying on the workspace.
    #[must_use]
    pub fn west(&self, id: WinID) -> Option<WinID> {
        self.neighbour(id, -1)
    }

    /// The next window in the workspace's own order, wrapping at the end.
    #[must_use]
    pub fn next(&self, id: WinID) -> Option<WinID> {
        self.cycle(id, 1)
    }

    /// The previous window in the workspace's own order, wrapping at the start.
    #[must_use]
    pub fn prev(&self, id: WinID) -> Option<WinID> {
        self.cycle(id, -1)
    }

    /// The top window of the column `offset` columns away, if there is one.
    fn neighbour(&self, id: WinID, offset: isize) -> Option<WinID> {
        let workspace = self.workspace_of(id)?;
        let column = self.column_of(id)?;
        let target = usize::try_from(isize::try_from(column).ok()? + offset).ok()?;
        workspace.columns.get(target)?.top().map(|window| window.id)
    }

    /// The window `offset` places away in workspace order, wrapping around.
    fn cycle(&self, id: WinID, offset: isize) -> Option<WinID> {
        let workspace = self.workspace_of(id)?;
        let ids: Vec<WinID> = workspace.windows().map(|window| window.id).collect();
        if ids.is_empty() {
            return None;
        }
        let at = ids.iter().position(|&window| window == id)?;
        let length = isize::try_from(ids.len()).ok()?;
        let index = (isize::try_from(at).ok()? + offset).rem_euclid(length);
        ids.get(usize::try_from(index).ok()?).copied()
    }

    /// The ops recorded on this value, oldest first. This is what the host
    /// replays; an untransformed value yields nothing.
    #[must_use]
    pub fn ops(&self) -> Vec<LayoutOp> {
        let mut ops = Vec::new();
        let mut node = self.ops.as_ref();
        while let Some(current) = node {
            ops.push(current.op);
            node = current.prev.as_ref();
        }
        ops.reverse();
        ops
    }

    /// Whether anything has been asked of this value.
    #[must_use]
    pub fn is_transformed(&self) -> bool {
        self.ops.is_some()
    }
}

// ---------------------------------------------------------------------------
// Transforming
// ---------------------------------------------------------------------------

impl WindowSet {
    /// Returns a copy of `self` with `op` recorded and `edit` applied to the
    /// tree. The engine every transform below is built from: `self` is never
    /// touched, and only the spine `edit` reaches gets copied.
    fn with(&self, op: LayoutOp, edit: impl FnOnce(&mut [DisplaySet])) -> Self {
        let mut next = self.recording(op);
        let displays: &mut Vec<DisplaySet> = Arc::make_mut(&mut next.displays);
        edit(displays);
        next
    }

    /// Records `op` without changing the tree at all — not even copying it.
    fn recording(&self, op: LayoutOp) -> Self {
        Self {
            displays: Arc::clone(&self.displays),
            focused: self.focused,
            renumbers: self.renumbers,
            ops: Some(Arc::new(OpNode {
                op,
                prev: self.ops.clone(),
            })),
        }
    }

    fn focus_with(&self, window: WinID, op: LayoutOp) -> Self {
        let mut next = self.with(op, |displays| {
            mutate_windows(
                displays,
                |record| record.focused != (record.id == window),
                |record| record.focused = record.id == window,
            );
        });
        next.focused = Some(window);
        next
    }

    /// Focuses `window`.
    #[must_use]
    pub fn focus(&self, window: WinID) -> Self {
        self.focus_with(window, LayoutOp::Focus(window))
    }

    /// Focuses `window` without scrolling its strip.
    #[must_use]
    pub fn focus_in_place(&self, window: WinID) -> Self {
        self.focus_with(window, LayoutOp::FocusInPlace(window))
    }

    /// Exchanges two windows' places in the layout. A no-op on the tree if
    /// either is missing, though the intent is still recorded — the host may
    /// well be able to resolve a window this snapshot has already lost.
    #[must_use]
    pub fn swap(&self, first: WinID, second: WinID) -> Self {
        self.with(LayoutOp::Swap(first, second), |displays| {
            let (Some(left), Some(right)) = (
                find_window(displays, first).cloned(),
                find_window(displays, second).cloned(),
            ) else {
                return;
            };
            mutate_windows(
                displays,
                |record| record.id == first || record.id == second,
                |record| {
                    if record.id == first {
                        let focused = record.focused;
                        *record = right.clone();
                        record.focused = focused;
                    } else if record.id == second {
                        let focused = record.focused;
                        *record = left.clone();
                        record.focused = focused;
                    }
                },
            );
        })
    }

    /// Sends `window` to virtual workspace `workspace`, without following it.
    #[must_use]
    pub fn shift(&self, window: WinID, workspace: u32) -> Self {
        self.shift_following(window, workspace, false)
    }

    /// Sends `window` to virtual workspace `workspace`, following it there.
    #[must_use]
    pub fn shift_following(&self, window: WinID, workspace: u32, follow: bool) -> Self {
        self.with(
            LayoutOp::MoveToWorkspace {
                window,
                workspace,
                follow,
            },
            |displays| {
                // Check the destination before lifting the window out, so a
                // missing workspace doesn't lose the window from the tree.
                if !displays.iter().any(|display| {
                    display
                        .workspaces
                        .iter()
                        .any(|candidate| candidate.number == workspace)
                }) {
                    return;
                }
                let Some(record) = take_window(displays, window) else {
                    return;
                };
                if let Some(target) = find_workspace_mut(displays, workspace) {
                    Arc::make_mut(&mut target.columns).push(ColumnSet::single(record, 0.5));
                }
            },
        )
    }

    /// Shows virtual workspace `workspace` on the active display's active space.
    #[must_use]
    pub fn view(&self, workspace: u32) -> Self {
        self.view_on(None, workspace, false)
    }

    /// Shows virtual workspace `workspace` on `space` (or the active display's
    /// active space when `space` is `None`). When `snap` is `true`, the switch
    /// skips virtual workspace animations.
    #[must_use]
    pub fn view_on(&self, space: Option<u64>, workspace: u32, snap: bool) -> Self {
        self.with(
            LayoutOp::View {
                workspace,
                snap,
                space,
            },
            |displays| {
                let target = match space {
                    Some(space) => displays.iter().enumerate().find_map(|(i, display)| {
                        display
                            .workspaces
                            .iter()
                            .any(|candidate| candidate.native_id == space)
                            .then_some((i, space))
                    }),
                    None => displays
                        .iter()
                        .enumerate()
                        .find_map(|(i, display)| {
                            display.active.then(|| {
                                display
                                    .workspaces
                                    .iter()
                                    .find(|candidate| candidate.active)
                                    .or_else(|| display.workspaces.first())
                                    .map(|candidate| (i, candidate.native_id))
                            })?
                        })
                        .or_else(|| {
                            displays.iter().enumerate().find_map(|(i, display)| {
                                display
                                    .workspaces
                                    .iter()
                                    .find(|candidate| candidate.active)
                                    .map(|candidate| (i, candidate.native_id))
                            })
                        }),
                };
                let Some((display_idx, target_space)) = target else {
                    return;
                };
                if !displays[display_idx].workspaces.iter().any(|candidate| {
                    candidate.native_id == target_space && candidate.number == workspace
                }) {
                    return;
                }
                for (i, display) in displays.iter_mut().enumerate() {
                    if i == display_idx {
                        display.active = true;
                        for candidate in Arc::make_mut(&mut display.workspaces) {
                            if candidate.native_id == target_space {
                                candidate.active = candidate.number == workspace;
                            } else if candidate.active {
                                candidate.active = false;
                            }
                        }
                    } else {
                        display.active = false;
                        if display.workspaces.iter().any(|candidate| candidate.active) {
                            for candidate in Arc::make_mut(&mut display.workspaces) {
                                candidate.active = false;
                            }
                        }
                    }
                }
            },
        )
    }

    /// Moves virtual workspace `workspace` of space `space`, windows and all,
    /// to number `to_workspace` of `to_space`, numbered as [`workspace_move`]
    /// says. On another space it arrives hidden, and if it was the one shown,
    /// its old display shows the workspace before it, else the one after.
    #[must_use]
    pub fn move_workspace(
        &self,
        space: u64,
        workspace: u32,
        to_space: u64,
        to_workspace: u32,
    ) -> Self {
        let renumbers = self.renumbers;
        let op = LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        };
        self.with(op, |displays| {
            let on = |space: u64| {
                displays
                    .iter()
                    .position(|d| d.workspaces.iter().any(|c| c.native_id == space))
            };
            let numbers = |display: &DisplaySet, space: u64| -> Vec<u32> {
                display
                    .workspaces
                    .iter()
                    .filter(|c| c.native_id == space)
                    .map(|c| c.number.saturating_sub(1))
                    .collect()
            };
            let (Some(from_display), Some(to_display), Some(from), Some(to)) = (
                on(space),
                on(to_space),
                workspace.checked_sub(1),
                to_workspace.checked_sub(1),
            ) else {
                return;
            };
            if to_space != space && from_display == to_display {
                return;
            }
            let target = (to_space != space).then(|| numbers(&displays[to_display], to_space));
            let Some(plan) = workspace_move(
                &numbers(&displays[from_display], space),
                from,
                target.as_deref(),
                to,
            ) else {
                return;
            };
            if target.is_none() {
                renumber_display_space(&mut displays[from_display], space, &plan.source);
                let workspaces = Arc::make_mut(&mut displays[from_display].workspaces);
                finalize_space(workspaces, space, renumbers);
                return;
            }

            let workspaces = Arc::make_mut(&mut displays[from_display].workspaces);
            let Some(index) = workspaces
                .iter()
                .position(|c| c.native_id == space && c.number == workspace)
            else {
                return;
            };
            let mut moved = workspaces.remove(index);
            let shown = moved.active;
            if plan.refill_first {
                workspaces.push(empty_workspace(space, shown));
            } else if shown {
                activate_workspace_neighbour(workspaces, space, workspace);
            }
            finalize_space(workspaces, space, renumbers);

            renumber_display_space(&mut displays[to_display], to_space, &plan.target);
            moved.active = false;
            moved.native_id = to_space;
            moved.number = plan.moved + 1;
            let workspaces = Arc::make_mut(&mut displays[to_display].workspaces);
            workspaces.push(moved);
            finalize_space(workspaces, to_space, renumbers);
        })
    }

    /// Takes `window` out of the tiling layout, leaving it where it is —
    /// xmonad's `defaultFloating`.
    #[must_use]
    pub fn float(&self, window: WinID) -> Self {
        self.set_floating(window, true)
    }

    /// Takes `window` out of the tiling layout and puts it at `rect` —
    /// xmonad's `customFloating`.
    ///
    /// The fractions are resolved against the display the window is on *in this
    /// snapshot*, so the op carries an absolute frame and the returned tree can
    /// show where the window ended up.
    #[must_use]
    pub fn float_at(&self, window: WinID, rect: RelativeRect) -> Self {
        let display = self
            .display_of(window)
            .or_else(|| self.displays.iter().find(|display| display.active))
            .or_else(|| self.displays.first());
        let Some(frame) = display.map(|display| rect.resolve(display.frame)) else {
            // No display to resolve against; floating alone is still meaningful.
            return self.float(window);
        };
        self.float(window).set_frame(window, frame)
    }

    /// Puts `window` at an exact frame, in global display coordinates.
    #[must_use]
    pub fn set_frame(&self, window: WinID, frame: Frame) -> Self {
        self.with(LayoutOp::SetFrame { window, frame }, |displays| {
            mutate_windows(
                displays,
                |record| record.id == window,
                |record| record.frame = Some(frame),
            );
        })
    }

    /// Puts a floating `window` back into the tiling layout.
    #[must_use]
    pub fn sink(&self, window: WinID) -> Self {
        self.set_floating(window, false)
    }

    fn set_floating(&self, window: WinID, floating: bool) -> Self {
        self.with(LayoutOp::SetFloating { window, floating }, |displays| {
            let Some(mut record) = take_window(displays, window) else {
                return;
            };
            record.floating = floating;
            // The window stays where it was; only which side of the workspace
            // it sits on changes.
            let Some(target) = find_active_workspace_mut(displays) else {
                return;
            };
            if floating {
                Arc::make_mut(&mut target.floating).push(record);
            } else {
                Arc::make_mut(&mut target.columns).push(ColumnSet::single(record, 0.5));
            }
        })
    }

    /// Starts laying `window` out.
    #[must_use]
    pub fn manage(&self, window: WinID) -> Self {
        self.set_managed(window, true)
    }

    /// Stops laying `window` out, leaving it where it is.
    #[must_use]
    pub fn unmanage(&self, window: WinID) -> Self {
        self.set_managed(window, false)
    }

    fn set_managed(&self, window: WinID, managed: bool) -> Self {
        self.with(LayoutOp::SetManaged { window, managed }, |displays| {
            mutate_windows(
                displays,
                |record| record.id == window,
                |record| record.managed = managed,
            );
        })
    }

    /// Sets the width of `window`'s column, as a fraction of the display.
    #[must_use]
    pub fn width(&self, window: WinID, ratio: f64) -> Self {
        self.with(LayoutOp::SetWidth { window, ratio }, |displays| {
            mutate_column_of(displays, window, |column| {
                column.width_ratio = ratio;
            });
        })
    }

    /// Puts `window` into `onto`'s column as a stack entry.
    #[must_use]
    pub fn stack(&self, window: WinID, onto: WinID) -> Self {
        self.stack_as(window, onto, false)
    }

    /// Puts `window` into `onto`'s column as a tab.
    #[must_use]
    pub fn tab(&self, window: WinID, onto: WinID) -> Self {
        self.stack_as(window, onto, true)
    }

    fn stack_as(&self, window: WinID, onto: WinID, tabs: bool) -> Self {
        self.with(LayoutOp::Stack { window, onto, tabs }, |displays| {
            // Same reasoning as `shift`: do not lift the window out unless
            // there is somewhere to put it.
            if find_window(displays, onto).is_none() {
                return;
            }
            let Some(record) = take_window(displays, window) else {
                return;
            };
            mutate_column_of(displays, onto, |column| {
                column.kind = if tabs {
                    ColumnKind::Tabs
                } else {
                    ColumnKind::Stack
                };
                Arc::make_mut(&mut column.windows).push(record);
            });
        })
    }

    /// Gives `window` a column of its own again.
    #[must_use]
    pub fn unstack(&self, window: WinID) -> Self {
        self.with(LayoutOp::Unstack(window), |displays| {
            let Some(record) = take_window(displays, window) else {
                return;
            };
            if let Some(target) = find_active_workspace_mut(displays) {
                Arc::make_mut(&mut target.columns).push(ColumnSet::single(record, 0.5));
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Tree helpers
// ---------------------------------------------------------------------------

/// Visits every window record matching `matches`, checking containment read-only
/// before `Arc::make_mut` so untouched subtrees stay shared.
fn mutate_windows(
    displays: &mut [DisplaySet],
    matches: impl Fn(&WindowRec) -> bool,
    mut visit: impl FnMut(&mut WindowRec),
) {
    for display in displays.iter_mut() {
        if !display
            .workspaces
            .iter()
            .any(|workspace| workspace.windows().any(&matches))
        {
            continue;
        }
        for workspace in Arc::make_mut(&mut display.workspaces) {
            if workspace
                .columns
                .iter()
                .any(|column| column.windows.iter().any(&matches))
            {
                for column in Arc::make_mut(&mut workspace.columns) {
                    if column.windows.iter().any(&matches) {
                        for window in Arc::make_mut(&mut column.windows) {
                            if matches(window) {
                                visit(window);
                            }
                        }
                    }
                }
            }
            if workspace.floating.iter().any(&matches) {
                for window in Arc::make_mut(&mut workspace.floating) {
                    if matches(window) {
                        visit(window);
                    }
                }
            }
        }
    }
}

/// Visits the single column containing `target`, leaving untouched displays and
/// workspaces shared.
fn mutate_column_of(
    displays: &mut [DisplaySet],
    target: WinID,
    visit: impl FnOnce(&mut ColumnSet),
) {
    for display in displays.iter_mut() {
        let Some(ws_idx) = display.workspaces.iter().position(|workspace| {
            workspace
                .columns
                .iter()
                .any(|column| column.windows.iter().any(|record| record.id == target))
        }) else {
            continue;
        };
        let workspace = &mut Arc::make_mut(&mut display.workspaces)[ws_idx];
        let Some(col_idx) = workspace
            .columns
            .iter()
            .position(|column| column.windows.iter().any(|record| record.id == target))
        else {
            return;
        };
        visit(&mut Arc::make_mut(&mut workspace.columns)[col_idx]);
        return;
    }
}

/// Finds a window without copying anything.
fn find_window(displays: &[DisplaySet], id: WinID) -> Option<&WindowRec> {
    displays
        .iter()
        .flat_map(|display| display.workspaces.iter())
        .flat_map(WorkspaceSet::windows)
        .find(|window| window.id == id)
}

/// Finds a workspace by number, copying only the matching display's spine.
fn find_workspace_mut(displays: &mut [DisplaySet], number: u32) -> Option<&mut WorkspaceSet> {
    for display in displays.iter_mut() {
        if let Some(index) = display
            .workspaces
            .iter()
            .position(|workspace| workspace.number == number)
        {
            return Some(&mut Arc::make_mut(&mut display.workspaces)[index]);
        }
    }
    None
}

/// Finds the first active workspace, copying only the matching display's spine.
fn find_active_workspace_mut(displays: &mut [DisplaySet]) -> Option<&mut WorkspaceSet> {
    for display in displays.iter_mut() {
        if let Some(index) = display
            .workspaces
            .iter()
            .position(|workspace| workspace.active)
        {
            return Some(&mut Arc::make_mut(&mut display.workspaces)[index]);
        }
    }
    None
}

/// Removes a window from wherever it is, leaving no empty column behind, and
/// hands it back for the caller to place somewhere else.
fn take_window(displays: &mut [DisplaySet], id: WinID) -> Option<WindowRec> {
    for display in displays.iter_mut() {
        let Some(ws_idx) = display
            .workspaces
            .iter()
            .position(|workspace| workspace.windows().any(|window| window.id == id))
        else {
            continue;
        };
        let workspace = &mut Arc::make_mut(&mut display.workspaces)[ws_idx];
        if let Some((col_idx, at)) = workspace
            .columns
            .iter()
            .enumerate()
            .find_map(|(i, column)| {
                column
                    .windows
                    .iter()
                    .position(|window| window.id == id)
                    .map(|at| (i, at))
            })
        {
            let columns = Arc::make_mut(&mut workspace.columns);
            let windows = Arc::make_mut(&mut columns[col_idx].windows);
            let taken = windows.remove(at);
            if windows.is_empty() {
                columns.remove(col_idx);
            } else {
                let column = &mut columns[col_idx];
                column.selected = column.selected.min(column.windows.len() - 1);
                if column.windows.len() == 1 {
                    column.kind = ColumnKind::Single;
                }
            }
            return Some(taken);
        }
        if let Some(at) = workspace.floating.iter().position(|window| window.id == id) {
            return Some(Arc::make_mut(&mut workspace.floating).remove(at));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: WinID, name: &str) -> WindowRec {
        WindowRec {
            id,
            app_name: name.to_string(),
            bundle_id: format!("com.example.{name}"),
            title: format!("{name} window"),
            role: Some("AXWindow".to_string()),
            subrole: Some("AXStandardWindow".to_string()),
            frame: None,
            floating: false,
            managed: true,
            visible: true,
            focused: false,
        }
    }

    /// One display, two workspaces; workspace 1 is active and holds three
    /// single-window columns, workspace 2 is empty.
    fn fixture() -> WindowSet {
        let columns: Vec<ColumnSet> = [(1, "alpha"), (2, "beta"), (3, "gamma")]
            .into_iter()
            .map(|(id, name)| {
                let mut record = window(id, name);
                record.focused = id == 1;
                ColumnSet::single(record, 0.33)
            })
            .collect();

        WindowSet::new(
            vec![DisplaySet {
                id: 1,
                frame: Frame {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                active: true,
                workspaces: Arc::new(vec![
                    WorkspaceSet {
                        number: 1,
                        native_id: 10,
                        active: true,
                        columns: Arc::new(columns),
                        floating: Arc::new(Vec::new()),
                    },
                    WorkspaceSet {
                        number: 2,
                        native_id: 10,
                        active: false,
                        columns: Arc::new(Vec::new()),
                        floating: Arc::new(Vec::new()),
                    },
                ]),
            }],
            Some(1),
        )
    }

    #[test]
    fn a_fresh_window_set_has_asked_for_nothing() {
        let set = fixture();
        assert_eq!(set.ops(), []);
        assert!(!set.is_transformed());
    }

    #[test]
    fn transforms_leave_the_original_alone() {
        let before = fixture();
        let after = before.focus(3);

        assert_eq!(
            before.focused(),
            Some(1),
            "the original still has its focus"
        );
        assert!(
            before.ops().is_empty(),
            "and has still asked for nothing: {:?}",
            before.ops()
        );
        assert_eq!(after.focused(), Some(3));
        assert_eq!(after.ops(), vec![LayoutOp::Focus(3)]);
        assert!(after.window(3).unwrap().focused);
        assert!(!after.window(1).unwrap().focused);

        let in_place = before.focus_in_place(3);
        assert_eq!(in_place.focused(), Some(3));
        assert_eq!(in_place.ops(), vec![LayoutOp::FocusInPlace(3)]);
        assert!(in_place.window(3).unwrap().focused);
        assert!(!in_place.window(1).unwrap().focused);
    }

    #[test]
    fn chained_transforms_record_in_order() {
        let set = fixture().focus(2).width(2, 0.75).shift(2, 2);
        assert_eq!(
            set.ops(),
            vec![
                LayoutOp::Focus(2),
                LayoutOp::SetWidth {
                    window: 2,
                    ratio: 0.75
                },
                LayoutOp::MoveToWorkspace {
                    window: 2,
                    workspace: 2,
                    follow: false
                },
            ]
        );
    }

    #[test]
    fn branches_do_not_see_each_others_ops() {
        let base = fixture();
        let left = base.focus(2);
        let right = base.focus(3);

        assert_eq!(left.ops(), vec![LayoutOp::Focus(2)]);
        assert_eq!(right.ops(), vec![LayoutOp::Focus(3)]);
        assert_eq!(base.ops(), []);
        assert_eq!(base.focused(), Some(1));
    }

    #[test]
    fn untouched_subtrees_are_shared_not_copied() {
        let base = fixture();
        let clone = base.clone();
        assert!(
            Arc::ptr_eq(&base.displays, &clone.displays),
            "cloning should share, not copy"
        );

        let edited = base.width(1, 0.9);
        let before = &base.displays()[0].workspaces[1];
        let after = &edited.displays()[0].workspaces[1];
        assert_eq!(before, after, "the untouched workspace keeps its contents");
        assert!(
            Arc::ptr_eq(&before.columns, &after.columns),
            "untouched workspace columns should stay shared"
        );
        assert!(
            Arc::ptr_eq(
                &base.displays()[0].workspaces[0].columns[1].windows,
                &edited.displays()[0].workspaces[0].columns[1].windows,
            ),
            "untouched sibling column windows should stay shared"
        );
    }

    #[test]
    fn shift_moves_the_window_between_workspaces() {
        let set = fixture().shift(2, 2);
        assert!(
            set.workspace(1).unwrap().windows().all(|w| w.id != 2),
            "the window has left its old workspace"
        );
        assert!(
            set.workspace(2).unwrap().windows().any(|w| w.id == 2),
            "...and arrived at the new one"
        );
        assert_eq!(
            set.workspace(1).unwrap().columns.len(),
            2,
            "its emptied column is gone"
        );
    }

    #[test]
    fn swap_exchanges_positions_not_focus() {
        let set = fixture().swap(1, 3);
        let workspace = set.workspace(1).unwrap();
        let order: Vec<WinID> = workspace
            .columns
            .iter()
            .filter_map(|column| column.top().map(|window| window.id))
            .collect();
        assert_eq!(order, vec![3, 2, 1]);
        assert_eq!(set.focused(), Some(1), "swapping does not move the focus");
    }

    #[test]
    fn stacking_merges_columns_and_unstacking_splits_them() {
        let stacked = fixture().stack(2, 1);
        let workspace = stacked.workspace(1).unwrap();
        assert_eq!(workspace.columns.len(), 2, "two columns became one");
        assert_eq!(workspace.columns[0].kind, ColumnKind::Stack);
        assert_eq!(workspace.columns[0].windows.len(), 2);

        let split = stacked.unstack(2);
        let workspace = split.workspace(1).unwrap();
        assert_eq!(workspace.columns.len(), 3);
        assert_eq!(
            workspace.columns[0].kind,
            ColumnKind::Single,
            "the column it left is single again"
        );
    }

    #[test]
    fn floating_moves_a_window_off_the_strip_and_back() {
        let floated = fixture().float(2);
        let workspace = floated.workspace(1).unwrap();
        assert_eq!(workspace.columns.len(), 2);
        assert_eq!(workspace.floating.len(), 1);
        assert!(workspace.floating[0].floating);

        let sunk = floated.sink(2);
        let workspace = sunk.workspace(1).unwrap();
        assert_eq!(workspace.columns.len(), 3);
        assert!(workspace.floating.is_empty());
    }

    #[test]
    fn float_at_resolves_fractions_against_the_display() {
        // The fixture's display is 1920x1080 at the origin.
        let set = fixture().float_at(
            2,
            RelativeRect {
                x: 0.25,
                y: 0.5,
                width: 0.5,
                height: 0.25,
            },
        );
        let placed = Frame {
            x: 480,
            y: 540,
            width: 960,
            height: 270,
        };
        assert_eq!(
            set.ops(),
            vec![
                LayoutOp::SetFloating {
                    window: 2,
                    floating: true
                },
                LayoutOp::SetFrame {
                    window: 2,
                    frame: placed
                },
            ],
            "customFloating is float-then-place"
        );
        let window = set.window(2).expect("the window is still there");
        assert_eq!(window.frame, Some(placed));
        assert!(window.floating);
    }

    #[test]
    fn a_relative_rect_is_offset_by_the_display_origin() {
        let second = Frame {
            x: 1920,
            y: -200,
            width: 1000,
            height: 800,
        };
        let full = RelativeRect {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
        assert_eq!(full.resolve(second), second, "a full rect is the display");

        let half = RelativeRect {
            x: 0.5,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        };
        assert_eq!(
            half.resolve(second),
            Frame {
                x: 2420,
                y: -200,
                width: 500,
                height: 800
            }
        );
    }

    #[test]
    fn a_degenerate_rect_still_yields_a_usable_frame() {
        // Scripts can pass anything; a zero-size or non-finite rect must not
        // produce a window that cannot be seen or a panicking cast.
        let display = Frame {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let zero = RelativeRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
        let resolved = zero.resolve(display);
        assert_eq!((resolved.width, resolved.height), (1, 1));

        let nonsense = RelativeRect {
            x: f64::NAN,
            y: f64::INFINITY,
            width: 1e30,
            height: -1.0,
        };
        let resolved = nonsense.resolve(display);
        assert!(resolved.width >= 1 && resolved.height >= 1);
    }

    #[test]
    fn view_switches_which_workspace_is_active() {
        let set = fixture().view(2);
        assert!(!set.workspace(1).unwrap().active);
        assert!(set.workspace(2).unwrap().active);
        assert_eq!(
            set.ops(),
            vec![LayoutOp::View {
                workspace: 2,
                snap: false,
                space: None,
            }]
        );
    }

    #[test]
    fn navigation_follows_the_strip_and_wraps() {
        let set = fixture();
        assert_eq!(set.east(1), Some(2));
        assert_eq!(set.west(2), Some(1));
        assert_eq!(set.west(1), None, "nothing west of the first column");
        assert_eq!(set.next(3), Some(1), "next wraps around");
        assert_eq!(set.prev(1), Some(3), "and so does prev");
    }

    #[test]
    fn lookups_find_where_a_window_lives() {
        let set = fixture();
        assert_eq!(set.column_of(2), Some(1));
        assert_eq!(set.workspace_of(2).map(|w| w.number), Some(1));
        assert_eq!(set.display_of(2).map(|d| d.id), Some(1));
        assert_eq!(set.current().map(|w| w.number), Some(1));
        assert_eq!(set.window(2).map(|w| w.app_name.as_str()), Some("beta"));
        assert_eq!(set.window(99), None);
    }

    #[test]
    fn ops_naming_a_window_expose_it_for_resolution() {
        assert_eq!(LayoutOp::Focus(4).target(), Some(4));
        assert_eq!(LayoutOp::FocusInPlace(4).target(), Some(4));
        assert_eq!(
            LayoutOp::Stack {
                window: 4,
                onto: 5,
                tabs: true
            }
            .target(),
            Some(4)
        );
        assert_eq!(
            LayoutOp::Place {
                window: 4,
                space: 7,
                workspace: 2,
                index: Some(0),
                onto: None,
            }
            .target(),
            Some(4)
        );
        assert_eq!(
            LayoutOp::View {
                workspace: 2,
                snap: false,
                space: None,
            }
            .target(),
            None
        );
        assert_eq!(
            LayoutOp::MoveWorkspace {
                space: 10,
                workspace: 1,
                to_space: 20,
                to_workspace: 1,
            }
            .target(),
            None
        );
    }

    #[test]
    fn shifting_to_a_workspace_the_snapshot_lacks_keeps_the_window() {
        let set = fixture().shift(2, 42);
        assert!(
            set.window(2).is_some(),
            "the window should still be somewhere"
        );
        assert_eq!(set.workspace_of(2).map(|w| w.number), Some(1));
        assert_eq!(
            set.ops(),
            vec![LayoutOp::MoveToWorkspace {
                window: 2,
                workspace: 42,
                follow: false
            }]
        );
    }

    #[test]
    fn stacking_onto_a_window_the_snapshot_lacks_keeps_the_window() {
        let set = fixture().stack(2, 99);
        assert!(
            set.window(2).is_some(),
            "the window should still be somewhere"
        );
        assert_eq!(set.workspace(1).unwrap().columns.len(), 3);
    }

    #[test]
    fn transforming_a_missing_window_still_records_the_intent() {
        let set = fixture().focus(99);
        assert_eq!(set.ops(), vec![LayoutOp::Focus(99)]);
    }

    #[test]
    fn a_reorder_shifts_the_numbers_between() {
        let up = workspace_move(&[0, 1, 2], 2, None, 0).expect("a move");
        assert_eq!(up.source, vec![(2, 0), (0, 1), (1, 2)]);
        assert_eq!((up.moved, up.refill_first), (0, false));

        let down = workspace_move(&[0, 1, 2], 0, None, 2).expect("a move");
        assert_eq!(down.source, vec![(1, 0), (2, 1), (0, 2)]);
        assert_eq!((down.moved, down.refill_first), (2, false));

        // Worked out on the numbers as they are; closed up after.
        let gaps = workspace_move(&[0, 2, 5], 5, None, 2).expect("a move");
        assert_eq!(gaps.source, vec![(5, 2), (2, 5)]);
    }

    #[test]
    fn a_move_to_a_free_number_takes_it() {
        let free = workspace_move(&[0, 1], 1, None, 4).expect("a move");
        assert_eq!(free.source, vec![(1, 4)]);
        assert_eq!((free.moved, free.refill_first), (4, false));
        assert!(
            !workspace_move(&[0, 1], 0, None, 4)
                .expect("a move")
                .refill_first,
            "the space still has one"
        );
        assert!(
            workspace_move(&[0], 0, Some(&[0]), 1)
                .expect("a move")
                .refill_first,
            "the space keeps a workspace"
        );
        assert!(
            !workspace_move(&[0, 1], 0, Some(&[0]), 1)
                .expect("a move")
                .refill_first,
            "the space still has one"
        );
    }

    #[test]
    fn a_move_to_another_space_makes_way_up_to_a_gap() {
        let plan = workspace_move(&[0, 1], 1, Some(&[0, 1, 3]), 1).expect("a move");
        assert_eq!(plan.source, vec![]);
        assert_eq!(plan.target, vec![(1, 2)]);
        assert_eq!((plan.moved, plan.refill_first), (1, false));

        let first = workspace_move(&[0], 0, Some(&[0, 1]), 0).expect("a move");
        assert_eq!(first.target, vec![(0, 1), (1, 2)]);
        assert!(first.refill_first);
    }

    #[test]
    fn a_move_to_nowhere_is_none() {
        assert_eq!(workspace_move(&[0, 1], 3, None, 0), None);
        assert_eq!(workspace_move(&[0, 1], 1, None, 1), None);
    }

    /// Two displays: space 10 with workspace 1 shown, holding windows 1 and 2,
    /// and 2 holding 3; space 20 with an empty workspace 1.
    fn two_displays() -> WindowSet {
        let workspace = |number, native_id, active, windows: &[(WinID, &str)]| WorkspaceSet {
            number,
            native_id,
            active,
            columns: Arc::new(
                windows
                    .iter()
                    .map(|&(id, name)| ColumnSet::single(window(id, name), 0.5))
                    .collect(),
            ),
            floating: Arc::new(Vec::new()),
        };
        let display = |id, x, workspaces| DisplaySet {
            id,
            frame: Frame {
                x,
                y: 0,
                width: 1920,
                height: 1080,
            },
            active: id == 1,
            workspaces: Arc::new(workspaces),
        };
        WindowSet::new(
            vec![
                display(
                    1,
                    0,
                    vec![
                        workspace(1, 10, true, &[(1, "alpha"), (2, "beta")]),
                        workspace(2, 10, false, &[(3, "gamma")]),
                    ],
                ),
                display(2, 1920, vec![workspace(1, 20, false, &[])]),
            ],
            Some(1),
        )
    }

    fn numbers(set: &WindowSet, display: usize) -> Vec<(u32, u64, bool, Vec<WinID>)> {
        set.displays()[display]
            .workspaces
            .iter()
            .map(|workspace| {
                (
                    workspace.number,
                    workspace.native_id,
                    workspace.active,
                    workspace.windows().map(|window| window.id).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn moving_a_workspace_away_leaves_a_gap_unless_renumbered() {
        let set = two_displays().move_workspace(10, 1, 20, 1);
        assert_eq!(numbers(&set, 0), vec![(2, 10, true, vec![3])]);
        let set = two_displays()
            .renumbering(true)
            .move_workspace(10, 1, 20, 1);
        assert_eq!(numbers(&set, 0), vec![(1, 10, true, vec![3])]);
    }

    #[test]
    fn moving_a_workspace_reorders_its_display() {
        let set = two_displays().move_workspace(10, 2, 10, 1);
        assert_eq!(
            numbers(&set, 0),
            vec![(1, 10, false, vec![3]), (2, 10, true, vec![1, 2])]
        );
        assert_eq!(
            set.ops(),
            vec![LayoutOp::MoveWorkspace {
                space: 10,
                workspace: 2,
                to_space: 10,
                to_workspace: 1,
            }]
        );
    }

    #[test]
    fn moving_the_shown_workspace_away_shows_a_neighbour() {
        let set = two_displays().move_workspace(10, 1, 20, 1);
        assert_eq!(numbers(&set, 0), vec![(2, 10, true, vec![3])]);
        assert_eq!(
            numbers(&set, 1),
            vec![(1, 20, false, vec![1, 2]), (2, 20, false, vec![])]
        );
    }

    #[test]
    fn moving_a_workspace_across_spaces_on_the_same_display_leaves_the_snapshot() {
        let mut displays = (*two_displays().displays).clone();
        Arc::make_mut(&mut displays[0].workspaces).push(empty_workspace(11, false));
        let set = WindowSet::new(displays, Some(1));
        let before = numbers(&set, 0);

        let after = set.move_workspace(10, 1, 11, 1);
        assert_eq!(numbers(&after, 0), before);
    }

    #[test]
    fn workspace_move_overflow_returns_none() {
        assert_eq!(workspace_move(&[0], 0, Some(&[u32::MAX]), u32::MAX), None);
    }

    #[test]
    fn view_targets_active_display_active_space_only() {
        let mut displays = (*two_displays().displays).clone();
        // Add a second native Space (11) on display 0 and a second workspace on display 1,
        // and make display 1 active so display 0 must not be picked first.
        Arc::make_mut(&mut displays[0].workspaces).push(empty_workspace(11, false));
        displays[0].active = false;
        Arc::make_mut(&mut displays[0].workspaces)[0].active = false;
        displays[1].active = true;
        Arc::make_mut(&mut displays[1].workspaces)[0].active = true;
        let mut ws2 = empty_workspace(20, false);
        ws2.number = 2;
        Arc::make_mut(&mut displays[1].workspaces).push(ws2);
        let mut other_space_ws2 = empty_workspace(21, false);
        other_space_ws2.number = 2;
        Arc::make_mut(&mut displays[1].workspaces).push(other_space_ws2);

        let after = WindowSet::new(displays, None).view(2);
        assert!(
            after.displays()[0].workspaces.iter().all(|w| !w.active),
            "inactive display 0 must stay untouched"
        );
        let d1: Vec<(u64, u32, bool)> = after.displays()[1]
            .workspaces
            .iter()
            .map(|w| (w.native_id, w.number, w.active))
            .collect();
        assert_eq!(d1, vec![(20, 1, false), (20, 2, true), (21, 2, false)]);
    }

    #[test]
    fn view_on_switches_target_space_and_records_options() {
        let mut displays = (*two_displays().displays).clone();
        let mut ws2 = empty_workspace(20, false);
        ws2.number = 2;
        Arc::make_mut(&mut displays[1].workspaces).push(ws2);

        let after = WindowSet::new(displays, Some(1)).view_on(Some(20), 2, true);
        assert!(!after.displays()[0].active);
        assert!(after.displays()[0].workspaces.iter().all(|w| !w.active));
        assert!(after.displays()[1].active);
        assert_eq!(
            after.displays()[1]
                .workspaces
                .iter()
                .map(|w| (w.number, w.active))
                .collect::<Vec<_>>(),
            vec![(1, false), (2, true)]
        );
        assert_eq!(
            after.ops(),
            vec![LayoutOp::View {
                workspace: 2,
                snap: true,
                space: Some(20),
            }]
        );
    }
}
