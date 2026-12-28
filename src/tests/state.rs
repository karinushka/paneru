use bevy::prelude::*;

use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::restore::CurrentWindowIdentity;
use crate::ecs::state::QueryState;
use crate::ecs::state::{
    PaneruQueryState, PaneruState, SavedColumn, SavedDisplay, SavedRect, SavedStackItem,
    SavedStrip, SavedWindow, SavedWorkspace,
};
use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker, SelectedVirtualMarker};
use crate::events::Event;
use crate::manager::{Application, Display, WindowManager};
use crate::platform::{Pid, ProcessSerialNumber, WinID};
use crate::tests::{
    TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT,
    TEST_WORKSPACE_ID,
};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::Has;
use bevy::ecs::system::SystemState;

type StateExtractionState<'w, 's> = SystemState<(
    Query<
        'w,
        's,
        (
            Option<&'static ChildOf>,
            &'static LayoutStrip,
            Has<ActiveWorkspaceMarker>,
        ),
    >,
    Query<'w, 's, (&'static Display, Entity, Has<ActiveDisplayMarker>)>,
    Windows<'w, 's>,
    Query<'w, 's, &'static Application>,
)>;

type QueryStateExtractionState<'w, 's> = SystemState<(
    Query<
        'w,
        's,
        (
            &'static ChildOf,
            &'static LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
        ),
    >,
    Query<'w, 's, (&'static Display, Entity, Has<ActiveDisplayMarker>)>,
    Windows<'w, 's>,
    Query<'w, 's, &'static Application>,
    Res<'w, WindowManager>,
    Res<'w, Config>,
)>;

fn extract_query_state(world: &mut World) -> crate::errors::Result<PaneruQueryState> {
    let mut system_state: QueryStateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, windows, apps, window_manager, config) = system_state.get(world)?;
    Ok(PaneruQueryState::extract(
        &workspaces,
        &displays,
        &windows,
        &apps,
        &window_manager,
        &config,
    ))
}

#[test]
fn test_state_serialization() {
    let window = SavedWindow {
        width_ratio: None,
        window_id: 1,
        pid: 123,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: "com.apple.Finder".to_string(),
        title: "Finder".to_string(),
        identifier: "finder-main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
    };

    let state = PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(window)],
            }],
        }],
    };

    let json = serde_json::to_string(&state).expect("Failed to serialize");
    let deserialized: PaneruState = serde_json::from_str(&json).expect("Failed to deserialize");

    assert_eq!(state, deserialized);
}

#[test]
fn test_state_restoration() {
    let window = SavedWindow {
        width_ratio: None,
        window_id: 1,
        pid: 123,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: "com.apple.Finder".to_string(),
        title: "Finder".to_string(),
        identifier: "finder-main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
    };

    let state = PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: None,
        displays: Vec::new(),
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: None,
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                columns: vec![SavedColumn::Single(window)],
            }],
        }],
    };

    let matched = state.find_match(1, 123, "com.apple.Finder");

    assert!(matched.is_some());
    let (ws_id, virt_idx, col_idx, _) = matched.unwrap();
    assert_eq!(ws_id, TEST_WORKSPACE_ID);
    assert_eq!(virt_idx, 1);
    assert_eq!(col_idx, 0);
}

#[test]
fn test_state_extraction() {
    use crate::ecs::state::SavedColumn;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    // Initial world run to setup windows
    harness.app.update();

    let world = harness.world();
    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &windows, &apps);

    assert_eq!(state.workspaces.len(), 1);
    assert_eq!(state.active_display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.displays.len(), 1);
    assert_eq!(state.displays[0].display_id, TEST_DISPLAY_ID);
    assert_eq!(state.displays[0].workspace_ids, vec![TEST_WORKSPACE_ID]);
    assert!(state.displays[0].active);
    assert_eq!(state.workspaces[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.workspaces[0].active_virtual_index, Some(0));
    assert_eq!(state.workspaces[0].strips.len(), 1);
    assert_eq!(state.workspaces[0].strips[0].columns.len(), 1);

    if let SavedColumn::Single(ref win) = state.workspaces[0].strips[0].columns[0] {
        assert_eq!(win.window_id, 0); // MockWindow::new(i, ...)
        assert_eq!(win.bundle_id, "test");
    } else {
        panic!("Expected SavedColumn::Single");
    }
}

#[test]
fn test_state_serializes_display_and_active_virtual_workspace() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    harness.app.update();

    let world = harness.world();
    let mut active_display_query =
        world.query_filtered::<Entity, With<crate::ecs::ActiveDisplayMarker>>();
    let display_entity = active_display_query
        .single(world)
        .expect("active display should exist");
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 2),
        ChildOf(display_entity),
    ));

    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &windows, &apps);

    assert_eq!(state.version, 3);
    assert_eq!(state.active_display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(
        state.displays,
        vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }]
    );
    assert_eq!(state.workspaces.len(), 1);
    assert_eq!(state.workspaces[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.workspaces[0].active_virtual_index, Some(0));
    assert_eq!(state.workspaces[0].strips.len(), 2);

    let json = serde_json::to_value(&state).expect("state should serialize");
    assert_eq!(json["active_display_id"], TEST_DISPLAY_ID);
    assert_eq!(json["displays"][0]["display_id"], TEST_DISPLAY_ID);
    assert_eq!(
        json["displays"][0]["workspace_ids"],
        serde_json::json!([TEST_WORKSPACE_ID])
    );
    assert_eq!(json["workspaces"][0]["display_id"], TEST_DISPLAY_ID);
    assert_eq!(json["workspaces"][0]["active_virtual_index"], 0);
}

#[test]
fn test_state_extraction_includes_parentless_layout_strips() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(0);

    harness.app.update();

    let world = harness.world();
    let parentless_workspace_id = TEST_WORKSPACE_ID + 1;
    world.spawn(LayoutStrip::new(parentless_workspace_id, 0));

    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &windows, &apps);

    let parentless_workspace = state
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == parentless_workspace_id)
        .expect("parentless layout strip should be saved");
    assert_eq!(parentless_workspace.display_id, None);
    assert_eq!(parentless_workspace.active_virtual_index, None);
    assert_eq!(parentless_workspace.strips.len(), 1);
    assert_eq!(parentless_workspace.strips[0].virtual_index, 0);

    assert!(
        state
            .displays
            .iter()
            .all(|display| !display.workspace_ids.contains(&parentless_workspace_id)),
        "parentless layout strip should not be associated with any display"
    );
}

#[test]
fn test_state_load_rejects_unsupported_version() {
    let path = unique_state_path("unsupported-version");
    std::fs::write(
        &path,
        r#"{"version":1,"timestamp":123456789,"workspaces":[]}"#,
    )
    .expect("state fixture should write");

    assert!(PaneruState::load_from_file(&path).is_none());

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_state_save_is_loadable_from_path() {
    let state = PaneruState {
        version: 3,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            uuid: None,
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: Vec::new(),
        }],
    };
    let path = unique_state_path("save-load");

    state
        .save_to_file(&path)
        .expect("state should save to requested path");

    let loaded = PaneruState::load_from_file(&path).expect("state should load from saved path");
    assert_eq!(loaded, state);

    let _ = std::fs::remove_file(path);
}

#[test]
fn exit_save_uses_the_layout_state_file_for_its_world() {
    use crate::tests::TestHarness;

    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce;

    use crate::ecs::state::{LayoutStateFile, cleanup_on_exit};

    struct RemoveOnDrop(std::path::PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(std::time::Duration::from_secs(1));
    let path = unique_state_path("exit-save");
    let _cleanup = RemoveOnDrop(path.clone());
    let world = harness.world();
    assert!(!world.contains_resource::<LayoutStateFile>());
    world.insert_resource(LayoutStateFile(path.clone()));
    world.write_message(AppExit::Success);
    world
        .run_system_once(cleanup_on_exit)
        .expect("save on exit");

    let saved = PaneruState::load_from_file(&path).expect("layout saved to the world's path");
    assert!(
        saved
            .workspaces
            .iter()
            .any(|space| space.workspace_id == TEST_WORKSPACE_ID)
    );
}

fn unique_state_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "paneru-{name}-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos()
    ))
}

#[test]
fn restore_plan_compacts_missing_windows_and_preserves_active_virtual_row() {
    use crate::ecs::restore::{PlannedColumn, RestorePlanner};

    let mut world = World::new();
    let present_tab = world.spawn_empty().id();
    let present_stack_tab = world.spawn_empty().id();

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(1),
        strips: vec![
            SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(
                    10,
                    110,
                    "com.example.missing",
                    "Missing",
                ))],
            },
            SavedStrip {
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Tabs(vec![
                        saved_window(11, 111, "com.example.missing", "Missing Tab"),
                        saved_window(12, 112, "com.example.editor", "Editor"),
                    ]),
                    SavedColumn::Stack(
                        vec![
                            SavedStackItem::Single(saved_window(
                                13,
                                113,
                                "com.example.missing",
                                "Missing Stack",
                            )),
                            SavedStackItem::Tabs(vec![
                                saved_window(14, 114, "com.example.terminal", "Terminal"),
                                saved_window(15, 115, "com.example.missing", "Missing Stack Tab"),
                            ]),
                        ],
                        None,
                    ),
                ],
            },
        ],
    }]);
    let current = vec![
        current_window(present_tab, 12, 112, "com.example.editor", "Editor"),
        current_window(
            present_stack_tab,
            14,
            114,
            "com.example.terminal",
            "Terminal",
        ),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(plan.strips.len(), 1);
    assert_eq!(plan.strips[0].workspace_id, TEST_WORKSPACE_ID);
    assert_eq!(plan.strips[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(plan.strips[0].virtual_index, 1);
    assert_eq!(
        plan.active_virtual_by_workspace.get(&TEST_WORKSPACE_ID),
        Some(&1)
    );
    assert_eq!(
        plan.strips[0].columns,
        vec![
            PlannedColumn::Single(present_tab),
            PlannedColumn::Single(present_stack_tab),
        ]
    );
    assert_eq!(
        plan.consumed_entities,
        [present_tab, present_stack_tab].into_iter().collect()
    );
    assert_eq!(plan.ignored_missing_windows, 4);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_carries_the_tabbed_active_entity_when_it_survives() {
    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let top = world.spawn_empty().id();
    let active = world.spawn_empty().id();
    let bottom = world.spawn_empty().id();

    let top_saved = saved_window(30, 130, "com.example.top", "Top");
    let active_saved = saved_window(31, 131, "com.example.active", "Active");
    let bottom_saved = saved_window(32, 132, "com.example.bottom", "Bottom");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Stack(
                vec![
                    SavedStackItem::Single(top_saved.clone()),
                    SavedStackItem::Single(active_saved.clone()),
                    SavedStackItem::Single(bottom_saved.clone()),
                ],
                Some(active_saved.clone()),
            )],
        }],
    }]);
    let current = vec![
        current_window(top, 30, 130, "com.example.top", "Top"),
        current_window(active, 31, 131, "com.example.active", "Active"),
        current_window(bottom, 32, 132, "com.example.bottom", "Bottom"),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(
        plan.strips[0].columns,
        vec![PlannedColumn::Stack(
            vec![
                PlannedStackItem::Single(top),
                PlannedStackItem::Single(active),
                PlannedStackItem::Single(bottom),
            ],
            Some(active),
        )]
    );
}

#[test]
fn restore_plan_drops_the_tabbed_active_entity_when_it_fails_to_match() {
    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let top = world.spawn_empty().id();
    let bottom = world.spawn_empty().id();

    let top_saved = saved_window(40, 140, "com.example.top", "Top");
    let active_saved = saved_window(41, 141, "com.example.active", "Active");
    let bottom_saved = saved_window(42, 142, "com.example.bottom", "Bottom");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Stack(
                vec![
                    SavedStackItem::Single(top_saved.clone()),
                    SavedStackItem::Single(active_saved.clone()),
                    SavedStackItem::Single(bottom_saved.clone()),
                ],
                Some(active_saved),
            )],
        }],
    }]);
    // The saved active tab ("Active") is missing; only its siblings return.
    let current = vec![
        current_window(top, 40, 140, "com.example.top", "Top"),
        current_window(bottom, 42, 142, "com.example.bottom", "Bottom"),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(
        plan.strips[0].columns,
        vec![PlannedColumn::Stack(
            vec![
                PlannedStackItem::Single(top),
                PlannedStackItem::Single(bottom),
            ],
            None,
        )]
    );
}

#[test]
fn restore_plan_prefers_later_hard_match_over_earlier_fallback_match() {
    use crate::ecs::restore::{PlannedColumn, RestorePlanner};

    let mut world = World::new();
    let current_x = world.spawn_empty().id();
    let saved_a = saved_window(20, 120, "com.example.notes", "Daily Notes");
    let saved_b = saved_window(21, 121, "com.example.notes", "Daily Notes");
    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![
            SavedStrip {
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_a)],
            },
            SavedStrip {
                virtual_index: 1,
                columns: vec![SavedColumn::Single(saved_b)],
            },
        ],
    }]);
    let current = vec![current_window(
        current_x,
        21,
        121,
        "com.example.notes",
        "Daily Notes",
    )];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(plan.strips.len(), 1);
    assert_eq!(plan.strips[0].virtual_index, 1);
    assert_eq!(
        plan.strips[0].columns,
        vec![PlannedColumn::Single(current_x)]
    );
    assert_eq!(plan.consumed_entities, [current_x].into_iter().collect());
    assert_eq!(plan.ignored_missing_windows, 1);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_skips_ambiguous_fallback_match() {
    use crate::ecs::restore::{CurrentWindowIdentity, RestorePlanner};

    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let saved = saved_window(20, 120, "com.example.notes", "Daily Notes");
    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: None,
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved)],
        }],
    }]);
    let current = vec![
        CurrentWindowIdentity::fallback_only(first, "com.example.notes", "Daily Notes"),
        CurrentWindowIdentity::fallback_only(second, "com.example.notes", "Daily Notes"),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(plan.strips, []);
    assert!(plan.active_virtual_by_workspace.is_empty());
    assert!(plan.consumed_entities.is_empty());
    assert_eq!(plan.ignored_missing_windows, 0);
    assert_eq!(plan.skipped_ambiguous_matches, 1);
}

