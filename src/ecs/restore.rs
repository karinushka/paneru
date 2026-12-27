use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::observer::On;
use bevy::ecs::query::Has;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut};
use bevy::time::{Time, Timer, TimerMode, Virtual};
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{Level, info, instrument, warn};

use crate::config::{Config, MissingWindowBehavior};
use crate::ecs::layout::{Column, LayoutStrip, PARKED_STRIP_SLIVER, StackItem};
use crate::ecs::params::{WindowCtx, Windows};
use crate::ecs::state::{
    PaneruState, SavedColumn, SavedStackItem, SavedStrip, SavedWindow, SavedWorkspace,
};
use crate::ecs::workspace::{PreviousStripPosition, RestoredActivation};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, DockPosition, Position, RestoreWindowState,
    SelectedVirtualMarker, SpawnCommandsExt, Unmanaged,
};
use crate::manager::{Application, Display, Window};
use crate::platform::{Pid, WinID, WorkspaceId};

#[derive(Debug, Resource)]
pub(crate) struct SessionRestore {
    state: PaneruState,
    timer: Timer,
    saved_hard_keys: HashSet<WindowHardMatchKey>,
    /// Entities already placed by an earlier restore pass during this grace
    /// window, so late windows do not pull them back if the user moved them.
    restored_entities: EntityHashSet,
    /// Workspaces whose active virtual row was already chosen by an earlier
    /// restore pass or user navigation, so a late window does not yank focus
    /// back to the saved active row.
    activated_workspaces: HashSet<WorkspaceId>,
    cross_space: bool,
}

impl SessionRestore {
    fn new(state: PaneruState, grace: Duration) -> Self {
        let saved_hard_keys = saved_hard_match_keys(&state);
        Self {
            state,
            timer: Timer::new(grace, TimerMode::Once),
            saved_hard_keys,
            restored_entities: EntityHashSet::default(),
            activated_workspaces: HashSet::new(),
            cross_space: false,
        }
    }

    pub(crate) fn is_cross_space(&self) -> bool {
        self.cross_space
    }

    pub(crate) fn has_pending_windows(&self) -> bool {
        !self.state.workspaces.is_empty()
    }

    pub(crate) fn mark_workspace_activated(&mut self, workspace_id: WorkspaceId) {
        self.activated_workspaces.insert(workspace_id);
    }

    fn record_applied(&mut self, plan: &RestorePlan) {
        self.restored_entities
            .extend(plan.consumed_entities.iter().copied());
        for strip in &plan.strips {
            self.activated_workspaces.insert(strip.workspace_id);
        }
        prune_matched_saved_windows(&mut self.state, &plan.matched_saved_windows);
        self.saved_hard_keys = saved_hard_match_keys(&self.state);
    }

    pub(crate) fn for_setup(state: PaneruState, grace: Duration) -> Self {
        Self {
            cross_space: true,
            ..Self::new(state, grace)
        }
    }
}

