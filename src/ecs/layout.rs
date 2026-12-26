use bevy::app::{App, Plugin, Update};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Changed, Has, Or, QueryData, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, resource_exists};
use bevy::ecs::system::{Commands, Local, ParamSet, Populated, Query, Res};
use bevy::math::IRect;
use std::collections::VecDeque;
use stdext::function_name;
use tracing::{Level, instrument, trace};

use crate::config::Config;
use crate::ecs::params::Windows;
use crate::ecs::workspace::{PreviousStripPosition, SnapStripMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, EnsureVisibleMarker, Initializing, LayoutPosition,
    ManualStripOffset, ParkedTabMarker, Position, RepositionMarker, ReshuffleAroundMarker,
    ResizeAnchor, ResizeMarker, Scrolling, SpawnCommandsExt,
};
use crate::errors::{Error, Result};
use crate::manager::{Origin, Size, Window};
use crate::platform::WorkspaceId;
use crate::util::round_px;

/// Resizes every window sharing `entity`'s column (or `entity` alone when not in
/// `strip`) to `width`, records `ratio` as its width share, and clears any
/// `FullWidthMarker`.
pub(crate) fn resize_column_width(
    strip: &LayoutStrip,
    entity: Entity,
    width: i32,
    ratio: f64,
    windows: &Windows,
    commands: &mut Commands,
) {
    let members = strip.column_members(entity);
    if members.is_empty() {
        if let Some(size) = windows.size(entity) {
            commands.resize_entity(entity, size.with_x(width));
        }
        commands.set_width_share(entity, ratio);
        commands.clear_full_width(entity);
    } else {
        for member in members {
            if let Some(size) = windows.size(member) {
                commands.resize_entity(member, size.with_x(width));
            }
            commands.set_width_share(member, ratio);
            commands.clear_full_width(member);
        }
    }
}

/// Copies the top (master) window's `WidthRatio` from `column` onto `targets`.
pub(crate) fn adopt_column_width_share(
    column: &Column,
    targets: impl IntoIterator<Item = Entity>,
    windows: &Windows,
    commands: &mut Commands,
) {
    if let Some(master) = column.top()
        && let Some(share) = windows.width_ratio(master)
    {
        for target in targets {
            commands.set_width_share(target, share);
        }
    }
}

/// The floor every window in a column is packed against. Heights that would
/// starve a sibling below it make [`binpack_heights`] fall back to averaging.
pub(crate) const MIN_WINDOW_HEIGHT: i32 = 200;

pub struct LayoutEventsPlugin;

/// How much of a hidden virtual workspace stays on its own display. Hiding a
/// workspace parks its strip this many pixels inside the display's bottom-right
/// corner, which keeps a small sliver on screen: macOS reassigns a window whose
/// frame has left the display entirely to whichever display it landed on.
pub(crate) const PARKED_STRIP_SLIVER: i32 = 10;

/// A strip, its entity, origin, display, any in-flight target offset, and
/// whether it carries a saved position waiting to be restored by
/// [`crate::ecs::workspace::show_active_workspace`].
/// Shared by [`reshuffle_layout_strip`] and [`ensure_visible_in_strip`].
type StripPlacements<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        Entity,
        &'static Position,
        &'static ChildOf,
        Option<&'static RepositionMarker>,
        Option<&'static Scrolling>,
        Has<PreviousStripPosition>,
    ),
>;

pub(crate) use crate::ecs::params::DisplayViewports;

/// Query data for removing windows from a [`LayoutStrip`] while keeping the
/// focused window stationary on screen when a column to its left disappears.
#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct RemovableStrip {
    pub(crate) entity: Entity,
    pub(crate) strip: &'static mut LayoutStrip,
    pub(crate) position: &'static mut Position,
    pub(crate) reposition: Option<&'static mut RepositionMarker>,
    pub(crate) scrolling: Option<&'static mut Scrolling>,
    pub(crate) child_of: Option<&'static ChildOf>,
    pub(crate) active: Has<ActiveWorkspaceMarker>,
    pub(crate) has_previous_position: Has<PreviousStripPosition>,
    pub(crate) has_manual_offset: Has<ManualStripOffset>,
}

/// Every strip with the placement state needed to compensate its origin after
/// removing a column left of focus.
pub(crate) type RemovableStrips<'w, 's> = Query<'w, 's, RemovableStrip, Without<Window>>;

/// A strip, its entity, its own scroll position (and any in-flight target),
/// whether it's mid-swipe, and its parent display. Used by
/// [`position_layout_windows`] to build each window's [`StripWindowContext`].
type StripsForWindowPositioning<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        Has<Scrolling>,
        &'static ChildOf,
    ),
    With<LayoutStrip>,
>;

/// Windows whose size or target size changed this tick — the strip holding them
/// has to re-run its layout.
type ResizedWindows<'w, 's> =
    Populated<'w, 's, Entity, (Or<(Changed<Bounds>, Changed<ResizeMarker>)>, With<Window>)>;

/// Window frames as the layout writes them: the current origin, the size and
/// slot the layout pass is free to overwrite, and any in-flight resize target.
type WindowFrames<'w, 's> = Query<
    'w,
    's,
    (
        &'static Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
        Option<&'static mut ResizeMarker>,
    ),
    (Without<LayoutStrip>, With<Window>),
>;

/// Windows the layout just assigned a new slot to, with the frame fields that
/// slot has to be translated into.
type RepositionedWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static LayoutPosition,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static ResizeMarker>,
        Has<ParkedTabMarker>,
    ),
    (Changed<LayoutPosition>, With<Window>, Without<LayoutStrip>),
>;

/// Strips whose position or target offset changed this tick.
type MovedStrips<'w, 's> =
    Populated<'w, 's, &'static LayoutStrip, Or<(Changed<Position>, Changed<RepositionMarker>)>>;

/// Windows marked for strip reshuffling, paired with their layout slot.
type ReshuffleMarkers<'w, 's> =
    Populated<'w, 's, (Entity, &'static LayoutPosition), With<ReshuffleAroundMarker>>;

/// Clamp a window origin to the range where it still touches both viewport
/// edges. For an oversized window this range is reversed: from right-aligned
/// to left-aligned, which lets the strip pan across the hidden content.
pub(crate) fn clamp_origin_to_viewport(origin: Origin, size: Size, viewport: IRect) -> Origin {
    let far_edge = viewport.max - size;
    let minimum = viewport.min.min(far_edge);
    let maximum = viewport.min.max(far_edge);
    origin.clamp(minimum, maximum)
}

/// How far a stored width may drift before a [`ManualStripOffset`] counts as
/// stale. `window_resized_update_frame` writes back the OS geometry, which can
/// land a pixel or two off the size the layout asked for.
const SIGNATURE_WIDTH_TOLERANCE: i32 = 2;

/// Fingerprints the shape of a strip for [`ManualStripOffset`]: the ordered
/// column tops with the widths they are heading for.
///
/// Column tops only, so promoting a tab or a stacked window to the front of its
/// column — which happens on every focus event — is not a layout change. Widths
/// from `moving_frame`, so a resize counts once it is requested rather than
/// once per animation frame. Neither depends on the strip's offset, which is
/// the point: scrolling must not invalidate a deliberate placement.
pub(crate) fn strip_signature(strip: &LayoutStrip, windows: &Windows) -> Vec<(Entity, i32)> {
    strip
        .columns()
        .filter_map(Column::top)
        .filter_map(|entity| {
            let width = strip
                .active_tab(entity)
                .and_then(|active| windows.moving_frame(active))
                .or_else(|| windows.moving_frame(entity))?
                .width();
            Some((entity, width))
        })
        .collect()
}

fn signature_matches(current: &[(Entity, i32)], stored: &[(Entity, i32)]) -> bool {
    current.len() == stored.len()
        && current.iter().zip(stored).all(|(now, before)| {
            now.0 == before.0 && (now.1 - before.1).abs() <= SIGNATURE_WIDTH_TOLERANCE
        })
}

/// The strip offset that shows all of a window sitting at `layout` within the
/// strip, starting from `origin` and moving no further than the window's
/// shortfall past a viewport edge. Returns `origin` unchanged when the window
/// already fits.
pub(crate) fn origin_exposing(
    layout: Origin,
    size: Size,
    origin: Origin,
    viewport: IRect,
) -> Origin {
    clamp_origin_to_viewport(layout + origin, size, viewport) - layout
}

/// Computes the strip origin for a window of `size` at `layout` within
/// `viewport`, optionally centering it on `center_x` and enforcing the edge
/// invariant against `edge_clamp_width` when set.
#[must_use]
pub(crate) fn strip_origin_for_window(
    layout: Origin,
    size: Size,
    current_origin: Origin,
    viewport: IRect,
    center_x: Option<i32>,
    edge_clamp_width: Option<i32>,
) -> Origin {
    let mut desired_min = layout + current_origin;
    if let Some(center_x) = center_x {
        desired_min.x = center_x - size.x / 2;
    }
    let clamped_min = clamp_origin_to_viewport(desired_min, size, viewport);
    let mut strip_origin = (clamped_min - layout).with_y(viewport.min.y);

    if let Some(total_strip_width) = edge_clamp_width {
        strip_origin.x = if viewport.width() < total_strip_width {
            strip_origin
                .x
                .clamp(viewport.max.x - total_strip_width, viewport.min.x)
        } else {
            // Strip fits entirely: pin the leftmost window to the left edge.
            viewport.min.x
        };
    }
    strip_origin
}

/// Computes the adjusted strip `x` after removing a column of `removed_width`
/// strictly left of the focused column.
///
/// When `clamp_left` is `true` (neither `auto_center` nor `ManualStripOffset`
/// is active), the result is capped at `viewport_min_x.max(origin_x)` so
/// off-screen columns to the left slide in to fill the gap without opening a
/// new blank gap on the left edge (while never yanking leftward if the strip
/// was already scrolled past `viewport_min_x` via continuous swipe).
#[must_use]
pub(crate) fn shift_origin_after_left_removal(
    origin_x: i32,
    removed_width: i32,
    viewport_min_x: i32,
    clamp_left: bool,
) -> i32 {
    let shifted = origin_x.saturating_add(removed_width);
    if clamp_left {
        shifted.min(viewport_min_x.max(origin_x))
    } else {
        shifted
    }
}

/// Removes `entity` from `strip`, returning the removed column's width when
/// removing `entity` dropped a whole column strictly to the left of `focused`.
pub(crate) fn remove_left_column_width(
    strip: &mut LayoutStrip,
    entity: Entity,
    focused: Option<Entity>,
    windows: &Windows,
) -> Option<i32> {
    let left_width = focused.and_then(|focused| {
        let removed_idx = strip.index_of(entity).ok()?;
        let focused_idx = strip.index_of(focused).ok()?;
        if removed_idx >= focused_idx {
            return None;
        }
        strip
            .get(removed_idx)
            .ok()?
            .window_iter()
            .filter_map(|member| windows.moving_frame(member))
            .map(|frame| frame.width())
            .max()
            .filter(|&width| width > 0)
    });
    let len_before = strip.len();
    strip.remove(entity);
    (strip.len() < len_before).then_some(left_width).flatten()
}

/// Shifts an active strip's origin (and any in-flight reposition/scroll state)
/// rightward by `removed_width` so windows at or right of the focused column
/// stay at the same screen `x`.
pub(crate) fn compensate_left_removal(
    removed_width: i32,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    has_manual_offset: bool,
    viewport_min_x: i32,
    config: &Config,
) {
    let clamp_left = !config.auto_center() && !has_manual_offset;
    position.0.x =
        shift_origin_after_left_removal(position.0.x, removed_width, viewport_min_x, clamp_left);
    if let Some(reposition) = reposition {
        reposition.0.x = shift_origin_after_left_removal(
            reposition.0.x,
            removed_width,
            viewport_min_x,
            clamp_left,
        );
    }
    if let Some(scrolling) = scrolling {
        let shifted = scrolling.position + f64::from(removed_width);
        scrolling.position = if clamp_left {
            shifted.min(f64::from(viewport_min_x).max(scrolling.position))
        } else {
            shifted
        };
    }
}

impl RemovableStripItem<'_, '_> {
    /// Removes `entity` from this strip, shifting the strip's origin when a
    /// whole column left of `focused` disappears from an active, non-parked
    /// strip so the focused window stays at the same screen `x`.
    pub(crate) fn remove_preserving_focus(
        &mut self,
        entity: Entity,
        focused: Option<Entity>,
        windows: &Windows,
        displays: &DisplayViewports,
        config: &Config,
    ) {
        let effective_focused = (self.active && !self.has_previous_position)
            .then_some(focused)
            .flatten();
        if let Some(removed_width) =
            remove_left_column_width(&mut self.strip, entity, effective_focused, windows)
            && let Some(viewport) = displays.viewport_of(self.child_of, config)
        {
            compensate_left_removal(
                removed_width,
                &mut self.position,
                self.reposition.as_deref_mut(),
                self.scrolling.as_deref_mut(),
                self.has_manual_offset,
                viewport.min.x,
                config,
            );
        }
    }
}

impl Plugin for LayoutEventsPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Update,
            (
                // Wait for finish_setup before tiling: until then every window
                // sits in the active strip regardless of its real display.
                (
                    layout_sizes_changed,
                    layout_strip_changed,
                    reshuffle_layout_strip,
                    ensure_visible_in_strip,
                    position_layout_strips,
                    position_layout_windows,
                )
                    .chain()
                    .in_set(super::UpdateSet::Layout)
                    .run_if(not(resource_exists::<Initializing>)),
            ),
        );
    }
}

/// Represents an item within a stack, which can either be a single window or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum StackItem {
    /// A single window within the stack.
    Single(Entity),
    /// A group of tabs within the stack.
    Tabs(Vec<Entity>),
}