#[test]
fn restore_plan_expands_live_tab_groups_without_missing_or_fallback_steal() {
    use bevy::ecs::entity::EntityHashMap;

    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let active_tab = world.spawn_empty().id();
    let bg_tab = world.spawn_empty().id();
    let unrelated_same_title = world.spawn_empty().id();
    let stack_a = world.spawn_empty().id();
    let stack_b = world.spawn_empty().id();
    let stack_c = world.spawn_empty().id();
    let fs_a = world.spawn_empty().id();
    let fs_b = world.spawn_empty().id();

    let saved_active = saved_window(80, 1509, "com.mitchellh.ghostty", "~");
    let saved_bg = saved_window(36735, 1509, "com.mitchellh.ghostty", "~/Downloads");
    let saved_stack_a = saved_window(10, 1509, "com.mitchellh.ghostty", "A");
    let saved_stack_b = saved_window(11, 1509, "com.mitchellh.ghostty", "B");
    let saved_stack_c = saved_window(12, 1509, "com.mitchellh.ghostty", "C");
    let saved_fs_a = saved_window(20, 1509, "com.mitchellh.ghostty", "FS");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![
            SavedStrip {
                virtual_index: 0,
                columns: vec![
                    SavedColumn::Single(saved_bg),
                    SavedColumn::Single(saved_active),
                    SavedColumn::Stack(
                        vec![
                            SavedStackItem::Single(saved_stack_a),
                            SavedStackItem::Single(saved_stack_b.clone()),
                            SavedStackItem::Single(saved_stack_c),
                        ],
                        Some(saved_stack_b),
                    ),
                ],
            },
            SavedStrip {
                virtual_index: 1,
                columns: vec![SavedColumn::Fullscreen(saved_fs_a)],
            },
        ],
    }]);

    let current = vec![
        current_window(active_tab, 80, 1509, "com.mitchellh.ghostty", "~"),
        current_window(bg_tab, 36735, 1509, "com.mitchellh.ghostty", "~/Downloads"),
        current_window(
            unrelated_same_title,
            99999,
            1509,
            "com.mitchellh.ghostty",
            "~",
        ),
        current_window(stack_a, 10, 1509, "com.mitchellh.ghostty", "A"),
        current_window(stack_b, 11, 1509, "com.mitchellh.ghostty", "B"),
        current_window(stack_c, 12, 1509, "com.mitchellh.ghostty", "C"),
        current_window(fs_a, 20, 1509, "com.mitchellh.ghostty", "FS"),
        current_window(fs_b, 21, 1509, "com.mitchellh.ghostty", "FS tab 2"),
    ];

    let mut live_tabs = EntityHashMap::default();
    for pair in [[active_tab, bg_tab], [stack_a, stack_b], [fs_a, fs_b]] {
        live_tabs.insert(pair[0], pair.to_vec());
        live_tabs.insert(pair[1], pair.to_vec());
    }

    let plan = RestorePlanner::new(&state)
        .with_live_tabs(live_tabs, false)
        .plan(&current);

    assert_eq!(plan.strips.len(), 2);
    assert_eq!(
        plan.strips[0].columns,
        vec![
            PlannedColumn::Tabs(vec![active_tab, bg_tab]),
            PlannedColumn::Stack(
                vec![
                    PlannedStackItem::Tabs(vec![stack_a, stack_b]),
                    PlannedStackItem::Single(stack_c),
                ],
                Some(stack_b),
            ),
        ]
    );
    assert_eq!(
        plan.strips[1].columns,
        vec![PlannedColumn::Tabs(vec![fs_a, fs_b])]
    );
    assert!(
        !plan.consumed_entities.contains(&unrelated_same_title),
        "already-grouped tab sibling must not fall back onto an unrelated same-title window"
    );
    assert_eq!(plan.ignored_missing_windows, 0);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_respects_trust_saved_tabs_flag() {
    use bevy::ecs::entity::EntityHashMap;

    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let e0 = world.spawn_empty().id();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();
    let s0 = saved_window(1, 100, "com.example.term", "One");
    let s1 = saved_window(2, 100, "com.example.term", "Two");
    let s2 = saved_window(3, 100, "com.example.term", "Three");
    let s3 = saved_window(4, 100, "com.example.term", "Four");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            virtual_index: 0,
            columns: vec![
                SavedColumn::Tabs(vec![s0, s1]),
                SavedColumn::Stack(vec![SavedStackItem::Tabs(vec![s2, s3.clone()])], Some(s3)),
            ],
        }],
    }]);
    let current = vec![
        current_window(e0, 1, 100, "com.example.term", "One"),
        current_window(e1, 2, 100, "com.example.term", "Two"),
        current_window(e2, 3, 100, "com.example.term", "Three"),
        current_window(e3, 4, 100, "com.example.term", "Four"),
    ];

    // Live setup restore (`trust_saved_tabs = false`) does not invent Tabs for
    // detached windows.
    let setup_plan = RestorePlanner::new(&state)
        .with_live_tabs(EntityHashMap::default(), false)
        .plan(&current);
    assert_eq!(
        setup_plan.strips[0].columns,
        vec![
            PlannedColumn::Single(e0),
            PlannedColumn::Single(e1),
            PlannedColumn::Stack(
                vec![PlannedStackItem::Single(e2), PlannedStackItem::Single(e3)],
                Some(e3),
            ),
        ]
    );

    // Cold startup restore (`trust_saved_tabs = true`) still reconstructs saved
    // native tab groups.
    let startup_plan = RestorePlanner::new(&state)
        .with_live_tabs(EntityHashMap::default(), true)
        .plan(&current);
    assert_eq!(
        startup_plan.strips[0].columns,
        vec![
            PlannedColumn::Tabs(vec![e0, e1]),
            PlannedColumn::Tabs(vec![e2, e3]),
        ]
    );
}

fn restore_state(workspaces: Vec<SavedWorkspace>) -> PaneruState {
    PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: Vec::new(),
        workspaces,
    }
}

fn saved_window(window_id: WinID, pid: Pid, bundle_id: &str, title: &str) -> SavedWindow {
    SavedWindow {
        width_ratio: None,
        window_id,
        pid,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: bundle_id.to_string(),
        title: title.to_string(),
        identifier: "main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
    }
}

fn current_window(
    entity: Entity,
    window_id: WinID,
    pid: Pid,
    bundle_id: &str,
    title: &str,
) -> CurrentWindowIdentity {
    CurrentWindowIdentity {
        entity,
        window_id,
        pid,
        bundle_id: bundle_id.to_string(),
        title: title.to_string(),
        identifier: "main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        workspace_id: None,
    }
}

/// A tiled window reports the share it was given; a floating one none.
#[test]
fn test_query_state_reports_a_tiled_windows_width_share() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::{TestHarness, find_window_entity};

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();
    let world = harness.world();
    let entity = find_window_entity(1, world);
    world.entity_mut(entity).insert(crate::ecs::WidthRatio(0.3));

    let state = extract_query_state(world).expect("query state extraction");
    let shares: Vec<(i32, Option<f64>)> = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .map(|window| (window.window_id, window.width_share))
        .collect();
    assert!(shares.contains(&(1, Some(0.3))), "{shares:?}");

    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Manage),
    });
    harness.advance(std::time::Duration::from_millis(500));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    let floating = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .find(|window| window.window_id == 1)
        .expect("the window is still reported");
    assert!(floating.floating);
    assert_eq!(floating.width_share, None);
}

#[test]
fn test_query_state_contract_exposes_active_virtual_workspace_and_windows() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    harness.app.update();

    let world = harness.world();
    let mut active_display_query =
        world.query_filtered::<Entity, With<crate::ecs::ActiveDisplayMarker>>();
    let display_entity = active_display_query
        .single(world)
        .expect("active display should exist");
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 2),
        ChildOf(display_entity),
    ));

    let state = extract_query_state(world).expect("query state extraction");

    assert_eq!(state.version, 1);
    assert_eq!(state.active.virtual_workspace_number, Some(1));
    assert_eq!(state.active.native_workspace_id, Some(TEST_WORKSPACE_ID));
    assert_eq!(state.active.focused_window_id, Some(0));
    assert_eq!(state.active.focused_bundle_id.as_deref(), Some("test"));
    assert_eq!(state.virtual_workspaces.len(), 3);
    assert_eq!(state.virtual_workspaces[0].number, 1);
    assert!(state.virtual_workspaces[0].active);
    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert_eq!(state.virtual_workspaces[0].windows[0].window_id, 0);
    assert_eq!(state.virtual_workspaces[0].windows[0].bundle_id, "test");
    assert!(state.virtual_workspaces[0].windows[0].focused);
    assert_eq!(state.virtual_workspaces[1].number, 2);
    assert_eq!(state.virtual_workspaces[1].windows, []);
    assert_eq!(state.virtual_workspaces[2].number, 3);
    assert_eq!(state.virtual_workspaces[2].windows, []);

    let json = serde_json::to_value(&state).expect("query state should serialize");
    assert_eq!(json["active"]["virtual_workspace_number"], 1);
    assert_eq!(
        json["virtual_workspaces"][0]["windows"][0]["bundle_id"],
        "test"
    );
}

#[test]
fn test_query_state_exposes_window_role_and_subrole() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_window(1, |window| window.subrole = "AXDialog".to_string())
        // An empty mock subrole models a window without an `AXSubrole` attribute.
        .with_window(2, |window| window.subrole = String::new());

    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");
    let windows = &state.virtual_workspaces[0].windows;
    let window = |id| {
        windows
            .iter()
            .find(|window| window.window_id == id)
            .unwrap_or_else(|| panic!("window {id} missing from query state"))
    };

    assert_eq!(window(0).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(0).subrole.as_deref(), Some("AXStandardWindow"));
    assert_eq!(window(1).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(1).subrole.as_deref(), Some("AXDialog"));
    assert_eq!(window(2).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(2).subrole, None);

    let json = serde_json::to_value(&state).expect("query state should serialize");
    let json_window = |id: i32| {
        json["virtual_workspaces"][0]["windows"]
            .as_array()
            .expect("windows array")
            .iter()
            .find(|window| window["window_id"] == id)
            .unwrap_or_else(|| panic!("window {id} missing from JSON"))
            .clone()
    };
    assert_eq!(json_window(1)["role"], "AXWindow");
    assert_eq!(json_window(1)["subrole"], "AXDialog");
    assert!(json_window(2)["subrole"].is_null());
}

#[test]
fn test_query_state_includes_floating_windows() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Manage),
    });
    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");

    assert_eq!(state.active.focused_window_id, Some(0));
    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert!(state.virtual_workspaces[0].windows[0].focused);
    assert!(state.virtual_workspaces[0].windows[0].floating);
    assert_eq!(state.virtual_workspaces[0].windows[0].column, None);
    assert_eq!(state.virtual_workspaces[0].windows[0].row, None);
}

#[test]
fn test_query_state_reports_each_tiled_window_column_and_row() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let world = harness.world();
    let mut strips = world.query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>();
    let mut strip = strips.single_mut(world).expect("active workspace");
    let last = strip.all_windows()[2];
    strip
        .stack(last)
        .expect("the last column stacks onto its neighbour");

    let state = extract_query_state(world).expect("query state extraction");
    let positions = state.virtual_workspaces[0]
        .windows
        .iter()
        .map(|window| (window.column, window.row))
        .collect::<Vec<_>>();

    assert_eq!(
        positions,
        vec![(Some(0), Some(0)), (Some(1), Some(0)), (Some(1), Some(1))],
        "a stacked window shares its column and sits in the row below"
    );
}

#[test]
fn test_query_state_reports_a_stack_shown_as_tabs() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let world = harness.world();
    let mut strips = world.query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>();
    let mut strip = strips.single_mut(world).expect("active workspace");
    let last = strip.all_windows()[2];
    strip
        .stack(last)
        .expect("the last column stacks onto its neighbour");
    let tabbed = |world: &mut World| {
        extract_query_state(world)
            .expect("query state extraction")
            .virtual_workspaces[0]
            .windows
            .iter()
            .map(|window| window.tabbed)
            .collect::<Vec<_>>()
    };
    assert_eq!(tabbed(world), vec![false, false, false], "a split stack");

    let mut strip = strips.single_mut(world).expect("active workspace");
    assert_eq!(strip.toggle_tabbed_display(last), Some(true));
    assert_eq!(
        tabbed(world),
        vec![false, true, true],
        "every window of the stack, and only those, is shown as a tab"
    );
    let set = extract_window_set(world).expect("window set extraction");
    assert_eq!(
        set.current().expect("active workspace").columns[1].selected,
        1,
        "window set selected index tracks the active tab of a tabbed stack"
    );

    let mut strip = strips.single_mut(world).expect("active workspace");
    assert_eq!(strip.toggle_tabbed_display(last), Some(false));
    assert_eq!(tabbed(world), vec![false, false, false], "split again");
}

#[test]
fn test_query_state_assigns_float_only_to_active_row() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Manage),
    });
    harness.app.update();

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let active_strip_entity = world
        .query_filtered::<Entity, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace");
    world
        .entity_mut(active_strip_entity)
        .remove::<SelectedVirtualMarker>();
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 1),
        ChildOf(display_entity),
        SelectedVirtualMarker,
    ));

    let state = extract_query_state(world).expect("query state extraction");
    let occurrences = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .filter(|window| window.window_id == 0)
        .count();
    let active = state
        .virtual_workspaces
        .iter()
        .find(|workspace| workspace.active)
        .expect("active workspace state");

    assert_eq!(occurrences, 1);
    assert_eq!(active.windows[0].window_id, 0);
}

#[test]
fn test_query_state_shown_is_the_row_each_space_shows() {
    use crate::tests::EXT_WORKSPACE_ID;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let (active_strip_entity, active_index) = world
        .query_filtered::<(Entity, &LayoutStrip), With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|(entity, strip)| (entity, strip.virtual_index))
        .expect("active workspace");

    // On the focused space, a selection that has moved off the active row
    // leaves the active row the one shown.
    world
        .entity_mut(active_strip_entity)
        .remove::<SelectedVirtualMarker>();
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, active_index + 1),
        ChildOf(display_entity),
        SelectedVirtualMarker,
    ));
    // A space without focus shows its selected row, not its lowest-numbered.
    for index in 0..3 {
        let mut strip = world.spawn((
            LayoutStrip::new(EXT_WORKSPACE_ID, index),
            ChildOf(display_entity),
        ));
        if index == 2 {
            strip.insert(SelectedVirtualMarker);
        }
    }

    let state = extract_query_state(world).expect("query state extraction");
    let shown = |space: u64, number: u32| {
        state
            .virtual_workspaces
            .iter()
            .find(|row| row.native_workspace_id == space && row.number == number)
            .unwrap_or_else(|| panic!("row {space}/{number} missing from the query state"))
            .shown
    };

    assert!(shown(TEST_WORKSPACE_ID, active_index + 1), "the active row");
    assert!(
        !shown(TEST_WORKSPACE_ID, active_index + 2),
        "selected, not active"
    );
    assert!(
        !shown(EXT_WORKSPACE_ID, 1),
        "parked, though lowest-numbered"
    );
    assert!(!shown(EXT_WORKSPACE_ID, 2), "parked");
    assert!(
        shown(EXT_WORKSPACE_ID, 3),
        "selected on a space without focus"
    );
}