pub(super) fn tick_restore_grace(
    time: Res<Time<Virtual>>,
    mut session: Option<ResMut<SessionRestore>>,
    mut commands: Commands,
) {
    let Some(session) = session.as_mut() else {
        return;
    };

    session.timer.tick(time.delta());
    if session.timer.is_finished() {
        info!("Session restore grace period ended");
        commands.remove_resource::<SessionRestore>();
        commands.remove_resource::<PaneruState>();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CurrentWindowIdentity {
    pub entity: Entity,
    pub window_id: WinID,
    pub pid: Pid,
    pub bundle_id: String,
    pub title: String,
    pub identifier: String,
    pub role: String,
    pub subrole: String,
    /// Space of the strip holding the window at restore time; `None` when it is in no strip yet.
    pub workspace_id: Option<WorkspaceId>,
}

impl CurrentWindowIdentity {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    #[cfg(test)]
    pub(crate) fn fallback_only(entity: Entity, bundle_id: &str, title: &str) -> Self {
        Self {
            entity,
            window_id: -1,
            pid: -1,
            bundle_id: bundle_id.to_string(),
            title: title.to_string(),
            identifier: "main".to_string(),
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            workspace_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WindowHardMatchKey {
    window_id: WinID,
    pid: Pid,
    bundle_id: String,
}

impl WindowHardMatchKey {
    fn new(window_id: WinID, pid: Pid, bundle_id: String) -> Self {
        Self {
            window_id,
            pid,
            bundle_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SavedWindowKey {
    window_id: WinID,
    pid: Pid,
    bundle_id: String,
    title: String,
    identifier: String,
    role: String,
    subrole: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedColumn {
    Single(Entity),
    /// The second field is the active tab; `None` if split or if the saved
    /// active window didn't match.
    Stack(Vec<PlannedStackItem>, Option<Entity>),
    Tabs(Vec<Entity>),
    Fullscreen(Entity),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedStackItem {
    Single(Entity),
    Tabs(Vec<Entity>),
}

impl PlannedStackItem {
    fn contains(&self, entity: Entity) -> bool {
        match self {
            Self::Single(member) => *member == entity,
            Self::Tabs(tabs) => tabs.contains(&entity),
        }
    }
}

enum WindowMatch {
    Matched(Entity),
    /// Already pulled into the plan when a sibling in the same live native tab
    /// group matched an earlier saved entry.
    AlreadyGrouped(Entity),
    Unmatched,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlannedStrip {
    pub workspace_id: WorkspaceId,
    pub display_id: Option<CGDirectDisplayID>,
    pub virtual_index: u32,
    pub columns: Vec<PlannedColumn>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestorePlan {
    pub strips: Vec<PlannedStrip>,
    pub active_virtual_by_workspace: HashMap<WorkspaceId, u32>,
    pub consumed_entities: HashSet<Entity>,
    matched_saved_windows: HashSet<SavedWindowKey>,
    pub ignored_missing_windows: usize,
    pub skipped_ambiguous_matches: usize,
}

pub(crate) struct RestorePlanner<'a> {
    state: &'a PaneruState,
    saved_hard_keys: HashSet<WindowHardMatchKey>,
    live_tab_groups: EntityHashMap<Vec<Entity>>,
    trust_saved_tabs: bool,
}

impl<'a> RestorePlanner<'a> {
    pub(crate) fn new(state: &'a PaneruState) -> Self {
        Self {
            state,
            saved_hard_keys: saved_hard_match_keys(state),
            live_tab_groups: EntityHashMap::default(),
            trust_saved_tabs: true,
        }
    }

    /// Configures live native-tab awareness.
    ///
    /// Any matched window belonging to `live_tab_groups` carries its entire
    /// live tab group atomically (preserving active tab order). Setting
    /// `trust_saved_tabs` to `false` (used for live display-setup restores)
    /// prevents stale `SavedColumn::Tabs` / `SavedStackItem::Tabs` snapshots
    /// from fusing windows that are no longer tabbed together in the live world.
    pub(crate) fn with_live_tabs(
        mut self,
        live_tab_groups: EntityHashMap<Vec<Entity>>,
        trust_saved_tabs: bool,
    ) -> Self {
        self.live_tab_groups = live_tab_groups;
        self.trust_saved_tabs = trust_saved_tabs;
        self
    }

    pub(crate) fn plan(&self, current: &[CurrentWindowIdentity]) -> RestorePlan {
        let mut plan = RestorePlan::default();
        let mut expanded_siblings = EntityHashSet::default();

        for workspace in &self.state.workspaces {
            let surviving_strips =
                self.plan_workspace(workspace, current, &mut plan, &mut expanded_siblings);
            Self::record_active_virtual(workspace, &surviving_strips, &mut plan);
            plan.strips.extend(surviving_strips);
        }

        plan
    }

    fn plan_workspace(
        &self,
        workspace: &SavedWorkspace,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Vec<PlannedStrip> {
        // A window already on another Space stays there; unknown Space matches as before.
        let on_workspace = current
            .iter()
            .filter(|w| w.workspace_id.is_none_or(|id| id == workspace.workspace_id))
            .cloned()
            .collect::<Vec<_>>();
        workspace
            .strips
            .iter()
            .filter_map(|strip| {
                self.plan_strip(workspace, strip, &on_workspace, plan, expanded_siblings)
            })
            .collect()
    }

    fn plan_strip(
        &self,
        workspace: &SavedWorkspace,
        strip: &SavedStrip,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Option<PlannedStrip> {
        let mut columns = Vec::new();
        for column in &strip.columns {
            self.plan_column(column, current, plan, expanded_siblings, &mut columns);
        }

        (!columns.is_empty()).then_some(PlannedStrip {
            workspace_id: workspace.workspace_id,
            display_id: workspace.display_id,
            virtual_index: strip.virtual_index,
            columns,
        })
    }

    fn plan_column(
        &self,
        column: &SavedColumn,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedColumn>,
    ) {
        match column {
            SavedColumn::Single(saved) => {
                self.push_live_group_column(saved, current, plan, expanded_siblings, out);
            }
            SavedColumn::Fullscreen(saved) => {
                if let WindowMatch::Matched(entity) =
                    self.match_window(saved, current, plan, expanded_siblings)
                {
                    let group = self.expand_tab_group(entity, plan, expanded_siblings);
                    match group.as_slice() {
                        [only] => out.push(PlannedColumn::Fullscreen(*only)),
                        _ => out.push(PlannedColumn::Tabs(group)),
                    }
                }
            }
            SavedColumn::Tabs(tabs) if self.trust_saved_tabs => {
                let entities = tabs
                    .iter()
                    .flat_map(|saved| {
                        match self.match_window(saved, current, plan, expanded_siblings) {
                            WindowMatch::Matched(entity) => {
                                self.expand_tab_group(entity, plan, expanded_siblings)
                            }
                            WindowMatch::AlreadyGrouped(_) | WindowMatch::Unmatched => Vec::new(),
                        }
                    })
                    .collect();
                if let Some(planned) = compact_entities(entities) {
                    out.push(planned);
                }
            }
            SavedColumn::Tabs(tabs) => {
                for saved in tabs {
                    self.push_live_group_column(saved, current, plan, expanded_siblings, out);
                }
            }
            SavedColumn::Stack(items, active) => {
                let mut active_entity = None;
                let mut planned_items = Vec::new();
                for item in items {
                    if let Some(matched_active) = self.plan_stack_item(
                        item,
                        active.as_ref(),
                        current,
                        plan,
                        expanded_siblings,
                        &mut planned_items,
                    ) {
                        active_entity = Some(matched_active);
                    }
                }
                if let Some(planned) = compact_stack_items(planned_items, active_entity) {
                    out.push(planned);
                }
            }
        }
    }

    fn push_live_group_column(
        &self,
        saved: &SavedWindow,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedColumn>,
    ) {
        if let WindowMatch::Matched(entity) =
            self.match_window(saved, current, plan, expanded_siblings)
            && let Some(planned) =
                compact_entities(self.expand_tab_group(entity, plan, expanded_siblings))
        {
            out.push(planned);
        }
    }

    /// Plans one stack item and returns its entity if it is `saved_active`.
    /// Reuses this match: a second `match_window` would double-consume it.
    fn plan_stack_item(
        &self,
        item: &SavedStackItem,
        saved_active: Option<&SavedWindow>,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedStackItem>,
    ) -> Option<Entity> {
        let mut matched_active = None;
        match item {
            SavedStackItem::Single(saved) => {
                matched_active = self.push_live_group_stack_item(
                    saved,
                    saved_active,
                    current,
                    plan,
                    expanded_siblings,
                    out,
                );
            }
            SavedStackItem::Tabs(tabs) if self.trust_saved_tabs => {
                let mut entities = Vec::new();
                for saved in tabs {
                    match self.match_window(saved, current, plan, expanded_siblings) {
                        WindowMatch::Matched(entity) => {
                            if saved_active == Some(saved) {
                                matched_active = Some(entity);
                            }
                            entities.extend(self.expand_tab_group(entity, plan, expanded_siblings));
                        }
                        WindowMatch::AlreadyGrouped(entity) => {
                            if saved_active == Some(saved) && entities.contains(&entity) {
                                matched_active = Some(entity);
                            }
                        }
                        WindowMatch::Unmatched => {}
                    }
                }
                if let Some(planned) = compact_stack_tabs(entities) {
                    out.push(planned);
                }
            }
            SavedStackItem::Tabs(tabs) => {
                for saved in tabs {
                    if let Some(active) = self.push_live_group_stack_item(
                        saved,
                        saved_active,
                        current,
                        plan,
                        expanded_siblings,
                        out,
                    ) {
                        matched_active = Some(active);
                    }
                }
            }
        }
        matched_active
    }

    fn push_live_group_stack_item(
        &self,
        saved: &SavedWindow,
        saved_active: Option<&SavedWindow>,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedStackItem>,
    ) -> Option<Entity> {
        match self.match_window(saved, current, plan, expanded_siblings) {
            WindowMatch::Matched(entity) => {
                let active = (saved_active == Some(saved)).then_some(entity);
                if let Some(planned) =
                    compact_stack_tabs(self.expand_tab_group(entity, plan, expanded_siblings))
                {
                    out.push(planned);
                }
                active
            }
            WindowMatch::AlreadyGrouped(entity) => (saved_active == Some(saved)
                && out.iter().any(|planned| planned.contains(entity)))
            .then_some(entity),
            WindowMatch::Unmatched => None,
        }
    }

    fn expand_tab_group(
        &self,
        matched: Entity,
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Vec<Entity> {
        let Some(group) = self.live_tab_groups.get(&matched) else {
            return vec![matched];
        };
        let mut expanded = Vec::with_capacity(group.len());
        for &member in group {
            if member == matched {
                expanded.push(member);
            } else if plan.consumed_entities.insert(member) {
                expanded_siblings.insert(member);
                expanded.push(member);
            }
        }
        if expanded.is_empty() {
            vec![matched]
        } else {
            expanded
        }
    }

    fn match_window(
        &self,
        saved: &SavedWindow,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> WindowMatch {
        if let Some(window) = current.iter().find(|window| {
            !plan.consumed_entities.contains(&window.entity)
                && saved.hard_match(window.window_id, window.pid, &window.bundle_id)
        }) {
            plan.consumed_entities.insert(window.entity);
            plan.matched_saved_windows.insert(saved.identity_key());
            return WindowMatch::Matched(window.entity);
        }

        if let Some(window) = current.iter().find(|window| {
            expanded_siblings.contains(&window.entity)
                && saved.hard_match(window.window_id, window.pid, &window.bundle_id)
        }) {
            expanded_siblings.remove(&window.entity);
            plan.matched_saved_windows.insert(saved.identity_key());
            return WindowMatch::AlreadyGrouped(window.entity);
        }

        let fallback_matches = current
            .iter()
            .filter(|window| {
                (!plan.consumed_entities.contains(&window.entity)
                    || expanded_siblings.contains(&window.entity))
                    && saved.fallback_match(window)
                    && !self.current_window_has_saved_hard_match(window)
            })
            .collect::<Vec<_>>();

        match fallback_matches.as_slice() {
            [window] if expanded_siblings.remove(&window.entity) => {
                plan.matched_saved_windows.insert(saved.identity_key());
                WindowMatch::AlreadyGrouped(window.entity)
            }
            [window] => {
                plan.consumed_entities.insert(window.entity);
                plan.matched_saved_windows.insert(saved.identity_key());
                WindowMatch::Matched(window.entity)
            }
            [] => {
                plan.ignored_missing_windows += 1;
                WindowMatch::Unmatched
            }
            _ => {
                plan.skipped_ambiguous_matches += 1;
                WindowMatch::Unmatched
            }
        }
    }

    fn current_window_has_saved_hard_match(&self, current: &CurrentWindowIdentity) -> bool {
        self.saved_hard_keys.contains(&current.hard_key())
    }

    fn record_active_virtual(
        workspace: &SavedWorkspace,
        surviving_strips: &[PlannedStrip],
        plan: &mut RestorePlan,
    ) {
        let Some(saved_active) = workspace.active_virtual_index else {
            if let Some(first_survivor) = surviving_strips
                .iter()
                .map(|strip| strip.virtual_index)
                .min()
            {
                plan.active_virtual_by_workspace
                    .insert(workspace.workspace_id, first_survivor);
            }
            return;
        };
        let Some(nearest_active) = surviving_strips
            .iter()
            .map(|strip| strip.virtual_index)
            .min_by_key(|virtual_index| (virtual_index.abs_diff(saved_active), *virtual_index))
        else {
            return;
        };

        plan.active_virtual_by_workspace
            .insert(workspace.workspace_id, nearest_active);
    }
}

fn saved_windows_in_state(state: &PaneruState) -> impl Iterator<Item = &SavedWindow> {
    state
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.strips)
        .flat_map(|strip| &strip.columns)
        .flat_map(SavedColumn::windows)
}

impl SavedWindow {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    fn identity_key(&self) -> SavedWindowKey {
        SavedWindowKey {
            window_id: self.window_id,
            pid: self.pid,
            bundle_id: self.bundle_id.clone(),
            title: self.title.clone(),
            identifier: self.identifier.clone(),
            role: self.role.clone(),
            subrole: self.subrole.clone(),
        }
    }

    fn fallback_match(&self, current: &CurrentWindowIdentity) -> bool {
        !self.title.is_empty()
            && self.bundle_id == current.bundle_id
            && self.title == current.title
            && self.identifier == current.identifier
            && self.role == current.role
            && self.subrole == current.subrole
    }
}

fn saved_hard_match_keys(state: &PaneruState) -> HashSet<WindowHardMatchKey> {
    saved_windows_in_state(state)
        .map(SavedWindow::hard_key)
        .collect()
}

fn prune_matched_saved_windows(state: &mut PaneruState, matched: &HashSet<SavedWindowKey>) {
    if matched.is_empty() {
        return;
    }
    for workspace in &mut state.workspaces {
        for strip in &mut workspace.strips {
            strip.columns.retain_mut(|column| match column {
                SavedColumn::Single(saved) | SavedColumn::Fullscreen(saved) => {
                    !matched.contains(&saved.identity_key())
                }
                SavedColumn::Tabs(tabs) => {
                    tabs.retain(|saved| !matched.contains(&saved.identity_key()));
                    !tabs.is_empty()
                }
                SavedColumn::Stack(items, active) => {
                    items.retain_mut(|item| match item {
                        SavedStackItem::Single(saved) => !matched.contains(&saved.identity_key()),
                        SavedStackItem::Tabs(tabs) => {
                            tabs.retain(|saved| !matched.contains(&saved.identity_key()));
                            !tabs.is_empty()
                        }
                    });
                    if active
                        .as_ref()
                        .is_some_and(|saved| matched.contains(&saved.identity_key()))
                    {
                        *active = None;
                    }
                    !items.is_empty()
                }
            });
        }
        workspace.strips.retain(|strip| !strip.columns.is_empty());
    }
    state
        .workspaces
        .retain(|workspace| !workspace.strips.is_empty());
}

fn has_saved_fallback_windows(state: &PaneruState) -> bool {
    saved_windows_in_state(state).any(|window| !window.title.is_empty())
}

pub(crate) fn matches_startup_restore_state(
    entity: Entity,
    window: &Window,
    app: &Application,
    session: Option<&SessionRestore>,
    restoration: Option<&PaneruState>,
    config: &Config,
) -> bool {
    if !config.restore_enabled() || (session.is_none() && restoration.is_none()) {
        return false;
    }

    if session.is_some_and(|session| session.restored_entities.contains(&entity)) {
        return true;
    }

    let Ok(pid) = window.pid() else {
        return false;
    };
    let bundle_id = app.bundle_id().unwrap_or_default();

    if let Some(session) = session {
        let key = WindowHardMatchKey::new(window.id(), pid, bundle_id);
        return session.saved_hard_keys.contains(&key);
    }

    restoration.is_some_and(|state| {
        saved_windows_in_state(state).any(|saved| saved.hard_match(window.id(), pid, &bundle_id))
    })
}

type RestoreDisplays<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Display,
        Option<&'static DockPosition>,
        Has<ActiveDisplayMarker>,
    ),
>;

#[allow(clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn restore_window_state(
    _: On<RestoreWindowState>,
    mut workspaces: Query<(
        Entity,
        &mut LayoutStrip,
        Option<&ChildOf>,
        Has<ActiveWorkspaceMarker>,
    )>,
    displays: RestoreDisplays,
    apps: Query<&Application>,
    mut session: Option<ResMut<SessionRestore>>,
    restoration: Option<Res<PaneruState>>,
    mut ctx: WindowCtx,
) {
    let mut initial_session = None;
    let active_session = if let Some(session) = session.as_deref_mut() {
        if !session.has_pending_windows() {
            return;
        }
        session
    } else {
        let Some(restoration) = restoration.as_deref() else {
            return;
        };
        if !ctx.config.restore_enabled() {
            info!("Session restore disabled by configuration");
            ctx.commands.remove_resource::<PaneruState>();
            return;
        }
        match ctx.config.restore_missing_windows() {
            MissingWindowBehavior::Ignore => {}
        }
        initial_session.insert(SessionRestore::new(
            restoration.clone(),
            ctx.config.restore_startup_grace(),
        ))
    };

    // An unknown space matches any saved space. Thus a setup restore can move windows across displays.
    let cross_space = active_session.cross_space;
    let window_workspaces = workspaces
        .iter()
        .filter(|_| !cross_space)
        .flat_map(|(_, strip, _, _)| {
            let id = strip.id();
            strip.window_iter().map(move |entity| (entity, id))
        })
        .collect::<HashMap<_, _>>();
    let live_tab_groups = collect_live_tab_groups(workspaces.iter().map(|(_, strip, _, _)| strip));
    let planner =
        RestorePlanner::new(&active_session.state).with_live_tabs(live_tab_groups, !cross_space);
    let current = current_window_identities(
        &ctx.windows,
        &apps,
        &active_session.state,
        &planner.saved_hard_keys,
        &active_session.restored_entities,
        &window_workspaces,
    );
    let plan = planner.plan(&current);

    if plan.consumed_entities.is_empty() {
        info!(
            "Session restore matched 0 windows; missing={}, ambiguous={}",
            plan.ignored_missing_windows, plan.skipped_ambiguous_matches
        );
        if let Some(new_session) = initial_session {
            ctx.commands.insert_resource(new_session);
        }
        return;
    }

    let mut existing_workspace_parents = HashMap::new();
    let mut active_workspace_ids = HashSet::new();
    let mut active_display_entities = HashSet::new();
    let mut emptied_existing_strips = HashSet::new();
    for (entity, mut strip, child, active) in &mut workspaces {
        if active {
            active_workspace_ids.insert(strip.id());
            if let Some(child) = child {
                active_display_entities.insert(child.parent());
            }
        }
        if let Some(child) = child {
            existing_workspace_parents
                .entry(strip.id())
                .or_insert_with(|| child.parent());
        }

        let had_consumed_window = plan
            .consumed_entities
            .iter()
            .any(|entity| strip.contains(*entity));
        if had_consumed_window {
            for entity in &plan.consumed_entities {
                strip.remove(*entity);
            }
        }

        // Row 0 is the baseline row every space is created with. Emptying it is
        // normal (its windows move onto the restored rows), so keep and reuse it
        // during restore rather than dropping workspace 1 while late windows may
        // still arrive or when empty-workspace reaping is off. Also keep an
        // active row on a workspace whose active row is already settled.
        if !(active && active_session.activated_workspaces.contains(&strip.id()))
            && had_consumed_window
            && strip.len() == 0
            && strip.virtual_index > 0
        {
            emptied_existing_strips.insert(entity);
        }
    }

    for entity in &emptied_existing_strips {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(*entity) {
            entity_commands.try_despawn();
        }
    }

    for entity in &plan.consumed_entities {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(*entity) {
            entity_commands.try_remove::<Unmanaged>();
        }
    }

    let mut restored_strips = 0;
    for planned in &plan.strips {
        let Some((display_entity, display, dock)) = select_display(
            planned.workspace_id,
            planned.display_id,
            &existing_workspace_parents,
            &displays,
        ) else {
            warn!(
                "Skipping restore for workspace {} virtual {} because no display exists",
                planned.workspace_id, planned.virtual_index
            );
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &ctx.config);

        let mut strip = layout_strip_from_plan(planned);
        if strip.len() == 0 {
            continue;
        }

        // Once a workspace's active row was already chosen by an earlier pass
        // or by user navigation, late-arriving windows merge into their saved
        // row (or spawn it parked) without stealing ActiveWorkspaceMarker.
        if active_session
            .activated_workspaces
            .contains(&planned.workspace_id)
        {
            if !strip.is_fullscreen()
                && let Some((_, mut existing, _, _)) =
                    workspaces.iter_mut().find(|(entity, existing, _, _)| {
                        !emptied_existing_strips.contains(entity)
                            && existing.id() == planned.workspace_id
                            && existing.virtual_index == planned.virtual_index
                            && !existing.is_fullscreen()
                    })
            {
                existing.append_strip(&mut strip);
            } else {
                let parked = display.bounds().max - PARKED_STRIP_SLIVER;
                let previous = PreviousStripPosition {
                    origin: viewport.min,
                    focus: strip.first(),
                };
                ctx.commands
                    .spawn_parked_strip(strip, parked, display_entity, previous);
            }
            restored_strips += 1;
            continue;
        }

        // Keep unmatched startup windows on the same normal row. Fullscreen
        // strips must remain single-column, so leave those rows separate.
        if !strip.is_fullscreen()
            && let Some((entity, mut existing, _, _)) =
                workspaces.iter_mut().find(|(entity, existing, _, _)| {
                    !emptied_existing_strips.contains(entity)
                        && existing.id() == planned.workspace_id
                        && existing.virtual_index == planned.virtual_index
                        && !existing.is_fullscreen()
                })
        {
            strip.append_strip(&mut existing);
            emptied_existing_strips.insert(entity);
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
        }

        let is_active = plan
            .active_virtual_by_workspace
            .get(&planned.workspace_id)
            .is_some_and(|active| *active == planned.virtual_index);
        let is_global_active = is_active && active_workspace_ids.contains(&planned.workspace_id);
        let is_shown =
            is_global_active || (is_active && !active_display_entities.contains(&display_entity));
        let origin = if is_shown {
            viewport.min
        } else {
            display.bounds().max - PARKED_STRIP_SLIVER
        };
        if is_active {
            let parked = display.bounds().max - PARKED_STRIP_SLIVER;
            for (entity, strip, _, _) in &mut workspaces {
                if strip.id() == planned.workspace_id
                    && !emptied_existing_strips.contains(&entity)
                    && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
                {
                    let existing_previous = PreviousStripPosition {
                        origin: viewport.min,
                        focus: strip.first(),
                    };
                    entity_commands
                        .try_remove::<ActiveWorkspaceMarker>()
                        .try_remove::<SelectedVirtualMarker>()
                        .try_insert((Position(parked), existing_previous));
                }
            }
        }

        let previous = PreviousStripPosition {
            origin: viewport.min,
            focus: strip.first(),
        };

        if is_active {
            // `spawn_layout_strip` already selects `virtual_index == 0` when
            // `active` is false; only insert `SelectedVirtualMarker` when it didn't.
            let needs_selected = strip.virtual_index != 0;
            let mut spawned =
                ctx.commands
                    .spawn_layout_strip(strip, origin, display_entity, is_global_active);

            match (is_global_active, is_shown, needs_selected) {
                (true, _, _) => {
                    spawned.insert(RestoredActivation);
                }
                (false, true, true) => {
                    spawned.insert(SelectedVirtualMarker);
                }
                (false, true, false) => {}
                (false, false, true) => {
                    spawned.insert((SelectedVirtualMarker, previous));
                }
                (false, false, false) => {
                    spawned.insert(previous);
                }
            }
        } else {
            ctx.commands
                .spawn_parked_strip(strip, origin, display_entity, previous);
        }
        restored_strips += 1;
    }

    active_session.record_applied(&plan);
    if let Some(new_session) = initial_session {
        ctx.commands.insert_resource(new_session);
    }

    info!(
        "Session restore applied: matched={}, strips={}, missing={}, ambiguous={}",
        plan.consumed_entities.len(),
        restored_strips,
        plan.ignored_missing_windows,
        plan.skipped_ambiguous_matches
    );
}

fn layout_strip_from_plan(planned: &PlannedStrip) -> LayoutStrip {
    if let [PlannedColumn::Fullscreen(entity)] = planned.columns.as_slice() {
        let mut strip = LayoutStrip::fullscreen(planned.workspace_id, *entity);
        strip.virtual_index = planned.virtual_index;
        return strip;
    }

    let mut strip = LayoutStrip::new(planned.workspace_id, planned.virtual_index);
    apply_planned_columns(&mut strip, &planned.columns);
    strip
}

fn current_window_identities(
    windows: &Windows,
    apps: &Query<&Application>,
    restoration: &PaneruState,
    saved_hard_keys: &HashSet<WindowHardMatchKey>,
    excluded_entities: &EntityHashSet,
    window_workspaces: &HashMap<Entity, WorkspaceId>,
) -> Vec<CurrentWindowIdentity> {
    let mut current = windows
        .managed_iter()
        .filter(|(_, entity, _)| !excluded_entities.contains(entity))
        .filter_map(|(window, entity, child)| {
            let app = apps.get(child.parent()).ok()?;
            Some(CurrentWindowIdentity {
                entity,
                window_id: window.id(),
                pid: window.pid().ok()?,
                bundle_id: app.bundle_id().unwrap_or_default().clone(),
                title: String::new(),
                identifier: String::new(),
                role: String::new(),
                subrole: String::new(),
                workspace_id: window_workspaces.get(&entity).copied(),
            })
        })
        .collect::<Vec<_>>();

    if has_saved_fallback_windows(restoration) {
        hydrate_fallback_identities(&mut current, windows, saved_hard_keys);
    }

    current
}

fn hydrate_fallback_identities(
    current: &mut [CurrentWindowIdentity],
    windows: &Windows,
    saved_hard_keys: &HashSet<WindowHardMatchKey>,
) {
    for identity in current {
        if saved_hard_keys.contains(&identity.hard_key()) {
            continue;
        }
        let Some(window) = windows.get(identity.entity) else {
            continue;
        };
        identity.title = window.title().unwrap_or_default();
        if identity.title.is_empty() {
            continue;
        }
        identity.identifier = window.identifier().unwrap_or_default();
        identity.role = window.role().unwrap_or_default();
        identity.subrole = window.subrole().unwrap_or_default();
    }
}

fn select_display<'a>(
    workspace_id: WorkspaceId,
    planned_display_id: Option<CGDirectDisplayID>,
    existing_workspace_parents: &HashMap<WorkspaceId, Entity>,
    displays: &'a RestoreDisplays,
) -> Option<(Entity, &'a Display, Option<&'a DockPosition>)> {
    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, dock, _)) = displays.get(*display_entity)
    {
        let current_display_id = display.id();
        if planned_display_id.is_some_and(|display_id| display_id != current_display_id) {
            info!(
                "Session restore remapping workspace {} from saved display {:?} to current display {}",
                workspace_id, planned_display_id, current_display_id
            );
            return Some((entity, display, dock));
        }
    }

    if let Some(display_id) = planned_display_id {
        if let Some((entity, display, dock, _)) = displays
            .iter()
            .find(|(_, display, _, _)| display.id() == display_id)
        {
            return Some((entity, display, dock));
        }
        info!(
            "Session restore remapping workspace {} from missing display {}",
            workspace_id, display_id
        );
    }

    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, dock, _)) = displays.get(*display_entity)
    {
        return Some((entity, display, dock));
    }

    displays
        .iter()
        .find(|(_, _, _, active)| *active)
        .or_else(|| {
            displays
                .iter()
                .min_by_key(|(_, display, _, _)| display.id())
        })
        .map(|(entity, display, dock, _)| (entity, display, dock))
}

fn apply_planned_columns(strip: &mut LayoutStrip, columns: &[PlannedColumn]) {
    for column in columns {
        match column {
            PlannedColumn::Single(entity) | PlannedColumn::Fullscreen(entity) => {
                strip.append(*entity);
            }
            PlannedColumn::Tabs(entities) => {
                append_tabs(strip, entities);
            }
            PlannedColumn::Stack(items, active) => {
                append_stack(strip, items, *active);
            }
        }
    }
}

fn collect_live_tab_groups<'a>(
    strips: impl IntoIterator<Item = &'a LayoutStrip>,
) -> EntityHashMap<Vec<Entity>> {
    let mut groups = EntityHashMap::default();
    let mut record = |tabs: &[Entity]| {
        if tabs.len() > 1 {
            let members = tabs.to_vec();
            for &entity in tabs {
                groups.insert(entity, members.clone());
            }
        }
    };
    for strip in strips {
        for column in strip.columns() {
            match column {
                Column::Tabs(tabs) => record(tabs),
                Column::Stack(items) => {
                    for item in items {
                        if let StackItem::Tabs(tabs) = item {
                            record(tabs);
                        }
                    }
                }
                Column::Single(_) | Column::Fullscren(_) => {}
            }
        }
    }
    groups
}

fn append_tabs(strip: &mut LayoutStrip, entities: &[Entity]) -> Option<Entity> {
    let leader = *entities.first()?;
    strip.append_tab_group(entities);
    Some(leader)
}

fn append_stack(strip: &mut LayoutStrip, items: &[PlannedStackItem], active: Option<Entity>) {
    let mut first = true;
    for item in items {
        let Some(leader) = append_stack_item(strip, item) else {
            continue;
        };
        if first {
            first = false;
        } else {
            _ = strip.stack(leader);
        }
    }
    if let Some(active) = active {
        _ = strip.toggle_tabbed_display(active);
    }
}

fn append_stack_item(strip: &mut LayoutStrip, item: &PlannedStackItem) -> Option<Entity> {
    match item {
        PlannedStackItem::Single(entity) => {
            strip.append(*entity);
            Some(*entity)
        }
        PlannedStackItem::Tabs(entities) => append_tabs(strip, entities),
    }
}

fn compact_entities(entities: Vec<Entity>) -> Option<PlannedColumn> {
    match entities.as_slice() {
        [] => None,
        [entity] => Some(PlannedColumn::Single(*entity)),
        _ => Some(PlannedColumn::Tabs(entities)),
    }
}

fn compact_stack_tabs(entities: Vec<Entity>) -> Option<PlannedStackItem> {
    match entities.as_slice() {
        [] => None,
        [entity] => Some(PlannedStackItem::Single(*entity)),
        _ => Some(PlannedStackItem::Tabs(entities)),
    }
}

fn compact_stack_items(
    items: Vec<PlannedStackItem>,
    active: Option<Entity>,
) -> Option<PlannedColumn> {
    match items.as_slice() {
        [] => None,
        // A single item can't be tabbed, so `active` is dropped with the stack.
        [PlannedStackItem::Single(entity)] => Some(PlannedColumn::Single(*entity)),
        [PlannedStackItem::Tabs(entities)] => Some(PlannedColumn::Tabs(entities.clone())),
        _ => Some(PlannedColumn::Stack(items, active)),
    }
}