impl StackItem {
    /// Returns the top window entity in the item.
    pub fn top(&self) -> Option<Entity> {
        match self {
            StackItem::Single(id) => Some(*id),
            StackItem::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns true if the item contains the specified entity.
    pub fn contains(&self, entity: Entity) -> bool {
        match self {
            StackItem::Single(id) => *id == entity,
            StackItem::Tabs(tabs) => tabs.contains(&entity),
        }
    }

    /// Returns an iterator over all window entities in this stack item.
    pub fn window_iter(&self) -> StackItemIter<'_> {
        match self {
            StackItem::Single(entity) => StackItemIter::Single(std::iter::once(*entity)),
            StackItem::Tabs(tabs) => StackItemIter::Tabs(tabs.iter().copied()),
        }
    }
}

pub enum StackItemIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
}

impl Iterator for StackItemIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next(),
            StackItemIter::Tabs(iter) => iter.next(),
        }
    }
}

impl DoubleEndedIterator for StackItemIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next_back(),
            StackItemIter::Tabs(iter) => iter.next_back(),
        }
    }
}

/// Represents a single panel within a `LayoutStrip`, which can either hold a single window, a stack of items, or a group of tabs.
#[derive(Clone, Debug)]
pub enum Column {
    /// A panel containing a single window, identified by its `Entity`.
    Single(Entity),
    /// A panel containing a stack of items (windows or tabs), ordered from top to bottom.
    Stack(Vec<StackItem>),
    /// A panel containing a group of native tabs.
    Tabs(Vec<Entity>),
    Fullscren(Entity),
}

impl Column {
    /// Returns the top window entity in the panel.
    /// For a `Single` panel, it's the contained window.
    /// For a `Stack` or `Tabs`, it's the first window in the vector.
    pub fn top(&self) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => Some(*id),
            Column::Stack(stack) => stack.first().and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns an iterator over all window entities in this column
    pub fn window_iter(&self) -> ColumnWindowIter<'_> {
        match self {
            Column::Single(entity) | Column::Fullscren(entity) => {
                ColumnWindowIter::Single(std::iter::once(*entity))
            }
            Column::Tabs(tabs) => ColumnWindowIter::Tabs(tabs.iter().copied()),
            Column::Stack(items) => {
                ColumnWindowIter::Stack(items.iter().flat_map(StackItem::window_iter))
            }
        }
    }

    pub fn width<W>(&self, get_window_frame: &W) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.window_iter()
            .filter_map(get_window_frame)
            .map(|frame| frame.width())
            .max()
    }

    /// Returns the entity at the given index, or the last entity if the index exceeds the size.
    pub fn at_or_last(&self, index: usize) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => Some(*id),
            Column::Stack(stack) => stack
                .get(index)
                .or_else(|| stack.last())
                .and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns the position of an entity within this column (0 for Single/Tabs, index for Stack).
    pub fn position_of(&self, entity: Entity) -> Option<usize> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => (*id == entity).then_some(0),
            Column::Stack(stack) => stack.iter().position(|item| item.contains(entity)),
            Column::Tabs(tabs) => tabs.contains(&entity).then_some(0),
        }
    }

    /// Moves the specified entity to the front of stack-local ordering.
    /// Native tab ordering is stable; the focused tab is tracked by `FocusedMarker`.
    pub fn move_to_front(&mut self, entity: Entity) {
        match self {
            Column::Single(_) | Column::Fullscren(_) => {}
            Column::Stack(stack) => {
                if let Some(StackItem::Tabs(tabs)) =
                    stack.iter_mut().find(|item| item.contains(entity))
                    && let Some(pos) = tabs.iter().position(|&e| e == entity)
                {
                    tabs.swap(0, pos);
                }
            }
            Column::Tabs(tabs) => {
                if let Some(pos) = tabs.iter().position(|&e| e == entity) {
                    tabs.swap(0, pos);
                }
            }
        }
    }
}

pub enum ColumnWindowIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
    Stack(
        std::iter::FlatMap<
            std::slice::Iter<'a, StackItem>,
            StackItemIter<'a>,
            fn(&'a StackItem) -> StackItemIter<'a>,
        >,
    ),
}

impl Iterator for ColumnWindowIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tabs(iter) => iter.next(),
            Self::Stack(iter) => iter.next(),
        }
    }
}

/// A group of windows that relocates together, returned by
/// [`LayoutStrip::relocation_group`]. The variants need different re-insertion
/// (`append_tab_group` vs `append_tabbed_stack`), so don't flatten them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelocationGroup {
    /// A native-OS tab group (`Column::Tabs`/`StackItem::Tabs`).
    NativeTabs(Vec<Entity>),
    /// A tabbed-display `Column::Stack` and its active tab.
    TabbedStack {
        members: Vec<Entity>,
        active: Entity,
    },
}

impl RelocationGroup {
    pub fn members(&self) -> &[Entity] {
        match self {
            Self::NativeTabs(members) | Self::TabbedStack { members, .. } => members,
        }
    }
}

/// `LayoutStrip` manages a horizontal strip of `Panel`s, where each panel can contain a single window or a stack of windows.
/// It provides methods for manipulating the arrangement and access to windows within the pane.
#[derive(Component, Debug, Default)]
pub struct LayoutStrip {
    id: WorkspaceId,
    pub virtual_index: u32,
    columns: VecDeque<Column>,
    /// Members of `Column::Stack`s displayed as tabs (one visible, the rest
    /// parked off-screen), each mapped to its group's active tab. Either all
    /// or none of a Stack's members are keys, all with the same value.
    /// Independent of native-OS tabs (`Column::Tabs`, `tabbed()`).
    tabbed_stacks: EntityHashMap<Entity>,
}

impl LayoutStrip {
    /// Move a column within this strip, preserving its stack and active tab.
    pub(crate) fn move_column(&mut self, from: usize, to: usize) {
        if from != to
            && to < self.columns.len()
            && let Some(column) = self.columns.remove(from)
        {
            self.columns.insert(to, column);
        }
    }

    /// Move a whole column and its active-tab mapping between strips.
    pub(crate) fn transfer_column(&mut self, to: &mut Self, from: usize, slot: usize) -> bool {
        let Some(column) = self.columns.get(from) else {
            return false;
        };
        if self.is_fullscreen()
            || to.is_fullscreen()
            || slot > to.len()
            || column.window_iter().any(|entity| to.contains(entity))
        {
            return false;
        }
        let Some(column) = self.columns.remove(from) else {
            return false;
        };
        for entity in column.window_iter() {
            if let Some(active) = self.tabbed_stacks.remove(&entity) {
                to.tabbed_stacks.insert(entity, active);
            }
        }
        to.columns.insert(slot, column);
        true
    }

    pub fn new(id: WorkspaceId, virtual_index: u32) -> Self {
        Self {
            id,
            virtual_index,
            columns: VecDeque::new(),
            tabbed_stacks: EntityHashMap::default(),
        }
    }

    pub fn fullscreen(id: WorkspaceId, entity: Entity) -> Self {
        let mut columns = VecDeque::new();
        columns.push_back(Column::Fullscren(entity));
        Self {
            id,
            virtual_index: 0,
            columns,
            tabbed_stacks: EntityHashMap::default(),
        }
    }

    /// Finds the index of a window within the pane without allocating an error.
    pub fn position_of(&self, entity: Entity) -> Option<usize> {
        self.columns.iter().position(|column| match column {
            Column::Single(id) | Column::Fullscren(id) => *id == entity,
            Column::Stack(stack) => stack.iter().any(|item| item.contains(entity)),
            Column::Tabs(stack) => stack.contains(&entity),
        })
    }

    /// Finds the index of a window within the pane.
    /// If the window is part of a stack, it returns the index of the panel containing the stack.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to find.
    ///
    /// # Returns
    ///
    /// `Ok(usize)` with the index if found, otherwise `Err(Error)`.
    pub fn index_of(&self, entity: Entity) -> Result<usize> {
        self.position_of(entity).ok_or_else(|| {
            Error::NotFound(format!(
                "{}: can not find window {entity} in the current pane.",
                function_name!()
            ))
        })
    }

    /// Returns `true` if the strip contains the given entity.
    pub fn contains(&self, entity: Entity) -> bool {
        self.position_of(entity).is_some()
    }

    /// Inserts a window ID into the pane at a specified position.
    /// The new window will be placed as a `Single` panel.
    ///
    /// # Arguments
    ///
    /// * `after` - The index at which to insert the window. If `after` is greater than or equal to the entity length,
    ///   the window is appended to the end.
    /// * `entity` - Entity of the window to insert.
    pub fn insert_at(&mut self, index: usize, entity: Entity) {
        if index >= self.len() {
            self.columns.push_back(Column::Single(entity));
        } else {
            self.columns.insert(index, Column::Single(entity));
        }
    }

    /// Appends a window ID as a `Single` panel to the end of the pane.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to append.
    pub fn append(&mut self, entity: Entity) {
        if self.contains(entity) {
            return;
        }
        self.columns.push_back(Column::Single(entity));
    }

    pub(crate) fn append_strip(&mut self, other: &mut Self) {
        self.columns.append(&mut other.columns);
        self.tabbed_stacks.extend(other.tabbed_stacks.drain());
    }

    /// Extracts all windows in `moved` from `self` and appends them to `target`,
    /// preserving column, stack, and tab structure for any column whose members
    /// all move together.
    pub(crate) fn extract_windows_into(&mut self, moved: &EntityHashSet, target: &mut Self) {
        let mut index = 0;
        while index < self.columns.len() {
            let all_moving = self.columns[index]
                .window_iter()
                .all(|entity| moved.contains(&entity));
            if all_moving {
                if let Some(column) = self.columns.remove(index) {
                    for entity in column.window_iter() {
                        if let Some(active) = self.tabbed_stacks.remove(&entity) {
                            target.tabbed_stacks.insert(entity, active);
                        }
                    }
                    target.columns.push_back(column);
                }
                continue;
            }

            let moving_in_col = self.columns[index]
                .window_iter()
                .filter(|entity| moved.contains(entity))
                .collect::<Vec<_>>();
            if moving_in_col.is_empty() {
                index += 1;
                continue;
            }

            for entity in moving_in_col {
                if !self.contains(entity) {
                    continue;
                }
                let group = self
                    .tab_group(entity)
                    .unwrap_or_else(|| vec![entity])
                    .into_iter()
                    .filter(|member| moved.contains(member))
                    .collect::<Vec<_>>();
                for member in &group {
                    self.remove(*member);
                }
                target.append_tab_group(&group);
            }
            index += 1;
        }
    }

    pub fn append_tab_group(&mut self, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        // Re-grouping existing members keeps them at their lowest current index;
        // a foreign group lands at the end.
        let index = group
            .iter()
            .filter_map(|entity| self.index_of(*entity).ok())
            .min()
            .unwrap_or(self.len());

        self.insert_tab_group_at(index, &group);
    }

    /// Inserts `entities` as a single column at `index` (clamped to the column
    /// count), after removing any existing occurrences. A one-element group
    /// becomes a `Single` column, more than one a `Tabs` column.
    pub fn insert_tab_group_at(&mut self, index: usize, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        for entity in &group {
            self.remove(*entity);
        }

        let index = index.min(self.len());
        if group.len() == 1 {
            self.insert_at(index, group[0]);
        } else if index >= self.len() {
            self.columns.push_back(Column::Tabs(group));
        } else {
            self.columns.insert(index, Column::Tabs(group));
        }
    }

    /// Converts a column containing `leader` to a `Tabs` column and adds `follower`.
    pub fn convert_to_tabs(&mut self, leader: Entity, follower: Entity) -> Result<()> {
        self.remove(follower);
        let index = self.index_of(leader)?;
        let column = self.columns.remove(index).unwrap();
        match column {
            Column::Single(id) | Column::Fullscren(id) => {
                self.columns.insert(index, Column::Tabs(vec![follower, id]));
            }
            Column::Stack(mut items) => {
                if let Some(pos) = items.iter().position(|item| item.contains(leader)) {
                    match &mut items[pos] {
                        StackItem::Single(id) => {
                            let id = *id;
                            items[pos] = StackItem::Tabs(vec![follower, id]);
                        }
                        StackItem::Tabs(tabs) => {
                            if !tabs.contains(&follower) {
                                tabs.insert(0, follower);
                            }
                        }
                    }
                }
                self.columns.insert(index, Column::Stack(items));
            }
            Column::Tabs(mut tabs) => {
                if !tabs.contains(&follower) {
                    tabs.insert(0, follower);
                }
                self.columns.insert(index, Column::Tabs(tabs));
            }
        }
        Ok(())
    }

    /// Removes a window ID from the pane.
    /// If the window is part of a stack or tabs, it is removed from the vector.
    /// If the collection becomes empty or contains only one window, the panel type adjusts accordingly.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to remove.
    pub fn remove(&mut self, entity: Entity) {
        let removed = self
            .index_of(entity)
            .ok()
            .and_then(|index| self.columns.remove(index).zip(Some(index)));

        if let Some((column, index)) = removed {
            match column {
                Column::Single(_) | Column::Fullscren(_) => {
                    // Already removed from self.columns.
                }
                Column::Stack(mut stack) => {
                    for item in &mut stack {
                        match item {
                            StackItem::Single(_) => {}
                            StackItem::Tabs(tabs) => {
                                tabs.retain(|id| *id != entity);
                            }
                        }
                    }
                    stack.retain(|item| match item {
                        StackItem::Single(id) => *id != entity,
                        StackItem::Tabs(tabs) => !tabs.is_empty(),
                    });
                    self.reconcile_tabbed_stacks_after_departure(&[entity], &stack);
                    if stack.len() > 1 {
                        self.columns.insert(index, Column::Stack(stack));
                    } else if let Some(remaining_item) = stack.first() {
                        match remaining_item {
                            StackItem::Single(id) => {
                                self.columns.insert(index, Column::Single(*id));
                            }
                            StackItem::Tabs(tabs) => {
                                self.columns.insert(index, Column::Tabs(tabs.clone()));
                            }
                        }
                    }
                }
                Column::Tabs(mut tabs) => {
                    tabs.retain(|id| *id != entity);
                    if tabs.len() > 1 {
                        self.columns.insert(index, Column::Tabs(tabs));
                    } else if let Some(remaining_id) = tabs.first() {
                        self.columns.insert(index, Column::Single(*remaining_id));
                    }
                }
            }
        }
    }