#[test]
fn test_query_state_tolerates_workspace_query_failure() {
    use crate::config::{Config, MainOptions, WindowParams};
    use crate::errors::Error;
    use crate::manager::MockWindowManagerApi;
    use crate::tests::harness::TestHarness;

    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_workspace_window(1, TEST_WORKSPACE_ID, |_| {});
    harness.app.update();
    harness.app.update();

    let mut window_manager = MockWindowManagerApi::new();
    window_manager
        .expect_windows_in_workspace()
        .returning(|_| Err(Error::Generic("workspace query failed".to_string())));
    harness
        .world()
        .insert_resource(WindowManager(Box::new(window_manager)));

    let state =
        extract_query_state(harness.world()).expect("query state should survive workspace failure");
    assert_eq!(state.virtual_workspaces.len(), 1);

    let set =
        extract_window_set(harness.world()).expect("window set should survive workspace failure");
    assert_eq!(set.displays().len(), 1);
}

#[test]
fn test_query_state_includes_configured_floating_windows() {
    use crate::config::{Config, MainOptions, WindowParams};
    use crate::tests::harness::TestHarness;

    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness.app.update();
    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");

    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert!(state.virtual_workspaces[0].windows[0].floating);
}

#[test]
fn test_query_state_tracks_float_after_virtual_workspace_is_reaped() {
    use crate::commands::{Command, MoveFocus, Operation};
    use crate::config::{Config, MainOptions};
    use crate::tests::harness::TestHarness;

    let config: Config = (
        MainOptions {
            reap_empty_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1],
        )
        .with_windows(1);

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(0)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(3, |world, _state| {
            let state = extract_query_state(world).expect("query state extraction");
            let active = state
                .virtual_workspaces
                .iter()
                .find(|workspace| workspace.active)
                .expect("active virtual workspace");

            assert_eq!(state.active.virtual_workspace_number, Some(1));
            assert_eq!(state.active.focused_window_id, Some(0));
            assert!(
                !state.virtual_workspaces.iter().any(|workspace| {
                    workspace.native_workspace_id == TEST_WORKSPACE_ID && workspace.number == 2
                }),
                "the empty remembered row should be reaped"
            );
            assert_eq!(active.windows.len(), 1);
            assert!(active.windows[0].focused);
            assert!(active.windows[0].floating);
        })
        .on_iteration(4, |world, state| {
            state.update_window(0, |window| window.workspace_id = TEST_WORKSPACE_ID + 1);
            let moved = extract_query_state(world).expect("query state extraction");
            let original_workspace = moved
                .virtual_workspaces
                .iter()
                .find(|workspace| workspace.native_workspace_id == TEST_WORKSPACE_ID)
                .expect("original native workspace");
            let live_workspace = moved
                .virtual_workspaces
                .iter()
                .find(|workspace| workspace.native_workspace_id == TEST_WORKSPACE_ID + 1)
                .expect("live native workspace");

            assert_eq!(original_workspace.windows, []);
            assert_eq!(live_workspace.windows.len(), 1);
            assert!(live_workspace.windows[0].floating);
        })
        .run(commands);
}

/// Builds the `WindowSet` a Lua handler would be given, from the live world.
fn extract_window_set(
    world: &mut World,
) -> crate::errors::Result<crate::types::windowset::WindowSet> {
    use crate::ecs::state::QueryStateParams;

    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);
    let params = system_state.get(world)?;
    Ok(params.extract_window_set())
}

#[test]
fn test_window_set_keeps_the_column_structure_a_flat_query_loses() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::ColumnKind;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");

    assert_eq!(set.displays().len(), 1);
    let display = &set.displays()[0];
    assert_eq!(display.id, TEST_DISPLAY_ID);
    assert!(display.active);

    let workspace = set.current().expect("an active workspace");
    assert_eq!(workspace.number, 1);
    assert_eq!(workspace.native_id, TEST_WORKSPACE_ID);
    assert_eq!(
        workspace.columns.len(),
        3,
        "three unstacked windows are three columns"
    );
    for column in workspace.columns.iter() {
        assert_eq!(column.kind, ColumnKind::Single);
        assert_eq!(column.windows.len(), 1);
    }

    // ...and that structure is what makes adjacency answerable at all.
    let leftmost = workspace.columns[0].top().expect("a window").id;
    let middle = workspace.columns[1].top().expect("a window").id;
    assert_eq!(set.east(leftmost), Some(middle));
    assert_eq!(set.west(middle), Some(leftmost));
    assert_eq!(set.column_of(middle), Some(1));
}

#[test]
fn test_window_set_reports_focus_and_window_identity() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");

    let focused = set.focused().expect("something should be focused");
    let window = set
        .window(focused)
        .expect("the focused window is in the set");
    assert!(window.focused);
    assert!(window.managed, "a tiled window is managed");
    assert!(!window.floating);
    assert_eq!(window.bundle_id, "test");
    assert!(window.frame.is_some(), "a laid-out window has a frame");
    assert_eq!(
        set.windows().filter(|window| window.focused).count(),
        1,
        "exactly one window is focused"
    );
}

#[test]
fn test_window_set_marks_floating_windows_outside_the_strip() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Manage),
    });
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = set.current().expect("an active workspace");

    assert!(
        workspace.columns.is_empty(),
        "a floating window holds no column, even though the strip still tracks it"
    );
    assert_eq!(workspace.floating.len(), 1);
    assert!(workspace.floating[0].floating);
    assert!(!workspace.floating[0].managed);
}

#[test]
fn test_layout_ops_apply_to_the_named_window_not_the_focused_one() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = before.current().expect("an active workspace");
    let order: Vec<i32> = workspace
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(order.len(), 3);
    let focused = before.focused().expect("something is focused");

    // Swap the two windows that are *not* focused: every existing command
    // handler would have acted on the focused one instead.
    let (left, right) = (order[1], order[2]);
    assert!(
        left != focused && right != focused,
        "swapping unfocused windows"
    );

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Swap(left, right)]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let swapped: Vec<i32> = after
        .current()
        .expect("an active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(swapped, vec![order[0], right, left]);
    assert_eq!(after.focused(), Some(focused), "the focus did not move");
}

#[test]
fn test_layout_op_place_reorders_and_ignores_invalid_destinations() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();
    let layout = |harness: &mut TestHarness| {
        let state = extract_window_set(harness.world()).unwrap();
        let columns = state
            .current()
            .unwrap()
            .columns
            .iter()
            .map(|column| column.top().unwrap().id)
            .collect::<Vec<_>>();
        (columns, state.focused())
    };
    let (before, focused) = layout(&mut harness);
    let window = before[0];
    for (workspace, index) in [(1, 2), (1, 3), (0, 0)] {
        harness.world().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::Place {
                window,
                space: TEST_WORKSPACE_ID,
                workspace,
                index: Some(index),
                onto: None,
            }]),
        });
        harness.app.update();
        assert_eq!(
            layout(&mut harness),
            (vec![before[1], before[2], window], focused)
        );
    }
}

#[test]
fn test_layout_op_stack_lands_in_the_named_column() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    // Onto the first column, not the middle one that sits to its left: the
    // window set promised the script `onto`'s column, and so should the layout.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(columns(&mut harness), vec![vec![first, last], vec![middle]]);
}

#[test]
fn test_layout_op_stack_onto_fullscreen_column_leaves_window_in_place() {
    use crate::commands::Command;
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    let first_entity = find_window_entity(first, harness.world());
    let middle_entity = find_window_entity(middle, harness.world());
    let last_entity = find_window_entity(last, harness.world());
    {
        let world = harness.world();
        let strip_entity = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        let mut strip = world
            .get_mut::<LayoutStrip>(strip_entity)
            .expect("layout strip");
        *strip = LayoutStrip::fullscreen(TEST_WORKSPACE_ID, first_entity);
        strip.append(middle_entity);
        strip.append(last_entity);
    }

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(
        columns(&mut harness),
        vec![vec![first], vec![middle], vec![last]],
        "refused fullscreen stack must not move `last` next to `first`"
    );
}

#[test]
fn test_layout_ops_skip_a_vanished_window_and_apply_its_neighbours() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let live = before.focused().expect("something is focused");
    let gone = 9999;
    assert!(before.window(gone).is_none(), "no such window");

    // The handler ran against a stale snapshot: one of its targets is gone.
    // That op is dropped; the rest of the batch still applies.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Focus(gone),
            LayoutOp::SetFloating {
                window: live,
                floating: true,
            },
        ]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = after.current().expect("an active workspace");
    assert!(
        workspace.floating.iter().any(|window| window.id == live),
        "the surviving op applied"
    );
}

#[test]
fn test_set_frame_places_a_floating_window() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(1);
    // Let the window settle into the strip first: a window still being added
    // is appended to the layout on the tick it appears, which would undo the
    // float on the very tick that asked for it.
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let window = before.focused().expect("something is focused");

    // xmonad's customFloating: take it out of the layout, then place it.
    let placed = Frame {
        x: 100,
        y: 120,
        width: 640,
        height: 480,
    };
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::SetFloating {
                window,
                floating: true,
            },
            LayoutOp::SetFrame {
                window,
                frame: placed,
            },
        ]),
    });
    // Several ticks: the placement has to survive the layout passes that follow,
    // not just land for one frame.
    for _ in 0..4 {
        harness.app.update();
    }

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let record = after.window(window).expect("the window survived");
    assert!(record.floating, "it should be out of the tiling layout");
    assert_eq!(
        record.frame,
        Some(placed),
        "and sitting exactly where it was put"
    );
}
/// The numbers of the test space's virtual workspaces, in order: those there
/// are, not the gaps the query state fills in.
fn workspace_numbers(world: &mut World) -> Vec<u32> {
    let mut numbers: Vec<u32> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .map(|strip| strip.virtual_index + 1)
        .collect();
    numbers.sort_unstable();
    numbers
}

#[test]
fn test_the_first_workspace_emptied_while_active_is_reaped_on_leaving() {
    use crate::commands::{Command, Direction, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Put window 0 on workspace 2 while staying on workspace 1 (which still has window 1).
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Close window 1 while workspace 1 is active: empty workspace 1 stays while shown.
    harness.mock_state.os_vanish_window(1);
    harness
        .app
        .world_mut()
        .write_message(Event::WindowDestroyed {
            window_id: 1,
            source: crate::events::DestroySource::SpaceNotification,
        });
    harness.advance(std::time::Duration::from_millis(200));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let before = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(before.active.virtual_workspace_number, Some(1));
    assert_eq!(before.virtual_workspaces[0].windows, []);

    // Leaving reaps workspace 1 and preserves workspace 2’s number.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Virtual(Direction::South)),
    });
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let after = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(after.active.virtual_workspace_number, Some(2));
    assert_eq!(
        after
            .virtual_workspaces
            .iter()
            .filter(|row| !row.windows.is_empty())
            .flat_map(|row| row.windows.iter().map(|window| window.window_id))
            .collect::<Vec<_>>(),
        vec![0],
    );
}

fn reaping(on: bool) -> Config {
    use crate::config::MainOptions;

    (
        MainOptions {
            reap_empty_workspaces: Some(on),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Emptied workspaces reaped, and the numbers after them closed up.
fn renumbering() -> Config {
    use crate::config::MainOptions;

    (
        MainOptions {
            reap_empty_workspaces: Some(true),
            renumber_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Windows 1 and 2 sent to workspaces 2 and 3, staying on 1, then window 1
/// brought back: workspace 2 is left empty, behind the active one's back.
fn empty_the_second(harness: &mut crate::tests::harness::TestHarness) {
    empty_the_second_with(harness, &mut |_| true);
}

/// As `empty_the_second`, with `before` done to the world as the last window
/// leaves.
fn empty_the_second_with(
    harness: &mut crate::tests::harness::TestHarness,
    before: &mut dyn FnMut(&mut World) -> bool,
) {
    use crate::commands::Command;
    use crate::types::windowset::LayoutOp;

    harness.advance(std::time::Duration::from_millis(100));
    for (window, workspace) in [(1, 2), (2, 3)] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
                window,
                workspace,
                follow: false,
            }]),
        });
        harness.advance(std::time::Duration::from_millis(200));
    }
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
    assert!(before(harness.world()));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 1,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
}

#[test]
fn test_a_workspace_emptied_behind_the_active_one_is_reaped_and_the_numbers_keep_their_gap() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    empty_the_second(&mut harness);

    // Three stays three: a script that remembered "3" still finds its
    // windows there.
    assert_eq!(workspace_numbers(harness.world()), vec![1, 3]);

    // And the next one down is three, over the gap.
    harness.app.world_mut().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Virtual(
            crate::commands::Direction::South,
        )),
    });
    harness.advance(std::time::Duration::from_millis(300));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(3));
}

#[test]
fn test_a_workspace_emptied_behind_the_active_one_is_reaped_and_the_numbers_close_up() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(3);
    empty_the_second(&mut harness);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Virtual(
            crate::commands::Direction::South,
        )),
    });
    harness.advance(std::time::Duration::from_millis(300));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_an_emptied_workspace_stays_with_reaping_off() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(3);
    empty_the_second(&mut harness);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
}

#[test]
fn test_the_active_workspace_stays_when_its_last_window_closes() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.mock_state.os_close_window(1);
    harness.advance(std::time::Duration::from_millis(300));

    // Shown and empty: what the display shows is still there.
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_a_workspace_shown_on_its_display_stays_when_emptied() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    // As another display's shown workspace is marked once it's not the
    // active one.
    let mut select_second = |world: &mut World| {
        let second = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
            .map(|(entity, _)| entity);
        if let Some(entity) = second {
            world.entity_mut(entity).insert(SelectedVirtualMarker);
        }
        second.is_some()
    };
    empty_the_second_with(&mut harness, &mut select_second);

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2, 3]);
}

#[test]
fn test_a_workspace_made_empty_stays() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(1);
    harness.advance(std::time::Duration::from_millis(100));
    // Viewing a number past the last makes it, empty, and shows it; viewing
    // the first again leaves it to the existing reap, which takes it then.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::View {
            workspace: 2,
            snap: true,
            space: None,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_the_first_workspace_emptied_behind_the_active_one_is_reaped() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move window 1 to workspace 2 and follow it, leaving window 0 on hidden workspace 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Closing the last window on hidden workspace 1 reaps workspace 1 right away.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
}

#[test]
fn test_the_first_workspace_emptied_is_reaped_and_the_rest_close_up() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move window 1 to workspace 2 and follow it, leaving window 0 on hidden workspace 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    // Closing the last window on hidden workspace 1 reaps it and closes workspace 2 up to 1.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));

    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_only_the_next_workspace_number_is_made_when_renumbered() {
    use crate::commands::{Command, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(1);
    harness.advance(std::time::Duration::from_millis(100));
    for index in [6, 2] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualNumber(index)),
        });
        harness.advance(std::time::Duration::from_millis(300));
        assert_eq!(workspace_numbers(harness.world()), vec![1]);
    }
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualNumber(1)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_turning_renumbering_on_closes_the_gaps_there_are() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(3);
    empty_the_second(&mut harness);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 3]);

    harness.world().insert_resource(renumbering());
    harness.advance(std::time::Duration::from_millis(100));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
}

#[test]
fn test_virtual_move_north_and_first_follow_existing_rows_without_row_zero() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(reaping(true))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move both windows to workspace 2 so workspace 1 is reaped, leaving only [2].
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);

    // On a lone workspace 2, North and First must be no-ops rather than spawning workspace 1.
    for dir in [Direction::North, Direction::First] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualMove(dir, MoveFocus::Follow)),
        });
        harness.advance(std::time::Duration::from_millis(200));
        assert_eq!(workspace_numbers(harness.world()), vec![2]);
        let state = extract_query_state(harness.world()).expect("query state extraction");
        assert_eq!(state.active.virtual_workspace_number, Some(2));
    }

    // Create workspace 4 with a gap at 3, then VirtualMove(North) crosses the gap to 2.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2, 4]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::North, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));

    // Create workspace 4 again, then VirtualMove(First) lands on first existing row (2).
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2, 4]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::First, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(2));

    // Explicit VirtualMoveNumber(0) still recreates workspace 1 on demand.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(0, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_virtual_move_north_and_first_follow_renumbered_rows() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    // Move both windows to workspace 2 so workspace 1 is reaped and 2 closes up to 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 0,
            workspace: 2,
            follow: false,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(200));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::MoveToWorkspace {
            window: 1,
            workspace: 2,
            follow: true,
        }]),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);

    // On a lone workspace 1, North and First are no-ops.
    for dir in [Direction::North, Direction::First] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::VirtualMove(dir, MoveFocus::Follow)),
        });
        harness.advance(std::time::Duration::from_millis(200));
        assert_eq!(workspace_numbers(harness.world()), vec![1]);
        let state = extract_query_state(harness.world()).expect("query state extraction");
        assert_eq!(state.active.virtual_workspace_number, Some(1));
    }

    // Skipping past the next number does nothing.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(3, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);

    // Creating workspace 2 (the next number) works, and North/First return to 1.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::North, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::First, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

fn apply_ops(
    harness: &mut crate::tests::harness::TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) -> crate::types::wire::Response {
    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops,
        respond_to: tx,
    });
    harness.app.update();
    rx.try_recv().expect("Event::Apply reply")
}

#[test]
fn test_apply_event_returns_ordered_outcomes_and_continues_past_refusals() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (w0, w1, w2) = (before[0][0], before[1][0], before[2][0]);

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();

    // Empty batch returns an empty outcome list and does not notify subscribers.
    assert_eq!(
        apply_ops(&mut harness, Vec::new()),
        Response::Applied(Vec::new())
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "empty Apply must not write LayoutOpsProcessed"
    );

    // Mixed batch returns ordered Applied/Refused outcomes and still executes later ops.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Swap(w0, w1),
                LayoutOp::Focus(9999),
                LayoutOp::Stack {
                    window: w2,
                    onto: w1,
                    tabs: false,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window 9999 is gone".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        1
    );
    assert_eq!(columns(&mut harness), vec![vec![w1, w2], vec![w0]]);

    // Multiple Event::Apply batches in one tick each receive their own reply in order.
    let (tx_a, rx_a) = async_channel::bounded(1);
    let (tx_b, rx_b) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Unstack(w2)],
        respond_to: tx_a,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![
            LayoutOp::View {
                workspace: 0,
                snap: false,
                space: None,
            },
            LayoutOp::Focus(w0),
        ],
        respond_to: tx_b,
    });
    harness.app.update();
    assert_eq!(
        rx_a.try_recv().expect("first same-tick reply"),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert_eq!(
        rx_b.try_recv().expect("second same-tick reply"),
        Response::Applied(vec![
            OpOutcome::Refused("workspaces are numbered from 1".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(columns(&mut harness), vec![vec![w1], vec![w2], vec![w0]]);
}

#[test]
fn test_apply_event_refuses_invalid_unstack_and_self_stack_without_dirtying_strip() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let first = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");

    let strip_entity = {
        let world = harness.world();
        world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip")
    };
    let strip_last_changed = |harness: &mut TestHarness| {
        harness
            .world()
            .entity(strip_entity)
            .get_ref::<LayoutStrip>()
            .expect("layout strip")
            .last_changed()
    };

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();
    let tick_before = strip_last_changed(&mut harness);

    // Refused unstack, refused self-stack, and idempotent self-swap must neither
    // mutate/mark Changed<LayoutStrip> nor emit LayoutOpsProcessed.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Unstack(first),
                LayoutOp::Stack {
                    window: first,
                    onto: first,
                    tabs: true,
                },
                LayoutOp::Swap(first, first),
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Refused("the window is not in a stack".to_string()),
            OpOutcome::Refused("cannot stack a window onto itself".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        strip_last_changed(&mut harness),
        tick_before,
        "refused or no-op strip ops must not mark LayoutStrip changed"
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "refused or no-op strip ops must not write LayoutOpsProcessed"
    );
}

#[test]
fn test_apply_event_refuses_strip_ops_on_floating_windows() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let first = before.focused().expect("focused window");
    let second = before
        .current()
        .expect("active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .find(|&id| id != first)
        .expect("second window");

    // Floating a window earlier in the batch must refuse subsequent strip-only ops in that batch.
    let floated_reason = "window was floated in this batch".to_string();
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::SetFloating {
                    window: first,
                    floating: true,
                },
                LayoutOp::Swap(first, second),
                LayoutOp::Stack {
                    window: first,
                    onto: second,
                    tabs: false,
                },
                LayoutOp::Unstack(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason),
        ])
    );

    // Once floating and focused, SetWidth must still be refused consistently with unfocused floats.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Focus(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("the window is in no strip".to_string()),
        ])
    );
}

#[test]
fn test_apply_event_cancels_resize_intent_except_focused_set_width() {
    use crate::ecs::ResizeAnchor;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let focused = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");
    let other = i32::from(focused == 0);
    let focused_entity = find_window_entity(focused, harness.world());

    harness
        .world()
        .entity_mut(focused_entity)
        .insert(ResizeAnchor(0));

    // SetWidth targeting the focused window preserves ResizeAnchor.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![LayoutOp::SetWidth {
                window: focused,
                ratio: 0.5,
            }],
        ),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        harness
            .world()
            .entity(focused_entity)
            .contains::<ResizeAnchor>(),
        "focused SetWidth via Event::Apply must keep ResizeAnchor"
    );

    // Other ops via Event::Apply cancel ResizeAnchor, matching Command::Layout.
    assert_eq!(
        apply_ops(&mut harness, vec![LayoutOp::Swap(focused, other)]),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        !harness
            .world()
            .entity(focused_entity)
            .contains::<ResizeAnchor>(),
        "non-SetWidth Event::Apply must cancel ResizeAnchor"
    );
}

/// Updates the app until `rx` holds an answer, at most `limit` times.
fn answer_within(
    harness: &mut crate::tests::harness::TestHarness,
    rx: &async_channel::Receiver<crate::types::wire::Response>,
    limit: usize,
) -> Option<crate::types::wire::Response> {
    for _ in 0..limit {
        harness.app.update();
        if let Ok(response) = rx.try_recv() {
            return Some(response);
        }
    }
    None
}

#[test]
fn layout_waiter_waits_for_motion_but_apply_does_not() {
    use crate::ecs::RepositionMarker;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![],
        respond_to: applied_to,
    });
    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 2), None);

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    assert_eq!(
        answer_within(&mut harness, &settled, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_replies_on_next_tick_when_idle() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let (tx, rx) = async_channel::bounded(1);
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // Consumes the first_tick grace frame on the arrival tick, then settles on the next.
    assert_eq!(answer_within(&mut harness, &rx, 1), None);
    assert_eq!(
        answer_within(&mut harness, &rx, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_times_out_after_two_seconds() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;
    use std::time::Duration;

    let mut harness = TestHarness::new();
    harness.world().spawn(RepositionMarker(Origin::new(0, 0)));
    let (tx, rx) = async_channel::bounded(1);
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // A large frame-clock jump must not consume the wall-clock deadline.
    harness.advance(Duration::from_secs(3));
    assert!(rx.try_recv().is_err());

    harness
        .world()
        .resource_mut::<LayoutWaiters>()
        .expire_for_test();
    harness.app.update();
    assert_eq!(rx.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiter_observes_motion_from_applied_swap() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Swap(0, 1)],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 1), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiters_answer_multiple_concurrent_and_drop_closed_receivers() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (tx1, rx1) = async_channel::bounded(1);
    let (tx2, rx2) = async_channel::bounded(1);
    let (tx_dropped, rx_dropped) = async_channel::bounded(1);
    drop(rx_dropped);

    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx1 });
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx2 });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: tx_dropped,
    });

    harness.app.update();
    assert!(!harness.world().resource::<LayoutWaiters>().is_empty());
    assert!(rx1.try_recv().is_err());
    assert!(rx2.try_recv().is_err());

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    harness.app.update();

    assert_eq!(rx1.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert_eq!(rx2.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert!(harness.world().resource::<LayoutWaiters>().is_empty());
}

#[test]
fn layout_waiter_observes_motion_from_focused_set_width() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let focused_id = {
        let world = harness.world();
        let mut query =
            world.query_filtered::<&crate::manager::Window, bevy::prelude::With<crate::ecs::FocusedMarker>>();
        query.iter(world).next().expect("focused window").id()
    };

    let (settled_to, settled) = async_channel::bounded(1);
    let (applied_to, applied) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::SetWidth {
            window: focused_id,
            ratio: 0.75,
        }],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    // Focused SetWidth inserts ResizeMarker immediately; the waiter stays
    // parked until the resize animation settles.
    assert_eq!(answer_within(&mut harness, &settled, 2), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

/// A window floated wider than the display, as one sized on a wider monitor,
/// is tiled again no wider than the display.
#[test]
fn test_a_window_tiled_again_is_no_wider_than_its_display() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }
    let before = extract_window_set(harness.world()).expect("window set extraction");
    let window = before.focused().expect("something is focused");
    let wide = TEST_DISPLAY_WIDTH * 3 / 2;
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::SetFloating {
                window,
                floating: true,
            },
            LayoutOp::SetFrame {
                window,
                frame: Frame {
                    x: 0,
                    y: 0,
                    width: wide,
                    height: 480,
                },
            },
        ]),
    });
    harness.advance(std::time::Duration::from_secs(1));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetFloating {
            window,
            floating: false,
        }]),
    });
    harness.advance(std::time::Duration::from_secs(1));

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let record = after.window(window).expect("the window survived");
    assert!(!record.floating, "tiled again");
    let width = record.frame.expect("a frame").width;
    assert!(
        width <= TEST_DISPLAY_WIDTH,
        "{width} wide on a display {TEST_DISPLAY_WIDTH} wide"
    );
}

/// Each display's workspaces, by number: whether shown, and their columns'
/// windows.
type Board = (u32, Vec<(u32, bool, Vec<Vec<WinID>>)>);
type Boards = Vec<Board>;

fn boards(harness: &mut crate::tests::harness::TestHarness) -> Boards {
    use crate::ecs::workspace::PreviousStripPosition;

    let shown: Vec<(u64, u32)> = harness
        .world()
        .query_filtered::<&LayoutStrip, Without<PreviousStripPosition>>()
        .iter(harness.world())
        .map(|strip| (strip.id(), strip.virtual_index + 1))
        .collect();
    extract_window_set(harness.world())
        .expect("window set extraction")
        .displays()
        .iter()
        .map(|display| {
            let mut workspaces: Vec<_> = display
                .workspaces
                .iter()
                .map(|workspace| {
                    let columns = workspace
                        .columns
                        .iter()
                        .map(|column| column.windows.iter().map(|window| window.id).collect())
                        .collect();
                    let number = workspace.number;
                    let shown = shown.contains(&(workspace.native_id, number));
                    (number, shown, columns)
                })
                .collect();
            workspaces.sort_by_key(|workspace| workspace.0);
            (display.id, workspaces)
        })
        .collect()
}

fn apply_layout(
    harness: &mut crate::tests::harness::TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) {
    use crate::commands::Command;

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(ops),
    });
    harness.advance(std::time::Duration::from_millis(500));
}

fn apply_answered(
    harness: &mut crate::tests::harness::TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) -> Vec<crate::types::wire::OpOutcome> {
    use crate::types::wire::Response;

    let (tx, rx) = async_channel::bounded(1);
    harness.app.world_mut().write_message(Event::Apply {
        ops,
        respond_to: tx,
    });
    let Some(Response::Applied(outcomes)) = answer_within(harness, &rx, 60) else {
        panic!("an apply is answered");
    };
    harness.advance(std::time::Duration::from_millis(500));
    outcomes
}

/// Windows 0 and 1 on workspace 1, 2 on 2, 3 on 3, of the test display.
fn three_workspaces(harness: &mut crate::tests::harness::TestHarness) {
    use crate::types::windowset::LayoutOp;

    // Past the start-up scan, which puts every window of the space back on
    // the first workspace.
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        harness,
        vec![
            LayoutOp::MoveToWorkspace {
                window: 2,
                workspace: 2,
                follow: false,
            },
            LayoutOp::MoveToWorkspace {
                window: 3,
                workspace: 3,
                follow: false,
            },
        ],
    );
}