    /// Takes the whole column holding `entity` out of the strip, a stack with
    /// all its windows, and whether it was shown as tabs.
    pub(crate) fn take_column(&mut self, entity: Entity) -> Option<(Column, Option<Entity>)> {
        let index = self.index_of(entity).ok()?;
        let column = self.columns.remove(index)?;
        let tabbed = column
            .window_iter()
            .find_map(|e| self.tabbed_stacks.get(&e).copied());
        for e in column.window_iter() {
            self.tabbed_stacks.remove(&e);
        }
        Some((column, tabbed))
    }

    /// Puts a column taken from a strip at `index` (clamped to the column
    /// count), shown as tabs if it was.
    pub(crate) fn insert_column(&mut self, index: usize, column: Column, tabbed: Option<Entity>) {
        if let Some(active) = tabbed {
            self.tabbed_stacks
                .extend(column.window_iter().map(|e| (e, active)));
        }
        let index = index.min(self.len());
        self.columns.insert(index, column);
    }

    /// Fixes up `tabbed_stacks` after `removed` leave a group: promotes the
    /// first surviving item's top if the active tab left, and untabs when fewer
    /// than two stack items remain. `remaining_items` must not contain `removed`.
    fn reconcile_tabbed_stacks_after_departure(
        &mut self,
        removed: &[Entity],
        remaining_items: &[StackItem],
    ) {
        let group_active = removed
            .iter()
            .find_map(|e| self.tabbed_stacks.get(e).copied());
        let was_active = group_active.is_some_and(|active| removed.contains(&active));
        for e in removed {
            self.tabbed_stacks.remove(e);
        }
        if remaining_items.len() < 2 {
            for e in remaining_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.remove(&e);
            }
        } else if was_active && let Some(new_active) = remaining_items[0].top() {
            for e in remaining_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.insert(e, new_active);
            }
        }
    }

    /// Borrows the `Column` at a specified index in the pane without cloning.
    pub fn column(&self, at: usize) -> Option<&Column> {
        self.columns.get(at)
    }

    /// Borrows the `Column` containing `entity` without cloning.
    pub fn column_of(&self, entity: Entity) -> Option<&Column> {
        self.position_of(entity).and_then(|at| self.column(at))
    }

    /// Retrieves the `Panel` at a specified index in the pane.
    ///
    /// # Arguments
    ///
    /// * `at` - The index from which to retrieve the panel.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the panel if the index is valid, otherwise `Err(Error)`.
    pub fn get(&self, at: usize) -> Result<Column> {
        self.columns
            .get(at)
            .cloned()
            .ok_or_else(|| Error::InvalidInput(format!("{}: {at} out of bounds", function_name!())))
    }

    /// Every window in `entity`'s column, itself included, or none if it isn't
    /// in the strip.
    pub fn column_members(&self, entity: Entity) -> Vec<Entity> {
        self.position_of(entity)
            .and_then(|index| self.column(index))
            .map(|column| column.window_iter().collect())
            .unwrap_or_default()
    }

    /// Swaps the positions of two panels within the pane.
    ///
    /// # Arguments
    ///
    /// * `left` - The index of the first panel.
    /// * `right` - The index of the second panel.
    pub fn swap(&mut self, left: usize, right: usize) {
        self.columns.swap(left, right);
    }

    /// Returns the number of panels in the pane.
    ///
    /// # Returns
    ///
    /// The number of panels as `usize`.
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    /// Returns the landing window entity of column `index` (its active tab for
    /// a tabbed-display stack, or `top()` otherwise).
    pub fn column_at(&self, index: usize) -> Option<Entity> {
        self.columns
            .get(index)
            .and_then(Column::top)
            .map(|entity| self.landing_entity(entity))
    }

    /// Returns the landing window entity of the first column in the strip.
    pub fn first(&self) -> Option<Entity> {
        self.column_at(0)
    }

    /// Returns the landing window entity of the last column in the strip.
    pub fn last(&self) -> Option<Entity> {
        self.columns
            .len()
            .checked_sub(1)
            .and_then(|i| self.column_at(i))
    }

    pub fn right_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        let candidate = (index < self.columns.len())
            .then_some(index + 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))?;
        Some(self.landing_entity(candidate))
    }

    pub fn left_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        let candidate = (index > 0)
            .then(|| index - 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))?;
        Some(self.landing_entity(candidate))
    }

    /// Redirects `candidate` to its group's active tab, if any. Landing on a
    /// parked tab by row index would focus a hidden window and switch tabs.
    fn landing_entity(&self, candidate: Entity) -> Entity {
        self.active_tab(candidate).unwrap_or(candidate)
    }

    /// Stacks the window with the given ID onto the panel to its left.
    /// If the window is already in a stack or is the leftmost window, no action is taken.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to stack.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the stacking is successful or not needed, otherwise `Err(Error)` if the window is not found.
    pub fn can_stack(&self, entity: Entity) -> bool {
        let Ok(index) = self.index_of(entity) else {
            return false;
        };
        index > 0
            && ![index, index - 1]
                .iter()
                .any(|&at| matches!(self.columns.get(at), Some(Column::Fullscren(_))))
    }

    pub fn can_unstack(&self, entity: Entity) -> bool {
        self.index_of(entity)
            .is_ok_and(|index| matches!(self.columns.get(index), Some(Column::Stack(_))))
    }

    /// Merges adjacent columns `left_index` and `left_index + 1` into a single
    /// `Column::Stack` at `left_index`, keeping `left_index`'s items on top and
    /// preserving its `tabbed_stacks` state. No-op if either column is
    /// `Column::Fullscren` or out of bounds.
    fn merge_adjacent_columns(&mut self, left_index: usize) {
        if left_index + 1 >= self.columns.len() {
            return;
        }
        // Check both columns before removing either so a Fullscreen column is
        // never silently dropped from the strip.
        if matches!(self.columns.get(left_index), Some(Column::Fullscren(_)))
            || matches!(self.columns.get(left_index + 1), Some(Column::Fullscren(_)))
        {
            return;
        }

        let to_items = |column: Column| match column {
            Column::Single(id) => vec![StackItem::Single(id)],
            Column::Tabs(tabs) => vec![StackItem::Tabs(tabs)],
            Column::Stack(items) => items,
            Column::Fullscren(_) => unreachable!("checked above"),
        };

        let left_column = self.columns.remove(left_index).expect("checked above");
        let right_column = self.columns.remove(left_index).expect("checked above");
        let mut left_items = to_items(left_column);
        let right_items = to_items(right_column);

        // If the surviving column is already a tabbed display, the newly-joined
        // items must join `tabbed_stacks` mapped to the same active tab so the
        // merged Stack never mixes tabbed and split members.
        if let Some(active) = left_items
            .iter()
            .flat_map(StackItem::window_iter)
            .find_map(|e| self.tabbed_stacks.get(&e).copied())
        {
            for member in right_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.insert(member, active);
            }
        } else {
            for member in right_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.remove(&member);
            }
        }

        left_items.extend(right_items);
        self.columns.insert(left_index, Column::Stack(left_items));
    }

    pub fn stack(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        if index > 0 {
            self.merge_adjacent_columns(index - 1);
        }
        Ok(())
    }

    /// Consumes the column to the right of `entity`'s column into it. The
    /// column survives at its own position; its own item(s) stay on top,
    /// the consumed column's item(s) join the bottom. No-op if there is no
    /// column to the right, or if either column is a `Column::Fullscren`.
    pub fn consume(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        self.merge_adjacent_columns(index);
        Ok(())
    }

    /// Unstacks the window with the given ID from its entity stack.
    /// If the window is in a single panel, no action is taken.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to unstack.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the unstacking is successful or not needed, otherwise `Err(Error)` if the window is not found.
    pub fn unstack(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        if !matches!(self.columns.get(index), Some(Column::Stack(_))) {
            return Ok(());
        }
        let Some(Column::Stack(mut items)) = self.columns.remove(index) else {
            unreachable!("checked above");
        };

        let item_index = items
            .iter()
            .position(|item| item.contains(entity))
            .ok_or_else(|| Error::NotFound(format!("Entity {entity} not in stack")))?;

        let removed_item = items.remove(item_index);

        // The unstacked item no longer shares a column with its former
        // stack-mates, so it can't remain part of a tabbed display.
        let removed: Vec<Entity> = removed_item.window_iter().collect();
        self.reconcile_tabbed_stacks_after_departure(&removed, &items);

        // Re-insert the unstacked item as a single/tabs panel
        let unstacked_column = match removed_item {
            StackItem::Single(id) => Column::Single(id),
            StackItem::Tabs(tabs) => Column::Tabs(tabs),
        };
        self.columns.insert(index, unstacked_column);

        // Re-insert the modified stack (if not empty) at the original position
        if !items.is_empty() {
            let new_column = if items.len() == 1 {
                match items.remove(0) {
                    StackItem::Single(id) => Column::Single(id),
                    StackItem::Tabs(tabs) => Column::Tabs(tabs),
                }
            } else {
                Column::Stack(items)
            };
            self.columns.insert(index, new_column);
        }
        Ok(())
    }

    /// Iterates over all window entities in the strip in column/row order without
    /// allocating intermediate per-column vectors.
    pub fn window_iter(&self) -> impl Iterator<Item = Entity> + '_ {
        self.columns.iter().flat_map(Column::window_iter)
    }

    /// Returns a vector of all window IDs present in all panels within the pane, maintaining their order.
    /// For stacked panels, all windows in the stack are included.
    ///
    /// # Returns
    ///
    /// A `Vec<Entity>` containing all window IDs.
    pub fn all_windows(&self) -> Vec<Entity> {
        self.window_iter().collect()
    }

    pub fn get_column_mut(&mut self, index: usize) -> Option<&mut Column> {
        self.columns.get_mut(index)
    }

    pub fn all_columns(&self) -> Vec<Entity> {
        self.columns
            .iter()
            .filter_map(Column::top)
            .map(|entity| self.landing_entity(entity))
            .collect()
    }

    /// Sort key for selecting the preferred strip on a native Space:
    /// selected virtual workspace first, then lowest `virtual_index`.
    #[must_use]
    pub(crate) fn priority_key(&self, selected: bool) -> (bool, u32) {
        (!selected, self.virtual_index)
    }

    pub fn id(&self) -> WorkspaceId {
        self.id
    }

    /// Moves the strip to another macOS space, as a virtual workspace moved
    /// to another display.
    pub(crate) fn set_id(&mut self, id: WorkspaceId) {
        self.id = id;
    }

    pub fn columns(&self) -> impl DoubleEndedIterator<Item = &Column> {
        self.columns.iter()
    }

    /// Right edge of the strip's rightmost live column (its total logical width).
    pub(crate) fn total_width(
        &self,
        mut right_edge: impl FnMut(Entity) -> Option<i32>,
    ) -> Option<i32> {
        self.columns()
            .rev()
            .find_map(|column| self.resolve_column(column, &mut right_edge))
    }

    /// Resolves a value for `column` by preferring its landing entity (the
    /// active tab for a tabbed-display stack, otherwise `top()`), falling back
    /// to the first member in `column` for which `resolve` returns `Some`.
    pub fn resolve_column<T>(
        &self,
        column: &Column,
        mut resolve: impl FnMut(Entity) -> Option<T>,
    ) -> Option<T> {
        column
            .top()
            .map(|entity| self.landing_entity(entity))
            .and_then(&mut resolve)
            .or_else(|| column.window_iter().find_map(resolve))
    }

    #[instrument(level = Level::TRACE, skip_all, fields(layout_strip_height))]
    pub fn relative_positions<'a, W>(
        &'a self,
        layout_strip_height: i32,
        get_window_frame: &'a W,
    ) -> impl Iterator<Item = (Entity, IRect)> + 'a
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.column_positions(get_window_frame)
            .filter_map(move |(column, position)| match column {
                Column::Single(entity) | Column::Fullscren(entity) => {
                    let mut frame = get_window_frame(*entity)?;
                    let width = frame.width();
                    frame.min.x = position;
                    frame.max.x = position + width;
                    frame.min.y = 0;
                    frame.max.y = layout_strip_height;
                    Some(ColumnFrames::Single(std::iter::once((*entity, frame))))
                }
                Column::Tabs(tabs) => {
                    let top = *tabs.first()?;
                    let mut frame = get_window_frame(top)?;
                    let width = frame.width();
                    frame.min.x = position;
                    frame.max.x = position + width;
                    frame.min.y = 0;
                    frame.max.y = layout_strip_height;
                    Some(ColumnFrames::Tabs {
                        iter: tabs.iter(),
                        frame,
                    })
                }
                Column::Stack(stack) => self
                    .stack_relative_positions(
                        column,
                        stack,
                        position,
                        layout_strip_height,
                        get_window_frame,
                    )
                    .map(|frames| ColumnFrames::Stack(frames.into_iter())),
            })
            .flatten()
    }

    fn stack_relative_positions<W>(
        &self,
        column: &Column,
        stack: &[StackItem],
        position: i32,
        layout_strip_height: i32,
        get_window_frame: &W,
    ) -> Option<Vec<(Entity, IRect)>>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        // A tabbed display gives every member the whole column's frame;
        // `position_layout_windows` parks the inactive ones off-screen (hidden,
        // not just occluded). This also sidesteps `binpack_heights`'s
        // `MIN_WINDOW_HEIGHT` capacity limit entirely.
        let is_tabbed_column = stack
            .first()
            .and_then(StackItem::top)
            .is_some_and(|e| self.tabbed_stacks.contains_key(&e));

        // Every window in a column shares one width, so a window stacked onto a
        // master of a different width resizes to match it. Tabbed displays use
        // the widest member because macOS may only partially apply a resize to
        // a parked (off-screen) member, and that always undershoots.
        let column_width = if is_tabbed_column {
            column.width(get_window_frame)?
        } else {
            stack
                .first()
                .and_then(StackItem::top)
                .and_then(get_window_frame)
                .map(|frame| frame.width())?
        };

        let mut frames = Vec::with_capacity(stack.len());
        if is_tabbed_column {
            for item in stack {
                let Some(entity) = item.top() else {
                    continue;
                };
                let Some(mut frame) = get_window_frame(entity) else {
                    continue;
                };
                frame.min.x = position;
                frame.max.x = position + column_width;
                // `position_layout_windows` parks inactive members to the side, not below.
                frame.min.y = 0;
                frame.max.y = layout_strip_height;
                frames.extend(item.window_iter().map(|e| (e, frame)));
            }
            return Some(frames);
        }

        let current_heights = stack
            .iter()
            .filter_map(|item| item.top().and_then(get_window_frame))
            .map(|frame| frame.height())
            .collect::<Vec<_>>();
        // When binpack gives up, for example on a column too short for every
        // window's minimum, an even split still places every window rather than
        // leaving the column out.
        let heights = binpack_heights(&current_heights, MIN_WINDOW_HEIGHT, layout_strip_height)
            .unwrap_or_else(|| even_heights(current_heights.len(), layout_strip_height));

        let mut next_y = 0;
        for (item, height) in stack.iter().zip(heights) {
            let Some(entity) = item.top() else {
                continue;
            };
            let Some(mut frame) = get_window_frame(entity) else {
                continue;
            };
            frame.min.x = position;
            frame.max.x = position + column_width;
            frame.min.y = next_y;
            frame.max.y = frame.min.y + height;
            next_y = frame.max.y;
            frames.extend(item.window_iter().map(|e| (e, frame)));
        }
        Some(frames)
    }

    #[instrument(level = Level::TRACE, skip_all)]
    pub fn column_positions<W>(&self, get_window_frame: &W) -> impl Iterator<Item = (&Column, i32)>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.width(get_window_frame);

            width.map(|width| {
                let temp = left_edge;
                left_edge += width;
                (column, temp)
            })
        })
    }

    /// The window to take over focus from `entity` as it goes, as niri picks
    /// it: the one below it in its stack, else the one above; else `opener`,
    /// the window it was opened from, if that is still in the column to its
    /// left; else the column to its right, or at the strip's right edge the
    /// one to its left.
    pub fn heir(&self, entity: Entity, opener: Option<Entity>) -> Option<Entity> {
        let index = self.position_of(entity)?;
        if let Some(Column::Stack(items)) = self.column(index)
            && let Some(pos) = items.iter().position(|item| item.contains(entity))
        {
            let mate = items
                .get(pos + 1)
                .or_else(|| pos.checked_sub(1).and_then(|above| items.get(above)))
                .and_then(StackItem::top);
            if mate.is_some() {
                return mate;
            }
        }
        if let Some(opener) = opener
            && self.position_of(opener).is_some_and(|at| at + 1 == index)
        {
            return Some(self.landing_entity(opener));
        }
        self.right_neighbour(entity)
            .or_else(|| self.left_neighbour(entity))
    }

    pub fn above(&self, entity: Entity) -> Option<Entity> {
        if self.is_tabbed_display(entity) {
            return None;
        }
        let index = self.position_of(entity)?;
        match self.column(index)? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(items) => {
                let pos = items.iter().position(|item| item.contains(entity))?;
                (pos > 0).then(|| items[pos - 1].top()).flatten()
            }
        }
    }

    pub fn tabbed(&self, entity: Entity) -> bool {
        self.position_of(entity)
            .and_then(|idx| self.column(idx))
            .is_some_and(|col| match col {
                Column::Tabs(tabs) => tabs.contains(&entity),
                Column::Stack(items) => items.iter().any(|item| {
                    if let StackItem::Tabs(tabs) = item {
                        tabs.contains(&entity)
                    } else {
                        false
                    }
                }),
                Column::Single(_) | Column::Fullscren(_) => false,
            })
    }

    pub fn tab_group(&self, entity: Entity) -> Option<Vec<Entity>> {
        self.columns.iter().find_map(|column| match column {
            Column::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => Some(tabs.clone()),
            Column::Stack(items) => items.iter().find_map(|item| match item {
                StackItem::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => {
                    Some(tabs.clone())
                }
                StackItem::Single(_) | StackItem::Tabs(_) => None,
            }),
            Column::Single(_) | Column::Fullscren(_) | Column::Tabs(_) => None,
        })
    }

    pub fn is_fullscreen(&self) -> bool {
        self.columns
            .front()
            .is_some_and(|column| matches!(column, Column::Fullscren(_)))
    }

    /// Returns the group `entity` must relocate with when it moves to another
    /// strip: its tabbed-display stack (checked first in O(1) so a nested
    /// `StackItem::Tabs` moves with its enclosing tabbed stack), else its
    /// native tab group. `None` if ungrouped, so the caller moves `entity`
    /// alone.
    pub fn relocation_group(&self, entity: Entity) -> Option<RelocationGroup> {
        if let Some(active) = self.active_tab(entity) {
            let index = self.position_of(entity)?;
            let Column::Stack(items) = self.column(index)? else {
                return None;
            };
            let members = items.iter().flat_map(StackItem::window_iter).collect();
            return Some(RelocationGroup::TabbedStack { members, active });
        }
        self.tab_group(entity).map(RelocationGroup::NativeTabs)
    }

    /// Inserts `entities` at column `index` (clamped) as a tabbed-display
    /// `Column::Stack` with `active` as the visible tab.
    pub fn insert_tabbed_stack_at(&mut self, index: usize, entities: &[Entity], active: Entity) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        for entity in &group {
            self.remove(*entity);
        }

        let index = index.min(self.len());
        if group.len() == 1 {
            self.insert_at(index, group[0]);
            return;
        }

        let active = if group.contains(&active) {
            active
        } else {
            group[0]
        };
        let items = group
            .iter()
            .map(|&entity| StackItem::Single(entity))
            .collect();
        if index >= self.len() {
            self.columns.push_back(Column::Stack(items));
        } else {
            self.columns.insert(index, Column::Stack(items));
        }
        _ = self.toggle_tabbed_display(active);
    }

    /// Appends `entities` as a tabbed-display `Column::Stack`.
    pub fn append_tabbed_stack(&mut self, entities: &[Entity], active: Entity) {
        self.insert_tabbed_stack_at(self.len(), entities, active);
    }

    /// Inserts `entity` (or its [`RelocationGroup`], if any) at `index`.
    pub fn insert_relocation_group_at(
        &mut self,
        index: usize,
        entity: Entity,
        group: Option<&RelocationGroup>,
    ) {
        match group {
            Some(RelocationGroup::NativeTabs(members)) => self.insert_tab_group_at(index, members),
            Some(RelocationGroup::TabbedStack { members, active }) => {
                self.insert_tabbed_stack_at(index, members, *active);
            }
            None => self.insert_at(index, entity),
        }
    }

    /// Appends `entity` (or its [`RelocationGroup`], if any) to the end of the strip.
    pub fn append_relocation_group(&mut self, entity: Entity, group: Option<&RelocationGroup>) {
        match group {
            Some(RelocationGroup::NativeTabs(members)) => self.append_tab_group(members),
            Some(RelocationGroup::TabbedStack { members, active }) => {
                self.append_tabbed_stack(members, *active);
            }
            None => self.append(entity),
        }
    }

    /// Toggles tabbed display (one window visible at a time, sharing the
    /// full column rect) for the `Column::Stack` containing `entity`.
    /// Returns `None` — not applicable, nothing changed — unless `entity` is
    /// in a `Stack` with more than one item; matches niri, where the toggle
    /// is only meaningful on a column that actually holds multiple windows.
    /// `None` is distinct from `Some(false)` (successfully toggled *off*) so
    /// callers can tell "did nothing" from "turned tabs off" instead of
    /// reporting both the same way.
    ///
    /// Returns `Some(is_tabbed)` — whether the column is tabbed after the
    /// call — when the toggle actually applied.
    pub fn toggle_tabbed_display(&mut self, entity: Entity) -> Option<bool> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.columns.get(index)? else {
            return None;
        };
        if items.len() < 2 {
            return None;
        }
        let now_tabbed = !self.tabbed_stacks.contains_key(&entity);
        for member in items.iter().flat_map(StackItem::window_iter) {
            if now_tabbed {
                // `entity` becomes the initially visible tab.
                self.tabbed_stacks.insert(member, entity);
            } else {
                self.tabbed_stacks.remove(&member);
            }
        }
        Some(now_tabbed)
    }

    /// Whether any `Column::Stack` in this strip is currently displayed as tabs.
    pub fn has_tabbed_stacks(&self) -> bool {
        !self.tabbed_stacks.is_empty()
    }

    /// Whether `entity` belongs to a `Column::Stack` currently displayed as
    /// tabs. Independent of `tabbed()` (native-OS-tab detection).
    pub fn is_tabbed_display(&self, entity: Entity) -> bool {
        self.tabbed_stacks.contains_key(&entity)
    }

    /// The currently visible tab for `entity`'s tabbed group, or `None` if
    /// `entity` isn't part of one.
    pub fn active_tab(&self, entity: Entity) -> Option<Entity> {
        self.tabbed_stacks.get(&entity).copied()
    }

    /// Whether `entity` is an inactive (parked, off-screen) tab. macOS can
    /// misattribute a parked tab to a neighbouring display/Space, so
    /// move-detection should ignore such windows.
    pub fn is_parked_tab(&self, entity: Entity) -> bool {
        self.tabbed_stacks
            .get(&entity)
            .is_some_and(|&active| active != entity)
    }

    /// Makes `entity` its group's visible tab. Returns `false` if it isn't
    /// tabbed or is already active.
    pub fn set_active_tab(&mut self, entity: Entity) -> bool {
        if !self.is_parked_tab(entity) {
            return false;
        }
        let Ok(index) = self.index_of(entity) else {
            return false;
        };
        let Some(Column::Stack(items)) = self.columns.get(index) else {
            return false;
        };
        for member in items.iter().flat_map(StackItem::window_iter) {
            self.tabbed_stacks.insert(member, entity);
        }
        true
    }

    /// Given `entity` in a tabbed `Column::Stack`, returns the next tab,
    /// falling back to the previous one when `entity` is last. Used only by
    /// the close-active-tab focus fallback — normal cycling reuses
    /// `Operation::Focus` North/South directly.
    pub fn tab_display_sibling(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        let pos = items.iter().position(|item| item.contains(entity))?;
        items
            .get(pos + 1)
            .or_else(|| pos.checked_sub(1).and_then(|p| items.get(p)))
            .and_then(StackItem::top)
    }
}