fn move_workspace(
    harness: &mut crate::tests::harness::TestHarness,
    (space, workspace): (u64, u32),
    (to_space, to_workspace): (u64, u32),
) {
    apply_layout(
        harness,
        vec![crate::types::windowset::LayoutOp::MoveWorkspace {
            space,
            workspace,
            to_space,
            to_workspace,
        }],
    );
}

/// macOS moves a window to the space shown on the display it lands on.
fn land_on(harness: &mut crate::tests::harness::TestHarness, windows: &[WinID], space: u64) {
    for &window in windows {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = space);
    }
    harness.advance(std::time::Duration::from_secs(3));
}

/// The test config with windows animating at a real one's speed, so that a
/// resize that never arrives shows: the default is instant.
fn animated() -> Config {
    (
        crate::config::MainOptions {
            animation_speed: Some(15.0),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Asserts that `columns`' windows have stopped resizing, and each column is
/// as tall as `display`'s viewport, a stack's windows between them.
fn assert_columns_fill(
    harness: &mut crate::tests::harness::TestHarness,
    display: u32,
    columns: &[&[WinID]],
) {
    use crate::ecs::{Bounds, DockPosition, ResizeMarker};

    let world = harness.world();
    let config = world.resource::<Config>().clone();
    let height = world
        .query::<(&Display, Option<&DockPosition>)>()
        .iter(world)
        .find(|(found, _)| found.id() == display)
        .map(|(found, dock)| found.actual_display_bounds(dock, &config).height())
        .expect("the display");
    for column in columns {
        let mut total = 0;
        for &id in *column {
            let entity = crate::tests::harness::find_window_entity(id, world);
            assert!(
                world.get::<ResizeMarker>(entity).is_none(),
                "window {id} is still resizing"
            );
            total += world.get::<Bounds>(entity).expect("window bounds").0.y;
        }
        assert_eq!(total, height, "column {column:?} on display {display}");
    }
}

fn frame_width(harness: &mut crate::tests::harness::TestHarness, id: WinID) -> i32 {
    let world = harness.world();
    let entity = crate::tests::harness::find_window_entity(id, world);
    world
        .get::<crate::manager::Window>(entity)
        .expect("window")
        .frame()
        .width()
}

fn width_share(harness: &mut crate::tests::harness::TestHarness, id: WinID) -> f64 {
    let world = harness.world();
    let entity = crate::tests::harness::find_window_entity(id, world);
    world
        .get::<crate::ecs::WidthRatio>(entity)
        .expect("share")
        .0
}

/// The test display with three windows, and a second display `width` wide.
fn two_displays(width: i32) -> crate::tests::harness::TestHarness {
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = crate::tests::harness::TestHarness::new().with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, width, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(std::time::Duration::from_secs(1));
    harness
}

#[test]
fn test_layout_op_move_workspace_reorders_a_display() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2]]),
                (3, false, vec![vec![3]]),
            ]
        )]
    );

    // Up: the last first, the others a place down, the shown one still shown.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 3), (TEST_WORKSPACE_ID, 1));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, false, vec![vec![3]]),
                (2, true, vec![vec![0], vec![1]]),
                (3, false, vec![vec![2]]),
            ]
        )]
    );

    // Down: the first last, the others a place up.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (TEST_WORKSPACE_ID, 3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2]]),
                (3, false, vec![vec![3]]),
            ]
        )]
    );
}

#[test]
fn test_layout_op_move_workspace_to_another_display_keeps_its_layout() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    let widths = |harness: &mut TestHarness, display: i32| -> Vec<f64> {
        (0..3)
            .map(|id| {
                let entity = crate::tests::harness::find_window_entity(id, harness.world());
                let width = harness
                    .world()
                    .get::<crate::ecs::Bounds>(entity)
                    .expect("window bounds")
                    .0
                    .x;
                f64::from(width) / f64::from(display)
            })
            .collect()
    };
    let before = widths(&mut harness, TEST_DISPLAY_WIDTH);

    // The only one, shown, goes after the other display's: its display keeps
    // an empty first one to show.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    let expected = vec![
        (TEST_DISPLAY_ID, vec![(1, true, vec![])]),
        (
            EXT_DISPLAY_ID,
            vec![(1, true, vec![]), (2, false, vec![vec![0, 1], vec![2]])],
        ),
    ];
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(after, expected, "the stack arrives whole, parked");
    for (old, new) in before.iter().zip(widths(&mut harness, EXT_DISPLAY_WIDTH)) {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }

    land_on(&mut harness, &[0, 1, 2], EXT_WORKSPACE_ID);
    let mut settled = boards(&mut harness);
    settled.sort_by_key(|board| board.0);
    assert_eq!(settled, expected, "and stays");
}

#[test]
fn test_layout_op_move_workspace_to_another_display_takes_its_height() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0, 1], &[2]]);

    // To a taller display and back, each settled within a second.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0, 1], &[2]]);

    move_workspace(&mut harness, (EXT_WORKSPACE_ID, 2), (TEST_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0, 1], &[2]]);
}

#[test]
fn test_layout_op_move_workspace_drops_a_resize_under_way() {
    use crate::ecs::{Bounds, ResizeMarker};
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));

    // A widening the old display's height goes with, just begun.
    let world = harness.world();
    let entity = find_window_entity(1, world);
    let size = world.get::<Bounds>(entity).expect("window bounds").0;
    world
        .entity_mut(entity)
        .insert(ResizeMarker(size.with_x(size.x + 200)));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_millis(500));
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0], &[1]]);
}

fn move_the_shown_workspace_away(config: Config, left: [u32; 2]) {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(4);
    three_workspaces(&mut harness);

    // The shown first one goes ahead of the other display's: its display
    // shows the one after it.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 1));
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        after,
        vec![
            (
                TEST_DISPLAY_ID,
                vec![
                    (left[0], true, vec![vec![2]]),
                    (left[1], false, vec![vec![3]]),
                ]
            ),
            (
                EXT_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
        ]
    );
    let active = harness
        .world()
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(harness.world())
        .map(|strip| (strip.id(), strip.virtual_index))
        .expect("one active workspace");
    assert_eq!(
        active,
        (TEST_WORKSPACE_ID, left[0] - 1),
        "the neighbour is active"
    );

    land_on(&mut harness, &[0, 1], EXT_WORKSPACE_ID);
    let mut settled = boards(&mut harness);
    settled.sort_by_key(|board| board.0);
    assert_eq!(settled, after, "nothing takes the windows back");
}

#[test]
fn test_layout_op_move_workspace_shows_a_neighbour_in_its_place() {
    move_the_shown_workspace_away(reaping(false), [2, 3]);
}

#[test]
fn test_layout_op_move_workspace_closes_the_numbers_up_when_renumbered() {
    move_the_shown_workspace_away(renumbering(), [1, 2]);
}

#[test]
fn test_layout_op_move_workspace_skips_a_move_to_nowhere() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    let before = boards(&mut harness);

    // Onto itself, from a number not in use, and from 0.
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 2), (TEST_WORKSPACE_ID, 2));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 7), (TEST_WORKSPACE_ID, 1));
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 0), (TEST_WORKSPACE_ID, 1));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_layout_op_move_workspace_rejects_same_display_other_space() {
    use crate::ecs::Position;
    use crate::ecs::layout::LayoutStrip;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(100));
    let other_space = 99;
    {
        let world = harness.world();
        let display_entity = world
            .query_filtered::<Entity, With<Display>>()
            .single(world)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(other_space, 0),
            Position(Origin::default()),
            ChildOf(display_entity),
        ));
    }
    let before = boards(&mut harness);

    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (other_space, 1));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_width_a_resize_in_flight_does_not_undo_a_move_across() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    let share = width_share(&mut harness, 1);
    let before = frame_width(&mut harness, 1);
    {
        let world = harness.world();
        let entity = crate::tests::harness::find_window_entity(1, world);
        let size = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0;
        world
            .entity_mut(entity)
            .insert(crate::ecs::ResizeMarker(size));
    }
    move_workspace(&mut harness, (TEST_WORKSPACE_ID, 1), (EXT_WORKSPACE_ID, 2));
    harness.advance(std::time::Duration::from_secs(3));
    let there = frame_width(&mut harness, 1);
    assert_ne!(there, before);
    assert!(
        (f64::from(there) - share * f64::from(EXT_DISPLAY_WIDTH)).abs() <= 1.0,
        "a share of {share} is {there} px on the monitor"
    );
    assert!((width_share(&mut harness, 1) - share).abs() < 1e-9);
}

/// Windows 0 and 1 on the test display. On the other, a first workspace left
/// empty, shown, then 2 and 3 stacked on the second, and 4 on the third.
fn monitor_with_workspaces() -> crate::tests::harness::TestHarness {
    monitor_with_workspaces_and(animated())
}

fn monitor_with_workspaces_and(config: Config) -> crate::tests::harness::TestHarness {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(5);
    harness.advance(std::time::Duration::from_secs(1));
    let to_monitor = |window, workspace, onto| LayoutOp::Place {
        window,
        space: EXT_WORKSPACE_ID,
        workspace,
        index: None,
        onto,
    };
    apply_layout(&mut harness, vec![to_monitor(2, 2, None)]);
    apply_layout(
        &mut harness,
        vec![to_monitor(3, 2, Some(2)), to_monitor(4, 3, None)],
    );
    land_on(&mut harness, &[2, 3, 4], EXT_WORKSPACE_ID);
    let mut before = boards(&mut harness);
    before.sort_by_key(|board| board.0);
    assert_eq!(
        before,
        vec![
            (TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])]),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, true, vec![]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
        ],
        "set up"
    );
    harness
}

fn monitor_boards() -> Board {
    (
        crate::tests::EXT_DISPLAY_ID,
        vec![
            (1, false, vec![]),
            (2, false, vec![vec![2, 3]]),
            (3, true, vec![vec![4]]),
        ],
    )
}

/// Focus crosses from the monitor to a window on the test display, and
/// Paneru marks that window's workspace active before macOS says the active
/// display changed: for that moment the active workspace and the active
/// display are on different displays.
fn focus_crossing_to_the_test_display(config: Config) -> crate::tests::harness::TestHarness {
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces_and(config);
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(std::time::Duration::from_secs(1));
    harness.mock_state.focus_window(0);
    harness.advance(std::time::Duration::from_millis(100));

    let world = harness.world();
    let active_display = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .map(Display::id)
        .ok();
    let active_row = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|strip| (strip.id(), strip.virtual_index))
        .ok();
    assert_eq!(
        (active_display, active_row),
        (Some(EXT_DISPLAY_ID), Some((TEST_WORKSPACE_ID, 0))),
        "set up: the markers disagree"
    );
    harness
}

fn after_command(
    harness: &mut crate::tests::harness::TestHarness,
    operation: crate::commands::Operation,
) -> Boards {
    harness.world().write_message(Event::Command {
        command: crate::commands::Command::Window(operation),
    });
    harness.advance(std::time::Duration::from_secs(1));
    let mut after = boards(harness);
    after.sort_by_key(|board| board.0);
    after
}

#[test]
fn test_a_workspace_made_by_number_goes_on_its_spaces_display() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(&mut harness, crate::commands::Operation::VirtualNumber(1)),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_made_by_moving_south_goes_on_its_spaces_display() {
    use crate::commands::{Direction, Operation};

    let config: Config = (
        crate::config::MainOptions {
            animation_speed: Some(15.0),
            create_virtual_workspace_automatically: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = focus_crossing_to_the_test_display(config);
    assert_eq!(
        after_command(&mut harness, Operation::Virtual(Direction::South)),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_added_goes_on_its_spaces_display() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(&mut harness, crate::commands::Operation::VirtualAdd),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, false, vec![vec![0], vec![1]]), (2, true, vec![])]
            ),
            monitor_boards(),
        ]
    );
}

#[test]
fn test_a_workspace_made_by_sending_a_window_goes_on_its_spaces_display() {
    use crate::commands::{MoveFocus, Operation};

    let mut harness = focus_crossing_to_the_test_display(animated());
    assert_eq!(
        after_command(
            &mut harness,
            Operation::VirtualMoveNumber(1, MoveFocus::Stay)
        ),
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, true, vec![vec![1]]), (2, false, vec![vec![0]])]
            ),
            monitor_boards(),
        ]
    );
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[0]]);
}

#[test]
fn test_a_new_space_starts_on_the_display_that_lists_it() {
    let mut harness = focus_crossing_to_the_test_display(animated());
    let space = TEST_WORKSPACE_ID + 100;
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, space],
    );
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: space });
    harness.advance(std::time::Duration::from_millis(100));

    let world = harness.world();
    let displays: Vec<(Entity, u32)> = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect();
    let on = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == space)
        .and_then(|(_, parent)| {
            displays
                .iter()
                .find(|(entity, _)| *entity == parent.parent())
                .map(|(_, id)| *id)
        });
    assert_eq!(on, Some(TEST_DISPLAY_ID));
}

fn focus_on_the_monitor() -> crate::tests::harness::TestHarness {
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    apply_layout(&mut harness, vec![place(1, 2, None, None)]);
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(std::time::Duration::from_secs(1));

    let mut before = boards(&mut harness);
    before.sort_by_key(|board| board.0);
    assert_eq!(
        (before, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((EXT_WORKSPACE_ID, 3))
        ),
        "set up"
    );
    harness
}

fn active_row(harness: &mut crate::tests::harness::TestHarness) -> Option<(u64, u32)> {
    let world = harness.world();
    world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|strip| (strip.id(), strip.virtual_index + 1))
        .ok()
}

fn view(space: Option<u64>, workspace: u32) -> crate::types::windowset::LayoutOp {
    crate::types::windowset::LayoutOp::View {
        workspace,
        snap: false,
        space,
    }
}

/// macOS makes the test display the active one again, with no window focused
/// on it yet: Paneru shows the workspace its space had shown.
fn back_to_the_test_display(harness: &mut crate::tests::harness::TestHarness) -> Boards {
    harness.mock_state.set_active_display(TEST_DISPLAY_ID);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(std::time::Duration::from_secs(1));
    let mut after = boards(harness);
    after.sort_by_key(|board| board.0);
    after
}

#[test]
fn test_a_workspace_a_window_stays_out_of_is_left_out_of_sight() {
    use crate::commands::{MoveFocus, Operation};
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(100));
    after_command(
        &mut harness,
        Operation::VirtualMoveNumber(1, MoveFocus::Stay),
    );
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(std::time::Duration::from_secs(1));
    assert_eq!(
        (
            back_to_the_test_display(&mut harness),
            active_row(&mut harness)
        ),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 1))
        )
    );
}

#[test]
fn test_view_of_another_space_switches_its_display_alone() {
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 2)]),
        vec![OpOutcome::Applied]
    );
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, false, vec![vec![0]]), (2, true, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 2))
        )
    );
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[1]]);
}

#[test]
fn test_view_of_the_active_space_is_view_without_one() {
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let viewed = |space| {
        let mut harness = focus_on_the_monitor();
        apply_answered(&mut harness, vec![view(space, 2)]);
        let mut after = boards(&mut harness);
        after.sort_by_key(|board| board.0);
        (after, active_row(&mut harness))
    };
    let expected = (
        vec![
            (
                TEST_DISPLAY_ID,
                vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])],
            ),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, false, vec![]),
                    (2, true, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ],
            ),
        ],
        Some((EXT_WORKSPACE_ID, 2)),
    );
    assert_eq!(viewed(None), expected, "without a space");
    assert_eq!(
        viewed(Some(EXT_WORKSPACE_ID)),
        expected,
        "with the active one"
    );
}

#[test]
fn test_view_of_a_missing_number_makes_it_on_its_spaces_display() {
    let mut harness = focus_on_the_monitor();
    apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 3)]);
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![
                        (1, false, vec![vec![0]]),
                        (2, false, vec![vec![1]]),
                        (3, true, vec![])
                    ]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 3))
        )
    );
}

#[test]
fn test_view_of_a_workspace_already_shown_leaves_everything() {
    use crate::tests::EXT_WORKSPACE_ID;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 1)]),
        vec![crate::types::wire::OpOutcome::Applied]
    );
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        (after, active_row(&mut harness)),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((EXT_WORKSPACE_ID, 3))
        )
    );
}

/// With the test display focused, the monitor's `shown` row must be the one
/// it actually shows (its third workspace), not its lowest-numbered one: the
/// bug this guards against picked the latter because every parked row's
/// windows kept a sliver of overlap and answered the old geometry guess
/// `true` too.
#[test]
fn test_query_state_shown_follows_the_display_not_the_lowest_number() {
    use crate::tests::EXT_WORKSPACE_ID;

    let mut harness = focus_on_the_monitor();
    let state = extract_query_state(harness.world()).expect("query state extraction");

    let row = |space, number| {
        state
            .virtual_workspaces
            .iter()
            .find(|workspace| workspace.native_workspace_id == space && workspace.number == number)
            .unwrap_or_else(|| panic!("workspace {space}/{number} missing from query state"))
    };

    assert!(!row(EXT_WORKSPACE_ID, 1).shown, "parked, not shown");
    assert!(!row(EXT_WORKSPACE_ID, 2).shown, "parked, not shown");
    assert!(row(EXT_WORKSPACE_ID, 3).shown, "the monitor's own view");
    assert!(
        row(EXT_WORKSPACE_ID, 3).active,
        "and the OS-focused display"
    );

    // The test display has no OS focus, so its workspace can't be `active`,
    // but it is still the one showing there, and `shown` must say so.
    assert!(row(TEST_WORKSPACE_ID, 1).shown);
    assert!(!row(TEST_WORKSPACE_ID, 1).active);
    assert!(!row(TEST_WORKSPACE_ID, 2).shown);
}

#[test]
fn test_view_of_an_unknown_space_is_refused() {
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();
    assert_eq!(
        apply_answered(&mut harness, vec![view(Some(999), 1)]),
        vec![OpOutcome::Refused("no such space 999".to_string())]
    );
}

fn place(
    window: WinID,
    workspace: u32,
    index: Option<usize>,
    onto: Option<WinID>,
) -> crate::types::windowset::LayoutOp {
    crate::types::windowset::LayoutOp::Place {
        window,
        space: TEST_WORKSPACE_ID,
        workspace,
        index,
        onto,
    }
}

fn workspace_columns(
    harness: &mut crate::tests::harness::TestHarness,
    number: u32,
) -> Option<Vec<Vec<WinID>>> {
    boards(harness)
        .into_iter()
        .flat_map(|(_, workspaces)| workspaces)
        .find(|(n, _, _)| *n == number)
        .map(|(_, _, columns)| columns)
}

#[test]
fn test_a_workspace_placed_out_of_sight_stays_out_of_sight() {
    let mut harness = focus_on_the_monitor();
    assert_eq!(
        (
            back_to_the_test_display(&mut harness),
            active_row(&mut harness)
        ),
        (
            vec![
                (
                    TEST_DISPLAY_ID,
                    vec![(1, true, vec![vec![0]]), (2, false, vec![vec![1]])]
                ),
                monitor_boards(),
            ],
            Some((TEST_WORKSPACE_ID, 1))
        )
    );
}

#[test]
fn test_layout_op_place_puts_a_column_in_a_slot_of_another_workspace() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(3, 1, Some(1), None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![3], vec![1]])
    );
    assert_eq!(
        boards(&mut harness)
            .into_iter()
            .flat_map(|(_, workspaces)| workspaces)
            .find(|(number, _, _)| *number == 1)
            .map(|(_, shown, _)| shown),
        Some(true),
        "what was shown still is"
    );
}

#[test]
fn test_layout_op_place_reorders_within_a_workspace() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    apply_answered(&mut harness, vec![place(1, 1, Some(0), None)]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![1], vec![0]])
    );
    apply_answered(&mut harness, vec![place(1, 1, None, None)]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![1]])
    );
}

#[test]
fn test_layout_op_place_makes_the_workspace_it_names() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(1, 6, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(workspace_columns(&mut harness, 6), Some(vec![vec![1]]));
}

#[test]
fn test_layout_op_place_makes_the_next_workspace_and_only_that_when_renumbered() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(4);
    three_workspaces(&mut harness);

    let outcomes = apply_answered(&mut harness, vec![place(1, 6, None, None)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("isn't the next")),
        "{outcomes:?}"
    );
    assert_eq!(workspace_columns(&mut harness, 6), None);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0], vec![1]]),
        "a refusal moves nothing"
    );

    let outcomes = apply_answered(&mut harness, vec![place(1, 4, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(workspace_columns(&mut harness, 4), Some(vec![vec![1]]));
    let shown = boards(&mut harness)
        .into_iter()
        .flat_map(|(_, workspaces)| workspaces)
        .filter(|(_, shown, _)| *shown)
        .map(|(number, _, _)| number)
        .collect::<Vec<_>>();
    assert_eq!(shown, vec![1], "the new one is out of sight");
}

#[test]
fn test_layout_op_place_carries_a_whole_stack() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0, 1]]),
        "stacked"
    );

    apply_answered(&mut harness, vec![place(1, 2, None, None)]);
    assert_eq!(
        workspace_columns(&mut harness, 2),
        Some(vec![vec![2], vec![0, 1]])
    );
}

#[test]
fn test_layout_op_place_tiles_a_float_and_stacks_onto_a_column() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 2,
            floating: true,
        }],
    );

    let outcomes = apply_answered(&mut harness, vec![place(2, 1, Some(0), None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![2], vec![0], vec![1]]),
        "tiled where it was put"
    );

    let outcomes = apply_answered(&mut harness, vec![place(3, 1, None, Some(0))]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![2], vec![0, 3], vec![1]])
    );
}

#[test]
fn test_layout_op_place_refuses_with_a_reason_and_changes_nothing() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(4);
    three_workspaces(&mut harness);
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    let before = boards(&mut harness);

    let outcomes = apply_answered(
        &mut harness,
        vec![
            place(9999, 1, None, None),
            place(0, 0, None, None),
            place(0, 2, None, Some(2)),
            place(0, 2, None, Some(9999)),
            place(0, 3, None, Some(3)),
        ],
    );
    let refused = outcomes
        .iter()
        .map(|outcome| match outcome {
            OpOutcome::Refused(why) => why.as_str(),
            OpOutcome::Applied => "applied",
        })
        .collect::<Vec<_>>();
    assert_eq!(
        refused,
        vec![
            "window 9999 is gone",
            "workspaces are numbered from 1",
            "a stack can't be stacked onto a column; take a window out of it first",
            "window 9999 is gone",
            "a stack can't be stacked onto a column; take a window out of it first",
        ],
        "{refused:?}"
    );

    let outcomes = apply_answered(&mut harness, vec![place(0, 2, None, Some(2))]);
    assert!(matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]));
    assert_eq!(boards(&mut harness), before);
}

#[test]
fn test_layout_op_place_sends_a_column_to_another_display() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![crate::types::windowset::LayoutOp::Place {
            window: 1,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let boards = boards(&mut harness);
    let columns = |display: u32| {
        boards
            .iter()
            .filter(|(id, _)| *id == display)
            .flat_map(|(_, workspaces)| workspaces.iter())
            .find(|(number, _, _)| *number == 1)
            .map(|(_, _, columns)| columns.clone())
    };
    assert_eq!(columns(EXT_DISPLAY_ID), Some(vec![vec![1]]));
    assert!(
        !columns(TEST_DISPLAY_ID)
            .unwrap_or_default()
            .iter()
            .flatten()
            .any(|window| *window == 1),
        "it left the first display"
    );
}

#[test]
fn test_layout_op_place_sends_a_stack_to_another_display_at_its_height() {
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Stack {
            window: 1,
            onto: 0,
            tabs: false,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));

    apply_layout(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    harness.advance(std::time::Duration::from_millis(500));
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        after[1],
        (EXT_DISPLAY_ID, vec![(1, true, vec![vec![0, 1]])]),
        "the stack went whole"
    );
    assert_columns_fill(&mut harness, EXT_DISPLAY_ID, &[&[0, 1]]);
}

#[test]
fn test_layout_op_place_across_displays_and_back_keeps_the_width() {
    use crate::config::MainOptions;
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let options = MainOptions {
        padding_left: Some(4),
        padding_right: Some(4),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(std::time::Duration::from_secs(1));
    let width = |harness: &mut TestHarness| {
        let entity = crate::tests::harness::find_window_entity(1, harness.world());
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .expect("window bounds")
            .0
            .x
    };
    let before = width(&mut harness);
    for (space, workspace) in [(EXT_WORKSPACE_ID, 1), (TEST_WORKSPACE_ID, 1)] {
        apply_answered(
            &mut harness,
            vec![LayoutOp::Place {
                window: 1,
                space,
                workspace,
                index: Some(0),
                onto: None,
            }],
        );
        harness.advance(std::time::Duration::from_secs(1));
    }
    let after = width(&mut harness);
    assert!((before - after).abs() <= 1, "width {before} became {after}");
}

#[test]
fn test_a_window_placed_on_a_display_is_no_wider_than_it() {
    use crate::tests::EXT_WORKSPACE_ID;
    use crate::types::windowset::LayoutOp;

    let mut harness = monitor_with_workspaces();
    let entity = crate::tests::harness::find_window_entity(4, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::WidthRatio(1.42));
    apply_layout(
        &mut harness,
        vec![LayoutOp::Place {
            window: 4,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: None,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));
    let entity = crate::tests::harness::find_window_entity(4, harness.world());
    let width = harness
        .world()
        .get::<crate::ecs::Bounds>(entity)
        .expect("bounds")
        .0
        .x;
    assert!(
        width <= TEST_DISPLAY_WIDTH,
        "{width} wide on a display {TEST_DISPLAY_WIDTH} wide"
    );
    assert!((width_share(&mut harness, 4) - 1.42).abs() < 1e-9);
    let _ = EXT_WORKSPACE_ID;
}

#[test]
fn test_layout_op_place_floating_onto_column_adopts_its_width_share() {
    use crate::config::{InitialWindowWidth, MainOptions, WindowParams};
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut rule = WindowParams::new(".*", None);
    rule.width = Some(InitialWindowWidth::Ratio(0.3));
    let config: Config = (MainOptions::default(), vec![rule]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.7,
            },
            LayoutOp::SetFloating {
                window: 2,
                floating: true,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(500));

    let outcomes = apply_answered(&mut harness, vec![place(2, 1, None, Some(0))]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    assert_eq!(
        workspace_columns(&mut harness, 1),
        Some(vec![vec![0, 2], vec![1]])
    );
    assert!(
        (width_share(&mut harness, 2) - 0.7).abs() < 1e-6,
        "floating window stacked onto 0.7 column must adopt 0.7 share, got {}",
        width_share(&mut harness, 2)
    );
    let expected_px = crate::util::round_px(0.7 * f64::from(TEST_DISPLAY_WIDTH));
    assert!((frame_width(&mut harness, 2) - expected_px).abs() <= 2);
}

#[test]
fn test_layout_op_place_onto_column_on_another_display_adopts_its_width_share() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 2,
                ratio: 0.65,
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.3,
            },
        ],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: Some(2),
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    harness.advance(std::time::Duration::from_secs(1));
    assert!(
        (width_share(&mut harness, 0) - 0.65).abs() < 1e-6,
        "placed window must adopt target column share 0.65, got {}",
        width_share(&mut harness, 0)
    );
    let expected_px = crate::util::round_px(0.65 * f64::from(EXT_DISPLAY_WIDTH));
    assert!(
        (frame_width(&mut harness, 0) - expected_px).abs() <= 2,
        "expected ~{expected_px} px on monitor, got {}",
        frame_width(&mut harness, 0)
    );
}

#[test]
fn test_layout_op_place_floating_onto_fullscreen_strip_is_refused() {
    use crate::ecs::NativeFullscreenMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 1,
            floating: true,
        }],
    );
    let fs_space = TEST_WORKSPACE_ID + 50;
    let world = harness.world();
    let display = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let strip = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, s)| s.id() == TEST_WORKSPACE_ID)
        .map(|(e, _)| e)
        .expect("strip");
    let w0 = find_window_entity(0, world);
    world.spawn((
        LayoutStrip::fullscreen(fs_space, w0),
        crate::ecs::Position(crate::manager::Origin::default()),
        ChildOf(display),
    ));
    world.entity_mut(w0).insert(NativeFullscreenMarker {
        layout_strip: strip,
        workspace_id: TEST_WORKSPACE_ID,
        index: 0,
    });

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: fs_space,
            workspace: 1,
            index: None,
            onto: None,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("fullscreen")),
        "expected fullscreen refusal, got {outcomes:?}"
    );
}