impl std::fmt::Display for LayoutStrip {
    /// Formats the `LayoutStrip` for display, showing the arrangement of its panels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let out = self
            .columns
            .iter()
            .map(|column| format!("{column:?}"))
            .collect::<Vec<_>>();
        write!(f, "[{}]", out.join(", "))
    }
}

enum ColumnFrames<'a> {
    Single(std::iter::Once<(Entity, IRect)>),
    Tabs {
        iter: std::slice::Iter<'a, Entity>,
        frame: IRect,
    },
    Stack(std::vec::IntoIter<(Entity, IRect)>),
}

impl Iterator for ColumnFrames<'_> {
    type Item = (Entity, IRect);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tabs { iter, frame } => iter.next().map(|&entity| (entity, *frame)),
            Self::Stack(iter) => iter.next(),
        }
    }
}

/// Deduplicates `entities`, preserving first-seen order.
fn dedup_entities(entities: &[Entity]) -> Vec<Entity> {
    let mut seen = EntityHashSet::default();
    entities
        .iter()
        .copied()
        .filter(|entity| seen.insert(*entity))
        .collect()
}

fn binpack_heights(heights: &[i32], min_height: i32, total_height: i32) -> Option<Vec<i32>> {
    let mut count = heights.len();
    let mut output = vec![];

    loop {
        let mut idx = 0;

        let mut remaining = total_height;
        while idx < count {
            let remaining_windows = heights.len() - idx;

            if heights[idx] < remaining {
                if idx + 1 == count {
                    output.push(remaining);
                } else {
                    output.push(heights[idx]);
                }
                remaining -= heights[idx];
            } else if remaining >= min_height * i32::try_from(remaining_windows).ok()? {
                output.push(remaining);
                remaining = 0;
            } else {
                break;
            }
            idx += 1;
        }

        if idx == count {
            break;
        }
        count -= 1;
        output.clear();
    }

    let remaining = i32::try_from(heights.len() - count).ok()?;
    if remaining > 0 {
        // Zero when not even the first window kept its height.
        count = count.checked_sub(1)?;
        output.truncate(count);
        let sum = output.iter().sum::<i32>();
        // Integer division (floor) on purpose: rounding here could make the
        // heights sum past `total_height`.
        let avg_height = (total_height - sum) / (remaining + 1);
        if avg_height < min_height {
            return None;
        }

        while count < heights.len() {
            output.push(avg_height);
            count += 1;
        }
    }

    Some(output)
}