#[test]
fn test_layout_op_place_onto_same_active_workspace_keeps_focus() {
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(200));
    {
        let world = harness.world();
        let w1 = find_window_entity(1, world);
        assert!(
            world.get::<crate::ecs::FocusedMarker>(w1).is_some(),
            "window 1 should be focused before Place"
        );
    }

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: Some(0),
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let world = harness.world();
    let w1 = find_window_entity(1, world);
    assert!(
        world.get::<crate::ecs::FocusedMarker>(w1).is_some(),
        "stacking the focused window on the same active workspace must keep focus on it"
    );
}

#[test]
fn test_layout_op_place_onto_rejects_same_display_other_space() {
    use crate::ecs::Position;
    use crate::ecs::layout::LayoutStrip;
    use crate::manager::Origin;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    let other_space = TEST_WORKSPACE_ID + 51;
    {
        let world = harness.world();
        let display = world
            .query_filtered::<Entity, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display");
        let w1 = find_window_entity(1, world);
        if let Some(mut strip) = world
            .query::<&mut LayoutStrip>()
            .iter_mut(world)
            .find(|s| s.id() == TEST_WORKSPACE_ID)
        {
            strip.remove(w1);
        }
        let mut other = LayoutStrip::new(other_space, 0);
        other.append(w1);
        world.spawn((other, Position(Origin::default()), ChildOf(display)));
    }
    let before = boards(&mut harness);

    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 0,
            space: other_space,
            workspace: 1,
            index: None,
            onto: Some(1),
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("same display")),
        "expected same-display Space refusal, got {outcomes:?}"
    );
    assert_eq!(boards(&mut harness), before);
}

/// Unplugs the other display as macOS does: it destroys its space, and puts
/// its windows on the space the test display shows. `space_first` says the
/// space's end is heard before the display's.
fn unplug(harness: &mut crate::tests::harness::TestHarness, space_first: bool) {
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    for window in [2, 3, 4] {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = TEST_WORKSPACE_ID);
    }
    let destroyed = Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    };
    let removed = Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    };
    let (first, then) = if space_first {
        (destroyed, removed)
    } else {
        (removed, destroyed)
    };
    harness.world().write_message(first);
    harness.advance(std::time::Duration::from_millis(600));
    harness.world().write_message(then);
}

/// Each window's width, as a share of its display's viewport.
fn width_shares(
    harness: &mut crate::tests::harness::TestHarness,
    windows: &[WinID],
    viewport: i32,
) -> Vec<f64> {
    windows
        .iter()
        .map(|&id| {
            let world = harness.world();
            let entity = crate::tests::harness::find_window_entity(id, world);
            let width = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0.x;
            f64::from(width) / f64::from(viewport)
        })
        .collect()
}

fn assert_unmanaged_none(harness: &mut crate::tests::harness::TestHarness, windows: &[WinID]) {
    for &id in windows {
        let world = harness.world();
        let entity = crate::tests::harness::find_window_entity(id, world);
        assert!(
            world.get::<crate::ecs::Unmanaged>(entity).is_none(),
            "window {id} floats"
        );
    }
}

fn test_unplug_moves_workspaces_whole(space_first: bool) {
    use crate::tests::{EXT_DISPLAY_WIDTH, TEST_DISPLAY_WIDTH};

    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);

    unplug(&mut harness, space_first);
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
    assert_columns_fill(&mut harness, TEST_DISPLAY_ID, &[&[2, 3], &[4]]);
    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], TEST_DISPLAY_WIDTH))
    {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }
}

#[test]
fn test_unplug_moves_a_displays_workspaces_whole() {
    test_unplug_moves_workspaces_whole(false);
}

#[test]
fn test_unplug_moves_workspaces_whole_when_their_space_ends_first() {
    test_unplug_moves_workspaces_whole(true);
}

#[test]
fn test_unplug_shows_the_workspace_worked_in() {
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_active_display(EXT_DISPLAY_ID);
    harness.mock_state.focus_window(4);
    harness.advance(std::time::Duration::from_secs(1));
    let mut before = boards(&mut harness);
    before.sort_by_key(|board| board.0);
    assert_eq!(
        before[1].1[2],
        (3, true, vec![vec![4]]),
        "the focused window's workspace is shown"
    );

    unplug(&mut harness, false);
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, false, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, true, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

#[test]
fn test_unplug_with_windows_on_no_space_moves_workspaces_after_a_wait() {
    use crate::tests::EXT_DISPLAY_ID;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])])],
        "they wait for their windows to land"
    );

    harness.advance(std::time::Duration::from_secs(30));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )],
        "then go to the active display"
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

fn test_unplug_asleep(wait: std::time::Duration) {
    use crate::tests::{EXT_DISPLAY_ID, TEST_DISPLAY_HEIGHT, TEST_DISPLAY_WIDTH};

    let mut harness = monitor_with_workspaces();
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(wait);
    let mut asleep = boards(&mut harness);
    asleep.sort_by_key(|board| board.0);
    assert_eq!(
        asleep,
        vec![
            (TEST_DISPLAY_ID, vec![(1, true, vec![vec![0], vec![1]])]),
            (
                EXT_DISPLAY_ID,
                vec![
                    (1, true, vec![]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
        ],
        "no display listed is not applied"
    );

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    unplug(&mut harness, false);
    harness
        .world()
        .write_message(Event::SystemWoke { msg: String::new() });
    harness.world().write_message(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![vec![0], vec![1]]),
                (2, false, vec![vec![2, 3]]),
                (3, false, vec![vec![4]]),
            ]
        )]
    );
    assert_unmanaged_none(&mut harness, &[2, 3, 4]);
}

#[test]
fn test_a_display_returning_to_its_space_rescales_its_windows() {
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let narrower = EXT_DISPLAY_WIDTH * 2 / 3;
    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(1));
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, narrower, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));

    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], narrower))
    {
        assert!(
            (old - new).abs() < 0.02,
            "a share of {old} became {new} on the display that returned"
        );
    }
}

#[test]
fn test_unplug_asleep_moves_workspaces_whole() {
    test_unplug_asleep(std::time::Duration::from_secs(2));
}

#[test]
fn test_unplug_asleep_for_long_moves_workspaces_whole() {
    test_unplug_asleep(std::time::Duration::from_secs(60));
}

fn test_unplug_with_the_lid_shut(lid_moves_windows: bool) {
    use crate::tests::{
        EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH,
    };

    let mut harness = monitor_with_workspaces();
    let before = width_shares(&mut harness, &[2, 3, 4], EXT_DISPLAY_WIDTH);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    if lid_moves_windows {
        for window in [0, 1] {
            harness
                .mock_state
                .update_window(window, |window| window.workspace_id = EXT_WORKSPACE_ID);
        }
    }
    harness.world().write_message(Event::DisplayRemoved {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.set_ax_asleep(true);
    for window in 0..5 {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = 0);
        harness.mock_state.set_window_unordered(window, true);
    }
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(2));

    harness.mock_state.set_ax_asleep(false);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    for window in 0..5 {
        harness
            .mock_state
            .update_window(window, |window| window.workspace_id = TEST_WORKSPACE_ID);
        harness.mock_state.set_window_unordered(window, false);
    }
    harness
        .world()
        .write_message(Event::SystemWoke { msg: String::new() });
    harness.world().write_message(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    let after = boards(&mut harness);
    assert_eq!(after.len(), 1, "one display: {after:?}");
    let rows = &after[0].1;
    let windows = |rows: &[(u32, bool, Vec<Vec<WinID>>)]| {
        rows.iter()
            .flat_map(|(_, _, columns)| columns.iter().flatten().copied())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        windows(rows),
        (0..5).collect(),
        "every window is in a row: {after:?}"
    );
    assert!(
        rows.iter()
            .any(|(_, _, columns)| columns == &vec![vec![2, 3]])
            && rows.iter().any(|(_, _, columns)| columns == &vec![vec![4]]),
        "the monitor's workspaces are whole: {after:?}"
    );
    assert_unmanaged_none(&mut harness, &[0, 1, 2, 3, 4]);
    for (old, new) in before
        .iter()
        .zip(width_shares(&mut harness, &[2, 3, 4], TEST_DISPLAY_WIDTH))
    {
        assert!((old - new).abs() < 0.01, "width {old} became {new}");
    }
}

#[test]
fn test_unplug_with_the_lid_shut_keeps_workspaces_whole() {
    test_unplug_with_the_lid_shut(false);
}

#[test]
fn test_unplug_with_the_lid_shut_after_its_windows_came_keeps_workspaces_whole() {
    test_unplug_with_the_lid_shut(true);
}

#[test]
fn test_unplug_while_locked_keeps_workspaces_whole() {
    use crate::events::DestroySource;

    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_screen_locked(true);
    for window_id in [2, 3, 4] {
        for source in [
            DestroySource::SpaceNotification,
            DestroySource::Accessibility,
        ] {
            harness
                .world()
                .write_message(Event::WindowDestroyed { window_id, source });
        }
    }
    harness.advance(std::time::Duration::from_millis(200));
    unplug(&mut harness, true);
    harness.advance(std::time::Duration::from_secs(3));
    harness.mock_state.set_screen_locked(false);
    harness.advance(std::time::Duration::from_secs(3));

    let after = boards(&mut harness);
    assert_eq!(after.len(), 1, "one display: {after:?}");
    let rows = &after[0].1;
    assert!(
        rows.iter()
            .any(|(_, _, columns)| columns == &vec![vec![2, 3]])
            && rows.iter().any(|(_, _, columns)| columns == &vec![vec![4]]),
        "the monitor's workspaces are whole: {after:?}"
    );
    assert_unmanaged_none(&mut harness, &[0, 1, 2, 3, 4]);
}

#[test]
fn test_a_window_closed_while_locked_is_swept_after_unlock() {
    let mut harness = monitor_with_workspaces();
    harness.mock_state.set_screen_locked(true);
    harness.mock_state.os_close_window(3);
    harness.advance(std::time::Duration::from_secs(2));
    harness.mock_state.os_settle_window_list();
    harness.mock_state.set_screen_locked(false);
    harness.advance(std::time::Duration::from_secs(3));

    let after = boards(&mut harness);
    let windows = after
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .flat_map(|(_, _, columns)| columns.iter().flatten().copied())
        .collect::<Vec<WinID>>();
    assert!(!windows.contains(&3), "window 3 is gone: {after:?}");
    assert!(windows.contains(&2), "its neighbour stays: {after:?}");
}

#[test]
fn test_replug_leaves_the_moved_workspaces_where_they_are() {
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    unplug(&mut harness, false);
    harness.advance(std::time::Duration::from_secs(3));

    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID + 1],
    );
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(3));
    let mut after = boards(&mut harness);
    after.sort_by_key(|board| board.0);
    assert_eq!(
        after,
        vec![
            (
                TEST_DISPLAY_ID,
                vec![
                    (1, true, vec![vec![0], vec![1]]),
                    (2, false, vec![vec![2, 3]]),
                    (3, false, vec![vec![4]]),
                ]
            ),
            (EXT_DISPLAY_ID, vec![(1, true, vec![])]),
        ]
    );
}

#[test]
fn test_layout_op_view_refuses_hidden_space_and_flashes_once_on_target_display() {
    use crate::ecs::{FlashMessage, Position};
    use crate::manager::Origin;
    use crate::tests::EXT_DISPLAY_ID;
    use crate::types::wire::OpOutcome;

    let mut harness = focus_on_the_monitor();

    // Add a hidden native Space on the test display: viewing it must be refused.
    let hidden_space = TEST_WORKSPACE_ID + 77;
    {
        let world = harness.world();
        let test_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == TEST_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(hidden_space, 0),
            Position(Origin::default()),
            ChildOf(test_display),
        ));
    }
    let outcomes = apply_answered(&mut harness, vec![view(Some(hidden_space), 1)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("not shown")),
        "expected hidden native Space refusal, got {outcomes:?}"
    );

    // Clear any leftover FlashMessages before switching to TEST_DISPLAY row 2.
    {
        let world = harness.world();
        let existing: Vec<Entity> = world
            .query_filtered::<Entity, With<FlashMessage>>()
            .iter(world)
            .collect();
        for entity in existing {
            world.despawn(entity);
        }
    }

    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![view(Some(TEST_WORKSPACE_ID), 2)],
        respond_to: tx,
    });
    harness.app.update();
    harness.app.update();
    assert_eq!(
        rx.try_recv().ok(),
        Some(crate::types::wire::Response::Applied(vec![
            OpOutcome::Applied
        ]))
    );

    let world = harness.world();
    let active_display_id = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .map(Display::id)
        .expect("one active display");
    assert_eq!(
        active_display_id, TEST_DISPLAY_ID,
        "viewing another display's workspace moves ActiveDisplayMarker there"
    );
    let flashes: Vec<String> = world
        .query::<&FlashMessage>()
        .iter(world)
        .map(|f| f.0.clone())
        .collect();
    assert_eq!(
        flashes.len(),
        1,
        "expected exactly one flash popup (not duplicate), got {flashes:?}"
    );
    let _ = EXT_DISPLAY_ID;
}

#[test]
fn test_layout_op_view_refuses_past_next_when_renumbered() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));

    let outcomes = apply_answered(&mut harness, vec![view(Some(TEST_WORKSPACE_ID), 5)]);
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]),
        "expected refusal past next workspace with renumber_workspaces, got {outcomes:?}"
    );
}