/// `total_height` split into `count` heights that sum to it exactly.
fn even_heights(count: usize, total_height: i32) -> Vec<i32> {
    let Ok(count) = i32::try_from(count) else {
        return vec![];
    };
    (0..count)
        .map(|row| total_height * (row + 1) / count - total_height * row / count)
        .collect()
}

/// Watches for size changes to windows and if they are changed, signals to the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_sizes_changed(
    changed_sizes: ResizedWindows,
    workspaces: Query<&mut LayoutStrip>,
    mut changed_entities: Local<EntityHashSet>,
) {
    changed_entities.clear();
    changed_entities.extend(changed_sizes.iter());
    workspaces.into_iter().for_each(|mut strip| {
        if strip
            .window_iter()
            .any(|entity| changed_entities.contains(&entity))
        {
            strip.set_changed();
        }
    });
}

/// Watches for changes to `LayoutStrip` (i.e. a window added or window order changed) and
/// re-calculates the logical positions of all the windows in the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_strip_changed(
    changed_strips: Populated<(&LayoutStrip, &ChildOf), Changed<LayoutStrip>>,
    mut windows: WindowFrames,
    displays: DisplayViewports,
    config: Res<Config>,
    mut changed: Local<Vec<(Entity, IRect)>>,
) {
    let get_window_frame = |entity| {
        windows
            .get(entity)
            .map(|(position, bounds, _, resize)| {
                let size = resize.map_or(bounds.0, |resize| resize.0);
                IRect::from_corners(position.0, position.0 + size)
            })
            .ok()
    };

    changed.clear();
    for (layout_strip, child_of) in changed_strips {
        if let Some(viewport) = displays.viewport(child_of.parent(), &config) {
            changed.extend(layout_strip.relative_positions(viewport.height(), &get_window_frame));
        }
    }

    for &(entity, frame) in &*changed {
        if let Ok((_, mut bounds, mut layout_position, resize)) = windows.get_mut(entity) {
            if layout_position.0 == frame.min {
                layout_position.set_changed();
            } else {
                layout_position.0 = frame.min;
            }
            if let Some(mut resize) = resize {
                if resize.0 != frame.size() {
                    resize.0 = frame.size();
                }
            } else if bounds.0 != frame.size() {
                bounds.0 = frame.size();
            }
        }
    }
}

/// Resolved owning strip and display viewport for a window entity participating
/// in [`reshuffle_layout_strip`] or [`ensure_visible_in_strip`].
struct StripScrollContext<'a> {
    strip: &'a LayoutStrip,
    strip_entity: Entity,
    strip_origin: Origin,
    strip_target: Origin,
    strip_repositioning: bool,
    display_bounds: IRect,
    raw_display_bounds: IRect,
    is_new_activation: bool,
}

fn resolve_strip_scroll_context<'a>(
    entity: Entity,
    strips: &'a StripPlacements,
    displays: &DisplayViewports,
    config: &Config,
) -> Option<StripScrollContext<'a>> {
    let (
        strip,
        strip_entity,
        strip_position,
        child,
        strip_reposition,
        strip_scrolling,
        has_previous_position,
    ) = strips.into_iter().find(|strip| strip.0.contains(entity))?;
    let (raw_display_bounds, display_bounds) =
        displays.bounds_and_viewport(child.parent(), config)?;
    let mut strip_target = strip_reposition.map_or(strip_position.0, |reposition| reposition.0);
    if strip_reposition.is_none()
        && let Some(end) = strip_scrolling.and_then(Scrolling::past_end)
    {
        strip_target.x = round_px(end);
    }
    Some(StripScrollContext {
        strip,
        strip_entity,
        strip_origin: strip_position.0,
        strip_target,
        strip_repositioning: strip_reposition.is_some(),
        display_bounds,
        raw_display_bounds,
        // A strip with `PreviousStripPosition` is either parked off-screen or
        // on the first tick of activation (before `show_active_workspace`
        // removes the component), so layout reshuffles must not pull it onto
        // the visible viewport.
        is_new_activation: has_previous_position,
    })
}

#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_arguments)]
pub(super) fn reshuffle_layout_strip(
    markers: ReshuffleMarkers,
    strips: StripPlacements,
    manual_offsets: Query<&ManualStripOffset>,
    anchors: Query<&ResizeAnchor>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    markers.into_iter().for_each(|(entity, layout_position)| {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<ReshuffleAroundMarker>();
            if !windows.is_resizing(entity) {
                cmd.try_remove::<ResizeAnchor>();
            }
        }
        let Some(ctx) = resolve_strip_scroll_context(entity, &strips, &displays, &config) else {
            return;
        };
        if ctx.is_new_activation {
            trace!(
                "reshuffle_layout_strip: skipping newly active workspace {}",
                ctx.strip_entity
            );
            return;
        }
        let Some(frame) = windows.moving_frame(entity) else {
            return;
        };
        let size = frame.size();
        // When a window is being resized (`ResizeMarker` present), keep its
        // visual center anchored (its `ResizeAnchor`) unless `auto_center` or the
        // edge invariant overrides it; for non-resize reshuffles, project from
        // its logical slot in the strip (`layout_position.0 + strip_target`).
        let resizing = windows.is_resizing(entity) || anchors.contains(entity);
        let resize_center = anchors
            .get(entity)
            .map(|anchor| anchor.0)
            .ok()
            .or_else(|| windows.frame(entity).map(|frame| frame.center().x));

        let display_bounds = ctx.display_bounds;
        let projected_min = layout_position.0 + ctx.strip_target;
        let projected_frame = IRect::from_corners(projected_min, projected_min + size);
        let visible_width = display_bounds.intersect(projected_frame).width();

        // A deliberate offset (center, snap) outranks the derived one, but only
        // while the window this reshuffle is about is still fully on screen: a
        // focus event for a window scrolled past an edge has to bring it back,
        // and at that point the placement is stale. Project against the strip's
        // *target* offset — mid-animation the window's own frame is a tick
        // behind a strip that is still moving.
        if let Ok(manual) = manual_offsets.get(ctx.strip_entity) {
            // The offset only ever meant "the user placed *this* layout here",
            // so a strip that has since gained, lost, reordered or resized a
            // column no longer has a placement to keep.
            let current = strip_signature(ctx.strip, &windows);
            if !resizing
                && signature_matches(&current, &manual.signature)
                && clamp_origin_to_viewport(projected_min, size, display_bounds) == projected_min
            {
                trace!(
                    "reshuffle_layout_strip: keeping manual offset on {}",
                    ctx.strip_entity
                );
                return;
            }
            trace!(
                "reshuffle_layout_strip: manual offset on {} is stale",
                ctx.strip_entity
            );
            if let Ok(mut cmd) = commands.get_entity(ctx.strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
        }

        // Derive the window's target origin: centered horizontally when
        // auto_center is enabled, centered around its current frame when
        // resizing in place, or clamped into the viewport from its logical slot
        // in the strip, enforcing the edge invariant when auto_center and
        // continuous_swipe are both off.
        let center_x = if config.auto_center() {
            Some(ctx.raw_display_bounds.center().x)
        } else if resizing {
            resize_center
        } else {
            None
        };
        let edge_clamp_width = (!config.auto_center() && !config.continuous_swipe())
            .then(|| {
                ctx.strip.total_width(|entity| {
                    windows
                        .layout_position(entity)
                        .zip(windows.moving_frame(entity))
                        .map(|(position, frame)| position.0.x + frame.width())
                })
            })
            .flatten();
        let strip_position = strip_origin_for_window(
            layout_position.0,
            size,
            ctx.strip_target,
            display_bounds,
            center_x,
            edge_clamp_width,
        );

        // Check how much of the window is hidden. If the hidden fraction is
        // within the allowed ratio (and we are not resizing it), skip.
        let hidden_ratio = config.window_hidden_ratio();
        if !resizing && hidden_ratio > 0.0 {
            let visible_fraction = f64::from(visible_width) / f64::from(size.x.max(1));
            let hidden_fraction = 1.0 - visible_fraction;

            // Do not move the window if the hidden fraction is lower than threshold
            // or if the layout strip movement is shorter than the hidden width.
            // A window with nothing in view always moves, even at a ratio of 1.0.
            let strip_movement = (ctx.strip_origin.x - strip_position.x).abs();
            if visible_width > 0
                && hidden_fraction <= hidden_ratio
                && size.x - visible_width >= strip_movement
            {
                return;
            }
        }

        if !ctx.strip_repositioning && strip_position == ctx.strip_origin {
            return;
        }

        trace!("reshuffle_layout_strip: triggered for entity {entity}, offset {strip_position}");
        commands.reposition_entity(ctx.strip_entity, strip_position);
    });
}

/// Scrolls the strip the minimum amount needed to keep `EnsureVisibleMarker`
/// entities on-screen at their new layout position. If the entity already fits
/// inside the viewport with the strip where it is, the strip is left alone and
/// the per-window animator slides the entity into its slot. Only when the new
/// slot would fall past an edge does the strip translate, and only by the
/// shortfall — never to anchor the entity to a particular position.
#[allow(clippy::type_complexity)]
#[instrument(level = Level::DEBUG, skip_all)]
fn ensure_visible_in_strip(
    markers: Populated<(Entity, &LayoutPosition, &EnsureVisibleMarker)>,
    mut strip_params: ParamSet<(
        StripPlacements,
        Query<&mut Position, (With<LayoutStrip>, Without<Window>)>,
    )>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, layout_position, marker) in markers {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<EnsureVisibleMarker>();
        }
        // Each marker is independent, and its own marker was already consumed
        // above: bailing out of the loop would silently drop the rest.
        // Copied out of the `StripPlacements` borrow so it can be dropped
        // before the `&mut Position` query below is touched — Bevy treats
        // the two queries as conflicting system params even though they're
        // never live at the same time here.
        let Some((strip_entity, strip_target, viewport, is_new_activation)) =
            resolve_strip_scroll_context(entity, &strip_params.p0(), &displays, &config).map(
                |ctx| {
                    (
                        ctx.strip_entity,
                        ctx.strip_target,
                        ctx.display_bounds,
                        ctx.is_new_activation,
                    )
                },
            )
        else {
            continue;
        };

        if is_new_activation {
            trace!("ensure_visible_in_strip: skipping newly active workspace {strip_entity}");
            continue;
        }
        let Some(size) = windows.size(entity) else {
            continue;
        };

        // Where the entity would appear once the strip settles. Mid-animation
        // the strip's current position is on its way somewhere else, so the
        // target offset is what the window's slot will actually be measured
        // against - the same projection `reshuffle_layout_strip` makes.
        let scroll_to = origin_exposing(layout_position.0, size, strip_target, viewport);
        if scroll_to == strip_target {
            continue;
        }
        trace!("ensure_visible_in_strip: entity {entity}, scroll strip to {scroll_to}");
        // Scrolling to expose a window overrides whatever the user placed here.
        if let Ok(mut cmd) = commands.get_entity(strip_entity) {
            cmd.try_remove::<ManualStripOffset>();
        }
        if marker.snap {
            // This correction is standing in for the virtual-workspace
            // restore itself (deferred one tick past its `is_added` guard —
            // see `show_active_workspace`), so it must respect
            // `virtual_workspace_animations` the same way the restore did,
            // not always animate like an ordinary reshuffle correction.
            if let Ok(mut position) = strip_params.p1().get_mut(strip_entity) {
                position.0 = scroll_to;
            }
            if let Ok(mut cmd) = commands.get_entity(strip_entity) {
                cmd.try_remove::<RepositionMarker>();
            }
        } else {
            commands.reposition_entity(strip_entity, scroll_to);
        }
    }
}

/// Reacts to changes in the position or target offset of the `LayoutStrip`, and
/// marks all the windows in the strip as requiring re-positioning.
#[instrument(level = Level::DEBUG, skip_all)]
fn position_layout_strips(
    moved_strips: MovedStrips,
    mut windows: Query<&mut LayoutPosition, (With<Window>, Without<LayoutStrip>)>,
) {
    for strip in moved_strips {
        for entity in strip.window_iter() {
            if let Ok(mut position) = windows.get_mut(entity) {
                position.set_changed();
            }
        }
    }
}

#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct StripWindowContext {
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    stacked: bool,
    /// See [`crate::ecs::workspace::SnapStripMarker`]: forces this window to
    /// snap directly to its target in `position_layout_windows`, bypassing
    /// the offscreen/parking magnitude heuristic.
    snap_settling: bool,
    /// Member of a tabbed-display stack.
    tabbed_display: bool,
    /// Inactive tab; parked off-screen horizontally like a scrolled-off column.
    parked_tab: bool,
}

fn insert_strip_window_contexts(
    contexts: &mut EntityHashMap<StripWindowContext>,
    strip: &LayoutStrip,
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    snap_settling: bool,
) {
    for column in &strip.columns {
        let stacked = matches!(column, Column::Stack(_));
        let active_tab = stacked
            .then(|| column.top().and_then(|top| strip.active_tab(top)))
            .flatten();
        let tabbed_display = active_tab.is_some();
        for entity in column.window_iter() {
            contexts.insert(
                entity,
                StripWindowContext {
                    strip_position,
                    swiping,
                    display_entity,
                    stacked,
                    snap_settling,
                    tabbed_display,
                    parked_tab: active_tab.is_some_and(|active| active != entity),
                },
            );
        }
    }
}

/// Reacts to changes of logical window layout in the strip and any have been changed, reposition
/// the layout strip against the current display viewport.
#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_arguments)]
fn position_layout_windows(
    drag: Res<crate::ecs::drag::WindowDrag>,
    positioned_windows: RepositionedWindows,
    workspaces: StripsForWindowPositioning,
    snap_guards: Query<&SnapStripMarker>,
    displays: DisplayViewports,
    config: Res<Config>,
    mut strip_contexts: Local<EntityHashMap<StripWindowContext>>,
    mut commands: Commands,
) {
    let offscreen_sliver_width = config.sliver_width();
    let (_, pad_right, _, pad_left) = config.edge_padding();
    strip_contexts.clear();
    for (strip_entity, layout_strip, Position(strip_position), reposition, swiping, child_of) in
        &workspaces
    {
        let snap_settling = snap_guards.iter().any(|guard| guard.strip == strip_entity);
        let strip_target = reposition.map_or(*strip_position, |target| target.0);
        insert_strip_window_contexts(
            &mut strip_contexts,
            layout_strip,
            strip_target,
            swiping,
            child_of.parent(),
            snap_settling,
        );
    }

    for (entity, window, layout_position, mut position, mut bounds, resize, was_parked_tab) in
        positioned_windows
    {
        if drag.holds(entity) {
            continue;
        }
        let Some(context) = strip_contexts.get(&entity) else {
            continue;
        };
        let Some(viewport) = displays.viewport(context.display_entity, &config) else {
            continue;
        };
        // Gets 80% of the display height as threshold.
        let Ok(vertical_move_threshold) = u32::try_from(viewport.height() * 8 / 10) else {
            continue;
        };

        // Account for per-window horizontal_padding: reposition() adds
        // h_pad to the virtual x, so subtract it here so the OS window
        // lands exactly sliver_width pixels from the screen edge.
        let h_pad = window.horizontal_padding();
        let target_size = resize.map_or(bounds.0, |resize| resize.0);
        let mut frame = IRect::from_corners(layout_position.0, layout_position.0 + target_size);
        let width = frame.width();
        frame.min += context.strip_position;
        frame.max += context.strip_position;

        let mut offscreen = false;
        if context.parked_tab || frame.min.x >= viewport.max.x - h_pad {
            // Park inactive tabs to the side (not below, where a display
            // underneath would adopt them), and position windows hidden past
            // the right edge so sliver_width CG pixels remain visible.
            frame.min.x = viewport.max.x - offscreen_sliver_width + pad_right - h_pad;
            offscreen = true;
        } else if frame.max.x <= viewport.min.x + h_pad {
            // Window hidden to the left — mirror of above. The +h_pad accounts
            // for the gap that reposition() adds.
            frame.min.x = viewport.min.x - width + offscreen_sliver_width - pad_left + h_pad;
            offscreen = true;
        }
        frame.max.x = frame.min.x + width;

        // During swipe, keep full height. The vertical sliver inset only
        // applies to horizontally off-screen windows, so they expose just
        // a `sliver_height` fraction of their height at the viewport's
        // vertical center. Don't compress stacked windows vertically when
        // off-screen, or binpack_heights would corrupt their proportions.
        if !context.swiping && offscreen && !context.stacked {
            let inset =
                round_px(f64::from(viewport.height()) * (1.0 - config.sliver_height()) / 2.0);
            frame.min.y += inset;
            frame.max.y += inset;
        }

        // Keep the window anchored to its own display. The parked strip origin
        // only accounts for the first window: everything sitting below it in a
        // stack picks up that offset on top of the corner and lands past the
        // bottom edge, fully inside the display underneath. macOS then adopts
        // the window onto that display, and showing the workspace again brings
        // it back there instead of here. Park those at the corner as well.
        let park_row = viewport.max.y - PARKED_STRIP_SLIVER;
        if frame.min.y > park_row {
            let height = frame.height();
            frame.min.y = park_row;
            frame.max.y = park_row + height;
        }

        if resize.is_none() {
            if bounds.0 != frame.size() {
                bounds.0 = frame.size();
            } else if !context.parked_tab && was_parked_tab {
                bounds.set_changed();
            }
        }

        let tab_snap = context.parked_tab
            || was_parked_tab
            || (context.tabbed_display && position.0.y != frame.min.y);
        if context.parked_tab {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<RepositionMarker>();
                if !was_parked_tab {
                    entity_commands.try_insert(ParkedTabMarker);
                }
            }
        } else if was_parked_tab && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(ParkedTabMarker, RepositionMarker)>();
        }

        if position.0 != frame.min {
            // Direct-assign (snap) when:
            //   - The user is actively swiping: windows must track the finger in lockstep.
            //   - A workspace switch just moved the strip vertically: jumping the full off-screen
            //   distance should be instantaneous.
            //   - A tab is being parked/unparked or switching inside a tabbed stack (`tab_snap`).
            // Otherwise (programmatic strip animation, or pure layout change), animate toward the
            // new position so layout changes (swap/add/remove/center) slide instead of teleport.
            // When the strip is also being animated, the per-window target is recomputed each tick
            // from the strip's target position, so the active tab of a tabbed stack eases into
            // place alongside surrounding columns.
            // Parking and un-parking have to snap as one move. The clamp above
            // leaves the lower stack members a short hop from their visible
            // slot, which the distance threshold alone reads as an ordinary
            // layout change - they would slide across the screen while the
            // window above them teleports.
            let parking = frame.min.y >= park_row || position.0.y >= park_row;
            let offscreen_move =
                parking || position.0.y.abs_diff(frame.min.y) > vertical_move_threshold;
            // `snap_settling`: a strip restore only fixes the strip's own
            // offset instantly - a member window (a lower stack member
            // especially) can still need a correction that neither
            // `parking` nor the distance threshold recognizes as
            // restore-driven, since its last position can land close enough
            // to its target. See `SnapStripMarker`.
            if context.swiping
                || context.snap_settling
                || tab_snap
                || offscreen_move && !config.virtual_workspace_animations()
            {
                position.0 = frame.min;
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<RepositionMarker>();
                }
            } else {
                commands.reposition_entity(entity, frame.min);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::*;

    fn harness_with_orphaned_display() -> crate::tests::TestHarness {
        use std::time::Duration;

        use crate::events::Event;
        use crate::tests::{
            EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
            TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID,
            TestHarness,
        };

        let mut harness = TestHarness::new()
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            )
            .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
            .with_window(0, |_| {});
        // Make the external display active, matching a disconnection while
        // one of its windows is focused.
        harness.mock_state.remove_display(TEST_DISPLAY_ID);
        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness.mock_state.add_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.add_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID],
        );
        harness.advance(Duration::from_millis(500));

        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness
            .world()
            .write_message::<Event>(Event::DisplayRemoved {
                display_id: EXT_DISPLAY_ID,
            });
        harness.advance(Duration::from_millis(650));
        harness
    }

    #[test]
    fn orphaned_window_does_not_block_other_display_positions() {
        use bevy::ecs::change_detection::DetectChangesMut;

        use crate::tests::{EXT_WORKSPACE_ID, TEST_WORKSPACE_ID, find_window_entity};

        let mut harness = harness_with_orphaned_display();

        // Keep one system instance so its Changed<LayoutPosition> filter sees
        // only the changes below, as it would in the normal schedule.
        let layout_system = harness.world().register_system(position_layout_windows);
        harness.world().run_system(layout_system).unwrap();

        let orphan = find_window_entity(100, harness.world());
        let survivor = find_window_entity(0, harness.world());
        let survivor_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
            .unwrap()
            .1;
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 80;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(80, 20)),
            "an orphaned window must not stop another display's layout update"
        );

        // A strip may also retain a parent whose display entity is no longer
        // available while reconciliation is in flight.
        let orphan_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
            .unwrap()
            .1;
        let stale_parent = harness.world().spawn_empty().id();
        harness
            .world()
            .entity_mut(orphan_strip)
            .insert(ChildOf(stale_parent));
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 40;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(120, 20)),
            "a stale display parent must not stop another display's layout update"
        );
    }

    #[test]
    fn signature_tolerates_pixel_drift_but_not_a_reshape() {
        let mut world = World::new();
        let first = world.spawn_empty().id();
        let second = world.spawn_empty().id();
        let stored = vec![(first, 400), (second, 400)];

        assert!(signature_matches(&[(first, 401), (second, 399)], &stored));
        assert!(!signature_matches(&[(first, 420), (second, 400)], &stored));
        assert!(!signature_matches(&[(second, 400), (first, 400)], &stored));
        assert!(!signature_matches(&[(first, 400)], &stored));
    }

    #[test]
    fn origin_exposing_moves_only_by_the_shortfall() {
        let viewport = IRect::new(0, 0, 1000, 800);
        let size = Size::new(400, 700);

        // Window at layout x 0 with the strip scrolled 600px to the left sits
        // entirely off-screen; the strip has to come back to 0.
        assert_eq!(
            origin_exposing(Origin::new(0, 0), size, Origin::new(-600, 0), viewport),
            Origin::new(0, 0)
        );

        // A window past the right edge only moves by what hangs over it.
        assert_eq!(
            origin_exposing(Origin::new(800, 0), size, Origin::ZERO, viewport),
            Origin::new(-200, 0)
        );

        // Already fully visible: the offset is left alone.
        assert_eq!(
            origin_exposing(Origin::new(100, 0), size, Origin::new(50, 0), viewport),
            Origin::new(50, 0)
        );
    }

    #[test]
    fn strip_origin_for_window_centers_exposes_and_clamps_edges() {
        let raw = IRect::new(0, 0, 3008, 1692);
        let viewport = IRect::new(6, 0, 3002, 1692);

        // Full-width A left off-screen at -1892 snaps cleanly to x = 6.
        assert_eq!(
            strip_origin_for_window(
                Origin::ZERO,
                Size::new(2996, 1692),
                Origin::new(-1892, 0),
                viewport,
                Some(raw.center().x),
                None,
            ),
            Origin::new(6, 0)
        );

        // Narrow A with auto_center centers on raw_display_bounds.
        assert_eq!(
            strip_origin_for_window(
                Origin::ZERO,
                Size::new(1500, 1692),
                Origin::new(-746, 0),
                viewport,
                Some(raw.center().x),
                None,
            ),
            Origin::new(754, 0)
        );

        // Edge invariant when !auto_center && !continuous_swipe eliminates right void.
        let vp2000 = IRect::new(0, 0, 2000, 1000);
        assert_eq!(
            strip_origin_for_window(
                Origin::new(1000, 0),
                Size::new(1000, 1000),
                Origin::new(-1000, 0),
                vp2000,
                None,
                Some(2000),
            ),
            Origin::ZERO
        );
        assert_eq!(
            strip_origin_for_window(
                Origin::new(2000, 0),
                Size::new(1000, 1000),
                Origin::new(-2000, 0),
                vp2000,
                None,
                Some(3000),
            ),
            Origin::new(-1000, 0)
        );
    }

    #[test]
    fn clamp_origin_supports_oversized_windows() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(2048, 748);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(300, 20), size, viewport),
            Origin::new(0, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-1600, 20), size, viewport),
            Origin::new(-1024, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-600, 20), size, viewport),
            Origin::new(-600, 20)
        );
    }

    #[test]
    fn clamp_origin_keeps_regular_windows_inside_viewport() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(400, 300);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-100, 900), size, viewport),
            Origin::new(0, 468)
        );
    }

    fn setup_world_and_strip() -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);

        (world, strip, entities)
    }

    #[test]
    fn stack_leaves_a_fullscreen_column_and_its_neighbour_in_place() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();
        let mut strip = LayoutStrip::fullscreen(1, entities[0]);
        strip.append(entities[1]);

        strip.stack(entities[1]).unwrap();

        assert_eq!(strip.len(), 2);
        assert!(strip.is_fullscreen());
        assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
    }

    #[test]
    fn window_iter_matches_nested_entities() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1]).unwrap();
        strip.convert_to_tabs(entities[0], entities[1]).unwrap();

        let mut changed = EntityHashSet::default();
        changed.insert(entities[1]);

        assert!(strip.window_iter().any(|entity| changed.contains(&entity)));

        changed.clear();
        changed.insert(world.spawn_empty().id());

        assert!(!strip.window_iter().any(|entity| changed.contains(&entity)));
    }

    #[test]
    fn strip_window_contexts_capture_stack_membership_once() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1]).unwrap();
        let display_entity = world.spawn_empty().id();
        let strip_position = Origin::new(10, 20);
        let mut contexts = EntityHashMap::default();

        insert_strip_window_contexts(
            &mut contexts,
            &strip,
            strip_position,
            true,
            display_entity,
            false,
        );

        let stacked_leader = contexts.get(&entities[0]).unwrap();
        let stacked_follower = contexts.get(&entities[1]).unwrap();
        let single_window = contexts.get(&entities[2]).unwrap();

        assert_eq!(stacked_leader.strip_position, strip_position);
        assert_eq!(stacked_leader.display_entity, display_entity);
        assert!(stacked_leader.swiping);
        assert!(stacked_leader.stacked);
        assert!(stacked_follower.stacked);
        assert!(!single_window.stacked);
    }

    #[test]
    fn test_window_pane_index_of() {
        let (_world, strip, entities) = setup_world_and_strip();
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_swap() {
        let (_world, mut strip, entities) = setup_world_and_strip();
        strip.swap(0, 2);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_stack_and_unstack() {
        let (_world, mut strip, entities) = setup_world_and_strip();

        // Stack [1] onto [0]
        strip.stack(entities[1]).unwrap();
        assert_eq!(strip.len(), 2);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0); // Both in the same panel

        // Check internal structure
        match strip.get(0).unwrap() {
            Column::Stack(stack) => {
                assert_eq!(stack.len(), 2);
                assert_eq!(stack[0], StackItem::Single(entities[0]));
                assert_eq!(stack[1], StackItem::Single(entities[1]));
            }
            Column::Single(_) | Column::Fullscren(_) | Column::Tabs(_) => {
                panic!("Expected a stack")
            }
        }

        // Unstack [0]
        strip.unstack(entities[0]).unwrap();
        assert_eq!(strip.len(), 3);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    /// `consume` is the mirror of `stack` in the opposite direction: the
    /// acting entity's own column survives at its position, the neighbor
    /// to its *right* disappears into it, and the acting entity's own
    /// item(s) stay on top (the consumed neighbor's items join the bottom).
    #[test]
    fn test_window_pane_consume() {
        let (_world, mut strip, entities) = setup_world_and_strip();

        // [0] consumes [1] (its right neighbor).
        strip.consume(entities[0]).unwrap();
        assert_eq!(strip.len(), 2);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0); // Both in the same panel
        assert_eq!(strip.index_of(entities[2]).unwrap(), 1);

        match strip.get(0).unwrap() {
            Column::Stack(stack) => {
                assert_eq!(stack.len(), 2);
                assert_eq!(
                    stack[0],
                    StackItem::Single(entities[0]),
                    "consumer stays on top"
                );
                assert_eq!(
                    stack[1],
                    StackItem::Single(entities[1]),
                    "the consumed neighbor joins the bottom"
                );
            }
            Column::Single(_) | Column::Fullscren(_) | Column::Tabs(_) => {
                panic!("Expected a stack")
            }
        }
    }

    #[test]
    fn test_consume_is_a_noop_with_no_right_neighbor() {
        let (_world, mut strip, entities) = setup_world_and_strip();

        // entities[2] is the last column — nothing to its right.
        strip.consume(entities[2]).unwrap();
        assert_eq!(strip.len(), 3);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    /// Regression guard: `stack` removes both the mover's and the target's
    /// columns from `self.columns` before checking whether either is
    /// `Column::Fullscren`, and (per investigation) would silently drop
    /// them from the strip forever if that branch were ever hit. `consume`
    /// must not reproduce that landmine — it must recognize a Fullscreen
    /// column on either side and refuse to touch anything.
    #[test]
    fn test_consume_never_drops_a_fullscreen_column() {
        let (_world, mut strip, entities) = setup_world_and_strip();
        // Directly overwrite entities[1]'s column with a Fullscreen one —
        // not reachable through any real caller today (`Column::Fullscren`
        // only ever occupies a strip alone), but `consume` must still be
        // defensive rather than rely on that invariant holding forever.
        strip.columns[1] = Column::Fullscren(entities[1]);

        // Neighbor (index + 1) is Fullscreen.
        strip.consume(entities[0]).unwrap();
        assert_eq!(strip.len(), 3, "no column may be lost");
        assert!(matches!(strip.get(1).unwrap(), Column::Fullscren(_)));

        // Own column is Fullscreen.
        strip.consume(entities[1]).unwrap();
        assert_eq!(strip.len(), 3, "no column may be lost");
        assert!(matches!(strip.get(1).unwrap(), Column::Fullscren(_)));
    }

    #[test]
    fn test_binpack() {
        const MIN_HEIGHT: i32 = 100;
        let heights = [300, 300, 300, 300];

        let out = binpack_heights(&heights, MIN_HEIGHT, 1500).unwrap();
        assert_eq!(out, vec![300, 300, 300, 600]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 1024).unwrap();
        assert_eq!(out, vec![300, 300, 300, 124]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 800).unwrap();
        assert_eq!(out, vec![300, 300, 100, 100]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 440).unwrap();
        assert_eq!(out, vec![110, 110, 110, 110]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 390);
        assert_eq!(out, None);

        // Not even the first window keeps its height.
        let out = binpack_heights(&[500, 300, 300, 300], MIN_HEIGHT, 390);
        assert_eq!(out, None);
    }

    #[test]
    fn test_even_heights() {
        assert_eq!(even_heights(3, 1000), vec![333, 333, 334]);
        assert_eq!(even_heights(4, 748), vec![187, 187, 187, 187]);
        assert_eq!(even_heights(0, 748), Vec::<i32>::new());
    }

    #[test]
    fn test_layout_positioning() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();
        let sizes = [
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
        ];

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);

        _ = strip.stack(entities[2]);
        let get_window_frame = |_| Some(sizes[0]);
        let out = strip
            .relative_positions(500, &get_window_frame)
            .collect::<Vec<_>>();

        let xpos = out.iter().map(|(_, frame)| frame.min.x).collect::<Vec<_>>();
        assert_eq!(xpos, vec![0, 300, 300, 600]);

        let height = out
            .iter()
            .map(|(_, frame)| frame.height())
            .collect::<Vec<_>>();
        assert_eq!(height, vec![500, 300, 200, 500]);
    }

    #[test]
    fn moving_a_column_preserves_its_active_tab() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();
        let mut source = LayoutStrip::default();
        for &entity in &entities {
            source.append(entity);
        }
        source.stack(entities[1]).unwrap();
        source.stack(entities[2]).unwrap();
        source.toggle_tabbed_display(entities[2]);
        let (column, active) = source.take_column(entities[0]).unwrap();
        assert!(
            entities
                .iter()
                .all(|&entity| source.active_tab(entity).is_none())
        );
        let mut destination = LayoutStrip::default();
        destination.insert_column(0, column, active);
        for &entity in &entities {
            assert_eq!(destination.active_tab(entity), Some(entities[2]));
        }
    }

    /// Every single-column window must fill the full viewport height.
    #[test]
    fn test_layout_singles_get_full_viewport_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 400));
        let out: Vec<_> = strip.relative_positions(800, &get_window_frame).collect();

        assert_eq!(out.len(), 3);
        for (_, f) in &out {
            assert_eq!(f.height(), 800, "single window should fill viewport height");
            assert_eq!(f.min.y, 0);
        }
        // x positions: 0, 300, 600
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);
    }

    /// Stacked windows share the viewport height; all use the top window's width.
    #[test]
    fn test_layout_stack_shares_height_and_width() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // Stack e1, e2 onto e0: [Stack(e0, e1, e2), Single(e3)]
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        // Give the master (e0) a distinct width so we can verify children
        // adopt it. Here e0 is 500px while its stacked children are 300px;
        // children must widen to the master's 500, not keep their own width.
        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(IRect::new(0, 0, 500, 200))
            } else if e == entities[1] || e == entities[2] {
                Some(IRect::new(0, 0, 300, 200))
            } else {
                Some(IRect::new(0, 0, 400, 500))
            }
        };

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        assert_eq!(out.len(), 4);

        // Every window in the stacked column must adopt the master's width.
        for e in [entities[0], entities[1], entities[2]] {
            let frame = out.iter().find(|(entity, _)| *entity == e).unwrap().1;
            assert_eq!(
                frame.width(),
                500,
                "stacked window must share the master's (top) width"
            );
        }

        // Stacked heights should sum to viewport height.
        let stack_heights: i32 = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| f.height())
            .sum();
        assert_eq!(stack_heights, 600, "stack heights must sum to viewport");

        // Stacked y positions should be contiguous from 0.
        let stack_frames: Vec<_> = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| *f)
            .collect();
        assert_eq!(stack_frames[0].min.y, 0);
        assert_eq!(stack_frames[0].max.y, stack_frames[1].min.y);
        assert_eq!(stack_frames[1].max.y, stack_frames[2].min.y);
        assert_eq!(stack_frames[2].max.y, 600);

        // e3 (single) gets full viewport height.
        let e3_frame = out.iter().find(|(e, _)| *e == entities[3]).unwrap().1;
        assert_eq!(e3_frame.height(), 600);
    }

    #[test]
    fn test_toggle_tabbed_display_marks_and_unmarks_all_stack_members() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[1]);
        assert_eq!(now_tabbed, Some(true));
        assert!(entities.iter().all(|&e| strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[0]);
        assert_eq!(now_tabbed, Some(false));
        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));
    }

    #[test]
    fn test_toggle_tabbed_display_noop_on_single_column() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(entity);

        assert_eq!(
            strip.toggle_tabbed_display(entity),
            None,
            "toggling a lone Single column must be a no-op, not report 'off'"
        );
        assert!(!strip.is_tabbed_display(entity));
    }

    #[test]
    fn test_tabbed_stack_shows_active_and_parks_the_rest() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        // Toggling on entities[1] makes it the initially active tab.
        strip.toggle_tabbed_display(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 300));
        let out: Vec<_> = strip.relative_positions(700, &get_window_frame).collect();

        assert_eq!(out.len(), 3);
        for (_, frame) in &out {
            assert_eq!(
                frame.height(),
                700,
                "every tab must fill the full column height"
            );
            assert_eq!(frame.width(), 400);
            // Parking happens later, in `position_layout_windows`.
            assert_eq!(frame.min.y, 0);
        }
        // All three must be at the identical x too (same column slot).
        let xs: std::collections::HashSet<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs.len(), 1, "every tab must share the same column x");
    }

    /// Switching the active tab leaves `relative_positions` unchanged; the
    /// visual swap happens in `position_layout_windows`.
    #[test]
    fn test_tabbed_stack_switching_active_tab_does_not_change_relative_positions() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);
        assert!(strip.set_active_tab(entities[2]));

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 300));
        let out: Vec<_> = strip.relative_positions(700, &get_window_frame).collect();

        let frame_of = |entity: Entity| out.iter().find(|(e, _)| *e == entity).unwrap().1;
        assert_eq!(frame_of(entities[2]).min.y, 0);
        assert_eq!(frame_of(entities[1]).min.y, 0);
        assert_eq!(frame_of(entities[0]).min.y, 0);
    }

    /// Regression: a tabbed column's width must not come from a narrower,
    /// still-resizing parked leader.
    #[test]
    fn test_tabbed_stack_column_width_comes_from_the_widest_member_not_the_leader() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        // Leader and active tab must differ for this test to mean anything.
        strip.toggle_tabbed_display(entities[2]);
        assert_eq!(strip.active_tab(entities[0]), Some(entities[2]));

        let active = entities[2];
        let get_window_frame = move |entity: Entity| {
            if entity == active {
                Some(IRect::new(0, 0, 900, 300))
            } else {
                // Parked members are mid partial off-screen resize.
                Some(IRect::new(0, 0, 200, 300))
            }
        };
        let out: Vec<_> = strip.relative_positions(700, &get_window_frame).collect();

        for (entity, frame) in &out {
            assert_eq!(
                frame.width(),
                900,
                "every member (including {entity}) must share the widest member's width, \
                 not the structural leader's"
            );
        }
    }

    /// Regression: a tabbed column's width comes from its widest member, so
    /// a narrower active tab doesn't shrink the column on each switch.
    #[test]
    fn test_tabbed_stack_column_width_is_stable_across_active_tab_switches() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[0]);

        // The active tab reports a narrower, still-settling frame.
        let get_window_frame = move |entity: Entity| {
            if entity == entities[0] {
                Some(IRect::new(0, 0, 400, 300))
            } else {
                Some(IRect::new(0, 0, 900, 300))
            }
        };
        let out: Vec<_> = strip.relative_positions(700, &get_window_frame).collect();

        for (entity, frame) in &out {
            assert_eq!(
                frame.width(),
                900,
                "column width must come from the widest member ({entity}), \
                 not shrink to match whichever tab is currently active"
            );
        }
    }

    #[test]
    fn test_tabbed_stack_untoggle_restores_split_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 200));

        strip.toggle_tabbed_display(entities[1]);
        strip.toggle_tabbed_display(entities[1]);

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(
            heights.iter().sum::<i32>(),
            600,
            "heights must fill the viewport"
        );
        assert!(
            heights.iter().any(|&h| h != 600),
            "split display must not leave every window at full column height"
        );
    }

    /// Regression: an earlier version of tabbed-display support reordered
    /// the outer `Vec<StackItem>` on every focus change (mirroring how
    /// native-tab `Column::move_to_front` reorders `StackItem::Tabs`), so
    /// `Column::top()` would track the active tab. That broke cycling:
    /// `get_window_in_direction`'s North/South arms walk the stack purely by
    /// stable index, so reordering it out from under them made focus jump
    /// unpredictably instead of advancing. Tabbed-display columns must never
    /// reorder — `Column::top()` intentionally stays whatever the first item
    /// was, and the true "active tab" is tracked only by `FocusedMarker`.
    #[test]
    fn test_toggle_tabbed_display_never_reorders_the_stack() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        let index = strip.index_of(entities[2]).unwrap();
        let Column::Stack(items) = strip.get(index).unwrap() else {
            panic!("expected a Stack column");
        };
        let order: Vec<_> = items.iter().filter_map(StackItem::top).collect();
        assert_eq!(
            order, entities,
            "toggling tabbed display must not reorder the stack"
        );
    }

    #[test]
    fn test_tab_display_sibling_falls_back_at_ends() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        assert_eq!(strip.tab_display_sibling(entities[0]), Some(entities[1]));
        assert_eq!(strip.tab_display_sibling(entities[1]), Some(entities[2]));
        // Last item falls back to the previous one instead of wrapping.
        assert_eq!(strip.tab_display_sibling(entities[2]), Some(entities[1]));
    }

    #[test]
    fn test_removing_from_tabbed_stack_collapsing_to_single_clears_membership() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.toggle_tabbed_display(entities[1]);
        assert!(strip.is_tabbed_display(entities[0]));

        strip.remove(entities[1]);

        assert!(
            !strip.is_tabbed_display(entities[0]),
            "a lone surviving window can't remain a tabbed display"
        );
        let index = strip.index_of(entities[0]).unwrap();
        assert!(matches!(strip.get(index).unwrap(), Column::Single(_)));
    }

    #[test]
    fn test_tabs_in_stack() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();
        let e4 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e2);
        strip.append(e3);

        // [Single(e1), Single(e2), Single(e3)]
        strip.stack(e2).unwrap();
        // [Stack([Single(e1), Single(e2)]), Single(e3)]

        // Convert e1 (in stack) to tabs with e4
        strip.convert_to_tabs(e1, e4).unwrap();
        // [Stack([Tabs([e1, e4]), Single(e2)]), Single(e3)]

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Stack(items) => {
                assert_eq!(items.len(), 2);
                match &items[0] {
                    StackItem::Tabs(tabs) => assert_eq!(tabs, &vec![e4, e1]),
                    StackItem::Single(_) => panic!("Expected Tabs in stack"),
                }
            }
            _ => panic!("Expected Stack"),
        }

        // relative_positions should yield e1, e4 (same frame) and e2
        let get_window_frame = |_| Some(IRect::new(0, 0, 100, 100));
        let out: Vec<_> = strip.relative_positions(400, &get_window_frame).collect();

        // We expect e1, e4, e2 from the first column, and e3 from the second.
        assert_eq!(out.len(), 4);

        let e1_frame = out.iter().find(|(e, _)| *e == e1).unwrap().1;
        let e4_frame = out.iter().find(|(e, _)| *e == e4).unwrap().1;
        let e2_frame = out.iter().find(|(e, _)| *e == e2).unwrap().1;

        assert_eq!(e1_frame, e4_frame);
        assert_eq!(e1_frame.max.y, e2_frame.min.y);
    }

    /// Unstacking a window from a stack gives it its own column with full height.
    #[test]
    fn test_layout_unstack_gives_full_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // [Stack(e0, e1), Single(e2)]
        strip.stack(entities[1]).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Before unstack: e0 and e1 share 500px height.
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let e1_height = out
            .iter()
            .find(|(e, _)| *e == entities[1])
            .unwrap()
            .1
            .height();
        assert!(e1_height < 500, "stacked e1 should not have full height");

        // Unstack e1: [Single(e0), Single(e1), Single(e2)]
        strip.unstack(entities[1]).unwrap();
        assert_eq!(strip.len(), 3);

        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        for (_, f) in &out {
            assert_eq!(
                f.height(),
                500,
                "after unstack every single column gets full viewport height"
            );
        }
    }

    /// Re-stacking after unstack restores shared height distribution.
    #[test]
    fn test_layout_restack_restores_shared_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Stack: [Stack(e0, e1)]
        strip.stack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);

        // Unstack: [Single(e0), Single(e1)]
        strip.unstack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        for (_, f) in &out {
            assert_eq!(f.height(), 500);
        }

        // Re-stack: [Stack(e0, e1)] — e1 stacks onto left neighbor e0
        strip.stack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);
    }

    /// When window frames include padding (logical frame is wider than the visual
    /// window), columns must be placed edge-to-edge using the full logical width.
    /// This ensures the visual gap between windows equals the sum of their padding.
    #[test]
    fn test_column_positions_with_padded_frames() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        // Simulate windows with padding=8: logical width = OS_width + 2*8.
        // Window 0: OS width 284, logical width 300
        // Window 1: OS width 384, logical width 400
        // Window 2: OS width 484, logical width 500
        let padded_frames = [
            IRect::new(0, 0, 300, 600), // logical frame with padding included
            IRect::new(0, 0, 400, 600),
            IRect::new(0, 0, 500, 600),
        ];

        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(padded_frames[0])
            } else if e == entities[1] {
                Some(padded_frames[1])
            } else {
                Some(padded_frames[2])
            }
        };

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        assert_eq!(out.len(), 3);

        // Columns must be edge-to-edge: each column starts where the previous ends.
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(
            xs,
            vec![0, 300, 700],
            "columns must be edge-to-edge using logical widths"
        );

        // Right edge of each window must equal left edge of the next.
        for i in 0..out.len() - 1 {
            assert_eq!(
                out[i].1.max.x,
                out[i + 1].1.min.x,
                "window {} right edge must equal window {} left edge",
                i,
                i + 1
            );
        }
    }

    /// Frames with no padding (padding=0) should still produce edge-to-edge layout.
    #[test]
    fn test_column_positions_no_padding() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 600));

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);

        // No gaps or overlaps.
        for i in 0..out.len() - 1 {
            assert_eq!(out[i].1.max.x, out[i + 1].1.min.x);
        }
    }

    #[test]
    fn test_convert_to_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e3);

        // Convert e1 to a tab group with follower e2
        strip.convert_to_tabs(e1, e2).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }

        // Add another tab e4
        let e4 = world.spawn_empty().id();
        strip.convert_to_tabs(e1, e4).unwrap();
        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e4, e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }
    }

    #[test]
    fn test_remove_from_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.convert_to_tabs(e1, e3).unwrap();

        assert_eq!(strip.len(), 1);

        // Remove e2 (follower)
        strip.remove(e2);
        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e3, e1]),
            _ => panic!(),
        }

        // Remove e1 (leader)
        strip.remove(e1);
        assert_eq!(strip.len(), 1);
        // Should convert back to Single since only e3 remains
        match strip.get(0).unwrap() {
            Column::Single(id) => assert_eq!(id, e3),
            _ => panic!("Expected Single column after removing all but one tab"),
        }
    }

    #[test]
    fn test_tab_group_returns_all_siblings() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.append(e3);

        assert_eq!(strip.tab_group(e1), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e2), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e3), None);
    }

    #[test]
    fn test_relocation_group_prefers_native_tabs_over_tabbed_display() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.append(e3);

        assert_eq!(
            strip.relocation_group(e1),
            Some(RelocationGroup::NativeTabs(vec![e2, e1]))
        );
        assert_eq!(
            strip.relocation_group(e2),
            Some(RelocationGroup::NativeTabs(vec![e2, e1]))
        );
        assert_eq!(strip.relocation_group(e3), None);

        // When a native tab item is stacked with e3 and toggled into tabbed
        // display, relocating any member must move the whole tabbed stack.
        strip.stack(e3).unwrap();
        strip.toggle_tabbed_display(e3);
        assert_eq!(
            strip.relocation_group(e1),
            Some(RelocationGroup::TabbedStack {
                members: vec![e2, e1, e3],
                active: e3,
            })
        );
    }

    #[test]
    fn test_relocation_group_returns_the_whole_tabbed_display_stack() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        for &e in &entities {
            assert_eq!(
                strip.relocation_group(e),
                Some(RelocationGroup::TabbedStack {
                    members: entities.clone(),
                    active: entities[1],
                }),
                "every member of the tabbed stack should report the same group and active tab"
            );
        }
    }

    #[test]
    fn test_relocation_group_is_none_for_an_ordinary_stack_or_lone_window() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();
        let lone = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.append(lone);

        // Stacked, but never toggled into tabbed display.
        assert_eq!(strip.relocation_group(entities[0]), None);
        assert_eq!(strip.relocation_group(entities[1]), None);
        // Not grouped by either mechanism at all.
        assert_eq!(strip.relocation_group(lone), None);
    }

    #[test]
    fn test_append_tabbed_stack_recreates_the_group_with_its_active_tab() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append_tabbed_stack(&entities, entities[2]);

        match strip.get(0).unwrap() {
            Column::Stack(items) => {
                assert_eq!(
                    items
                        .iter()
                        .flat_map(StackItem::window_iter)
                        .collect::<Vec<_>>(),
                    entities
                );
            }
            other => panic!("expected a Stack column, got {other:?}"),
        }
        assert!(entities.iter().all(|&e| strip.is_tabbed_display(e)));
        assert_eq!(strip.active_tab(entities[0]), Some(entities[2]));
    }

    #[test]
    fn test_insert_tabbed_stack_at_places_group_and_removes_prior_membership() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();
        let other = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        // entities[0] is already in the strip and must not be duplicated.
        strip.append(entities[0]);
        strip.append(other);

        strip.insert_tabbed_stack_at(0, &entities, entities[1]);

        assert_eq!(
            strip.len(),
            2,
            "the group must not leave a stale column behind"
        );
        match strip.get(0).unwrap() {
            Column::Stack(items) => {
                assert_eq!(
                    items
                        .iter()
                        .flat_map(StackItem::window_iter)
                        .collect::<Vec<_>>(),
                    entities
                );
            }
            other => panic!("expected a Stack column, got {other:?}"),
        }
        assert_eq!(strip.active_tab(entities[0]), Some(entities[1]));
        assert!(matches!(strip.get(1).unwrap(), Column::Single(id) if id == other));
    }

    #[test]
    fn test_append_tab_group_merges_existing_members_without_duplicate_columns() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e2);
        strip.append(e3);

        strip.append_tab_group(&[e1, e2]);

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e1, e2]),
            _ => panic!("Expected merged Tabs column"),
        }
        assert_eq!(strip.index_of(e1).unwrap(), 0);
        assert_eq!(strip.index_of(e2).unwrap(), 0);
        assert_eq!(strip.index_of(e3).unwrap(), 1);
        assert_eq!(strip.all_windows(), vec![e1, e2, e3]);
    }

    #[test]
    fn test_tab_relative_positions_use_stable_slot_representative() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip
            .get_column_mut(0)
            .expect("tab column")
            .move_to_front(e2);

        let get_window_frame = |entity| {
            if entity == e1 {
                Some(IRect::new(0, 0, 300, 600))
            } else {
                Some(IRect::new(900, 0, 1200, 400))
            }
        };

        let out = strip
            .relative_positions(600, &get_window_frame)
            .collect::<Vec<_>>();

        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .all(|(_, frame)| *frame == IRect::new(0, 0, 300, 600))
        );
    }

    #[test]
    fn test_overlapping_frame_strategy_simulation() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);

        // Simulate detection logic from spawn_window_trigger
        let leader_match = Some(e1); // Mocked match from frame comparison

        if let Some(leader) = leader_match {
            strip.convert_to_tabs(leader, e2).unwrap();
        } else {
            strip.append(e2);
        }

        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e2, e1]),
            _ => panic!(),
        }
    }

    // Mirrors the real `detect_tabbed_windows` flow: spawn_window_trigger
    // appends the new window to the strip first, and only then does the
    // tab detector merge it into the leader's column. Before the fix, the
    // follower was left in both columns, and right_neighbour from the
    // duplicated entity would self-loop because index_of returned the Tabs
    // column index, while the column at the next index was the orphaned
    // Single(follower).
    #[test]
    fn test_convert_to_tabs_removes_pre_existing_follower_column() {
        let mut world = World::new();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(leader);
        strip.append(follower);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(
            strip.len(),
            1,
            "follower must not remain in its own column after being tabbed onto leader",
        );
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
    }

    #[test]
    fn test_convert_to_tabs_no_self_loop_on_neighbour() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(a);
        strip.append(leader);
        strip.append(follower);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        // Both leader-as-focus and follower-as-focus must navigate to `b`
        // east, not back onto themselves.
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
        assert_eq!(strip.left_neighbour(leader), Some(a));
        assert_eq!(strip.left_neighbour(follower), Some(a));
    }

    #[test]
    fn test_convert_to_tabs_handles_follower_left_of_leader() {
        let mut world = World::new();
        let follower = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(follower);
        strip.append(leader);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
    }

    #[test]
    fn test_shift_origin_after_left_removal() {
        // Enough off-screen left strip: shifts by the full removed width.
        assert_eq!(shift_origin_after_left_removal(-800, 500, 0, true), -300);
        // Partial off-screen left strip in edge-invariant mode: clamps at viewport min x.
        assert_eq!(shift_origin_after_left_removal(-200, 500, 0, true), 0);
        // Leftmost column closed when clamped: stays pinned at viewport min x.
        assert_eq!(shift_origin_after_left_removal(0, 500, 0, true), 0);
        // Strip already scrolled past viewport min x (e.g. continuous swipe): neither snaps left nor widens the gap.
        assert_eq!(shift_origin_after_left_removal(150, 500, 0, true), 150);
        // Unclamped (auto_center or ManualStripOffset): preserves exact screen x.
        assert_eq!(shift_origin_after_left_removal(-238, 500, 0, false), 262);
        // Secondary displays with non-zero viewport origins clamp to their own min x.
        assert_eq!(shift_origin_after_left_removal(1600, 500, 1920, true), 1920);
        assert_eq!(
            shift_origin_after_left_removal(-2420, 500, -1920, true),
            -1920
        );
    }

    #[test]
    fn test_resolve_column_prefers_active_tab_and_skips_stale_members() {
        let mut world = World::new();
        let tab_top = world.spawn_empty().id();
        let tab_active = world.spawn_empty().id();
        let stack_stale = world.spawn_empty().id();
        let stack_live = world.spawn_empty().id();
        let native_stale = world.spawn_empty().id();
        let native_live = world.spawn_empty().id();
        let single_stale = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append_tabbed_stack(&[tab_top, tab_active], tab_active);
        strip.append(stack_stale);
        strip.append(stack_live);
        strip.stack(stack_live).unwrap();
        strip.append_tab_group(&[native_stale, native_live]);
        strip.append(single_stale);

        let columns: Vec<_> = strip.columns().collect();

        // Tabbed-display stack: prefers the active tab even when `top()` also resolves.
        let resolved = strip.resolve_column(columns[0], |entity| match entity {
            e if e == tab_top => Some(100),
            e if e == tab_active => Some(400),
            _ => None,
        });
        assert_eq!(resolved, Some(400));

        // Tabbed-display stack: falls back to a surviving member when the active tab is stale.
        let resolved =
            strip.resolve_column(columns[0], |entity| (entity == tab_top).then_some(100));
        assert_eq!(resolved, Some(100));

        // Plain stack: falls back to a lower member when `top()` is stale.
        let resolved =
            strip.resolve_column(columns[1], |entity| (entity == stack_live).then_some(250));
        assert_eq!(resolved, Some(250));

        // Native tab group: falls back to a surviving tab when `top()` is stale.
        let resolved =
            strip.resolve_column(columns[2], |entity| (entity == native_live).then_some(300));
        assert_eq!(resolved, Some(300));

        // Single stale column: resolves to None so callers skip it.
        assert_eq!(
            strip.resolve_column(columns[3], |_| Option::<i32>::None),
            None
        );
    }
}