#[test]
fn test_layout_op_move_workspace_refuses_invalid_clears_focus_and_batches_with_view() {
    use crate::config::MainOptions;
    use crate::ecs::{FocusedMarker, Position};
    use crate::tests::harness::TestHarness;
    use crate::tests::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let config: Config = (
        MainOptions {
            padding_top: Some(12),
            padding_left: Some(8),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));

    // Missing source workspace reports Refused (not silent Applied).
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::MoveWorkspace {
            space: TEST_WORKSPACE_ID,
            workspace: 9,
            to_space: EXT_WORKSPACE_ID,
            to_workspace: 1,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(_)]),
        "expected Refused for missing source workspace, got {outcomes:?}"
    );

    // Moving the sole active workspace away refills workspace 1 at the padded
    // viewport origin and clears stale FocusedMarker from the parked windows.
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::MoveWorkspace {
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            to_space: EXT_WORKSPACE_ID,
            to_workspace: 2,
        }],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    {
        let world = harness.world();
        let focused_count = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .count();
        assert_eq!(
            focused_count, 0,
            "moving the sole active workspace away must not leave FocusedMarker on parked windows"
        );
        let refilled_pos = world
            .query_filtered::<(&LayoutStrip, &Position), With<ActiveWorkspaceMarker>>()
            .single(world)
            .map(|(strip, pos)| (strip.id(), pos.0))
            .expect("active refilled strip");
        assert_eq!(refilled_pos.0, TEST_WORKSPACE_ID);
        assert!(
            refilled_pos.1.x >= 8 && refilled_pos.1.y >= 12,
            "refilled workspace should respect display padding, got {:?}",
            refilled_pos.1
        );
    }

    // Same-batch [MoveWorkspace, View] executes in order: moves workspace 2 back
    // from EXT to TEST workspace 2 and activates it there.
    let outcomes = apply_answered(
        &mut harness,
        vec![
            LayoutOp::MoveWorkspace {
                space: EXT_WORKSPACE_ID,
                workspace: 2,
                to_space: TEST_WORKSPACE_ID,
                to_workspace: 2,
            },
            LayoutOp::View {
                workspace: 2,
                snap: true,
                space: Some(TEST_WORKSPACE_ID),
            },
        ],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied, OpOutcome::Applied]);
    assert_eq!(active_row(&mut harness), Some((TEST_WORKSPACE_ID, 2)));
}

#[test]
fn test_layout_op_place_refuses_new_workspace_on_fullscreen_space() {
    use crate::ecs::NativeFullscreenMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_secs(1));
    let fs_space = TEST_WORKSPACE_ID + 60;
    {
        let world = harness.world();
        let display = world
            .query_filtered::<Entity, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display");
        let strip = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, s)| s.id() == TEST_WORKSPACE_ID)
            .map(|(e, _)| e)
            .expect("strip");
        let w0 = find_window_entity(0, world);
        world.spawn((
            LayoutStrip::fullscreen(fs_space, w0),
            crate::ecs::Position(crate::manager::Origin::default()),
            ChildOf(display),
        ));
        world.entity_mut(w0).insert(NativeFullscreenMarker {
            layout_strip: strip,
            workspace_id: TEST_WORKSPACE_ID,
            index: 0,
        });
    }

    // Targeting workspace 2 on a native fullscreen Space must still be refused.
    let outcomes = apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 1,
            space: fs_space,
            workspace: 2,
            index: None,
            onto: None,
        }],
    );
    assert!(
        matches!(outcomes.as_slice(), [OpOutcome::Refused(why)] if why.contains("fullscreen")),
        "expected fullscreen refusal for workspace 2 on fullscreen Space, got {outcomes:?}"
    );
    let fs_strips = harness
        .world()
        .query::<&LayoutStrip>()
        .iter(harness.world())
        .filter(|s| s.id() == fs_space)
        .count();
    assert_eq!(fs_strips, 1, "no second strip spawned on fullscreen Space");
}

#[test]
fn test_layout_op_place_merges_multiple_columns_into_one_new_workspace_in_batch() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new()
        .with_config(renumbering())
        .with_windows(4);
    three_workspaces(&mut harness);

    // Three placements targeting the same newly created workspace 4 in one batch
    // must populate a single strip (not spawn duplicate strips at virtual_index 3).
    let outcomes = apply_answered(
        &mut harness,
        vec![
            place(0, 4, None, None),
            place(1, 4, None, None),
            place(2, 4, None, Some(0)),
        ],
    );
    assert_eq!(
        outcomes,
        vec![OpOutcome::Applied, OpOutcome::Applied, OpOutcome::Applied]
    );
    // Workspace 2 was emptied (window 2 moved into workspace 4) and reaped,
    // so workspace 3 closes up to 2 and the single merged workspace 4 closes
    // up to 3 — rather than spawning duplicate strips.
    assert_eq!(
        boards(&mut harness),
        vec![(
            TEST_DISPLAY_ID,
            vec![
                (1, true, vec![]),
                (2, false, vec![vec![3]]),
                (3, false, vec![vec![0, 2], vec![1]]),
            ]
        )]
    );
}

#[test]
fn test_layout_op_place_sole_focused_window_to_new_workspace_clears_focus() {
    use crate::ecs::FocusedMarker;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::OpOutcome;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(std::time::Duration::from_millis(200));

    let outcomes = apply_answered(&mut harness, vec![place(0, 2, None, None)]);
    assert_eq!(outcomes, vec![OpOutcome::Applied]);
    let focused_count = harness
        .world()
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(harness.world())
        .count();
    assert_eq!(
        focused_count, 0,
        "moving the sole focused window to a new parked workspace must clear FocusedMarker"
    );
}

#[test]
fn test_layout_op_place_floating_across_displays_spawns_column_in_transit() {
    use crate::ecs::drag::ColumnInTransit;
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 0,
            floating: true,
        }],
    );

    let (tx, rx) = async_channel::bounded(1);
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: None,
            onto: None,
        }],
        respond_to: tx,
    });
    harness.app.update();
    assert_eq!(
        rx.try_recv().ok(),
        Some(crate::types::wire::Response::Applied(vec![
            OpOutcome::Applied
        ]))
    );
    let in_transit = harness
        .world()
        .query::<&ColumnInTransit>()
        .iter(harness.world())
        .count();
    assert!(
        in_transit >= 1,
        "placing a floating window onto another display must spawn ColumnInTransit"
    );
}

#[test]
fn test_layout_op_place_onto_cross_display_honors_following_set_width_in_batch() {
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::OpOutcome;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_answered(
        &mut harness,
        vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: Some(0),
            onto: None,
        }],
    );
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetWidth {
            window: 2,
            ratio: 0.65,
        }],
    );
    harness.advance(std::time::Duration::from_secs(1));

    let outcomes = apply_answered(
        &mut harness,
        vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: None,
                onto: Some(2),
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.8,
            },
        ],
    );
    assert_eq!(outcomes, vec![OpOutcome::Applied, OpOutcome::Applied]);
    harness.advance(std::time::Duration::from_secs(1));
    assert!(
        (width_share(&mut harness, 0) - 0.8).abs() < 1e-6,
        "following SetWidth in the same batch must win over onto share, got {}",
        width_share(&mut harness, 0)
    );
}

#[test]
fn test_orphaned_fullscreen_strip_despawns_on_timeout_without_leaking() {
    use crate::ecs::{NativeFullscreenMarker, Position, Timeout};
    use crate::manager::Origin;
    use crate::tests::harness::find_window_entity;
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    let fs_space = EXT_WORKSPACE_ID + 99;
    {
        let world = harness.world();
        let ext_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == EXT_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("ext display");
        let ext_strip = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find(|(_, s)| s.id() == EXT_WORKSPACE_ID)
            .map(|(e, _)| e)
            .expect("ext strip");
        let w4 = find_window_entity(4, world);
        world.spawn((
            LayoutStrip::fullscreen(fs_space, w4),
            Position(Origin::default()),
            ChildOf(ext_display),
            NativeFullscreenMarker {
                layout_strip: ext_strip,
                workspace_id: EXT_WORKSPACE_ID,
                index: 0,
            },
        ));
    }

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(32));

    let world = harness.world();
    let leftover_fs = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == fs_space)
        .count();
    assert_eq!(
        leftover_fs, 0,
        "expired orphaned fullscreen strip must be despawned"
    );
    let leftover_timeouts = world
        .query_filtered::<&LayoutStrip, With<Timeout>>()
        .iter(world)
        .count();
    assert_eq!(
        leftover_timeouts, 0,
        "no orphaned strip may retain an expired Timeout indefinitely"
    );
}

#[test]
fn test_timeout_fallback_orphan_adoption_prefers_shown_space_and_clears_timeout() {
    use crate::ecs::display::OrphanTimeoutExpired;
    use crate::ecs::{Position, Timeout};
    use crate::manager::Origin;
    use crate::tests::{EXT_DISPLAY_ID, EXT_WORKSPACE_ID};

    let mut harness = monitor_with_workspaces();
    let second_space = TEST_WORKSPACE_ID + 88;
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, second_space, false);
    {
        let world = harness.world();
        let test_display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == TEST_DISPLAY_ID)
            .map(|(e, _)| e)
            .expect("test display");
        world.spawn((
            LayoutStrip::new(second_space, 0),
            Position(Origin::default()),
            ChildOf(test_display),
        ));
    }
    harness.mock_state.set_active_display(TEST_DISPLAY_ID);

    // Unplug EXT_DISPLAY without moving its windows onto any surviving Space so
    // fallback adoption triggers once the orphan wait expires.
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(std::time::Duration::from_secs(32));

    let world = harness.world();
    let adopted_to_second = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == second_space && s.len() > 0)
        .count();
    assert_eq!(
        adopted_to_second, 2,
        "fallback adoption should land on the active display's currently shown Space ({second_space})"
    );
    let leftover_timeouts = world
        .query_filtered::<&LayoutStrip, With<Timeout>>()
        .iter(world)
        .count();
    let leftover_expired = world
        .query_filtered::<&LayoutStrip, With<OrphanTimeoutExpired>>()
        .iter(world)
        .count();
    assert_eq!(
        (leftover_timeouts, leftover_expired),
        (0, 0),
        "adopted orphans must clear Timeout and OrphanTimeoutExpired"
    );
}

#[test]
fn test_reap_emptied_reaps_strip_populated_before_reaping_enabled() {
    use crate::tests::harness::TestHarness;

    // Populate two workspaces while reap_empty_workspaces is off, then switch
    // to workspace 2, enable reaping via config update, and empty workspace 1.
    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(&mut harness, vec![place(1, 2, None, None), view(None, 2)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);

    *harness.world().resource_mut::<Config>() = reaping(true);
    harness.app.update();

    // Closing window 0 on parked workspace 1 (populated before reaping was on)
    // must reap workspace 1 immediately via HadWindows.
    harness.mock_state.os_close_window(0);
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![2]);
}

#[test]
fn test_virtual_move_south_crosses_gap_without_auto_create() {
    use crate::commands::{Command, Direction, MoveFocus, Operation};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_config(reaping(false))
        .with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    // Create workspace 4 with a gap at 2..=3, staying on workspace 1.
    apply_layout(&mut harness, vec![place(1, 4, None, None)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 4]);

    // Moving sole remaining window on workspace 1 South crosses the gap to 4
    // rather than creating workspace 2 in the gap.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::South, MoveFocus::Follow)),
    });
    harness.advance(std::time::Duration::from_millis(300));
    assert_eq!(workspace_numbers(harness.world()), vec![1, 4]);
    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.virtual_workspace_number, Some(4));
}

#[test]
fn test_layout_batch_focused_set_width_followed_by_focus_resizes_named_window() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    let before_1 = width_share(&mut harness, 1);

    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::Focus(1),
        ],
    );
    harness.advance(std::time::Duration::from_millis(500));

    assert!(
        (width_share(&mut harness, 0) - 0.75).abs() < 0.02,
        "window 0 must keep its requested 0.75 width share"
    );
    assert!(
        (width_share(&mut harness, 1) - before_1).abs() < 0.02,
        "window 1 must not be resized by window 0's SetWidth"
    );
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.focused_window_id, Some(1));
}

#[test]
fn test_layout_batch_place_float_then_set_floating_stays_floating_and_unstripped() {
    use crate::ecs::Unmanaged;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(
        &mut harness,
        vec![LayoutOp::SetFloating {
            window: 1,
            floating: true,
        }],
    );

    apply_layout(
        &mut harness,
        vec![
            place(1, 1, Some(0), None),
            LayoutOp::SetFloating {
                window: 1,
                floating: true,
            },
        ],
    );
    let world = harness.world();
    let e1 = find_window_entity(1, world);
    assert!(
        matches!(world.get::<Unmanaged>(e1), Some(Unmanaged::Floating)),
        "window floated after Place in the same batch must remain floating"
    );
    assert!(
        !world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.contains(e1)),
        "window floated after Place in the same batch must not linger in any strip"
    );
}

#[test]
fn test_layout_batch_view_new_workspace_then_place_merges_into_one_strip() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));

    apply_layout(&mut harness, vec![view(None, 2), place(1, 2, None, None)]);
    assert_eq!(workspace_numbers(harness.world()), vec![1, 2]);
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.virtual_workspace_number, Some(2));
    assert_eq!(
        boards(&mut harness),
        vec![(
            crate::tests::TEST_DISPLAY_ID,
            vec![(1, false, vec![vec![0]]), (2, true, vec![vec![1]])]
        )]
    );
}

#[test]
fn test_layout_batch_view_twice_keeps_final_workspace_active() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(&mut harness, vec![place(1, 2, None, None)]);

    // Viewing workspace 2 then workspace 1 in one batch must end on workspace 1
    // without inserting two ActiveWorkspaceMarkers in the same tick.
    apply_layout(&mut harness, vec![view(None, 2), view(None, 1)]);
    let state = extract_query_state(harness.world()).expect("query state");
    assert_eq!(state.active.virtual_workspace_number, Some(1));
}

#[test]
fn test_layout_batch_set_width_then_cross_display_place_carries_new_share() {
    use crate::tests::harness::find_window_entity;
    use crate::tests::{EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};
    use crate::types::windowset::LayoutOp;

    let mut harness = two_displays(EXT_DISPLAY_WIDTH);
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: Some(0),
                onto: None,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(900));
    let e0 = find_window_entity(0, harness.world());
    let width = harness
        .world()
        .get::<crate::manager::Window>(e0)
        .expect("window 0")
        .frame()
        .width();
    assert_eq!(
        width,
        crate::util::round_px(f64::from(EXT_DISPLAY_WIDTH) * 0.75),
        "cross-display Place must carry SetWidth share from earlier in the same batch"
    );
}

#[test]
fn test_layout_batch_place_float_then_place_onto_keeps_onto_width_share() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(std::time::Duration::from_millis(200));
    apply_layout(
        &mut harness,
        vec![
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
            LayoutOp::SetFloating {
                window: 1,
                floating: true,
            },
        ],
    );
    harness.advance(std::time::Duration::from_millis(400));

    apply_layout(
        &mut harness,
        vec![place(1, 1, None, None), place(1, 1, None, Some(0))],
    );
    harness.advance(std::time::Duration::from_millis(400));
    assert!(
        (width_share(&mut harness, 1) - 0.75).abs() < 0.02,
        "re-placing a just-tiled float onto a column must preserve the target's width share"
    );
}
