//! The state documents Paneru answers queries with, and the events it pushes to
//! subscribers.
//!
//! Shared by the daemon and every client: the window manager fills these in from
//! its ECS world, the Lua module and any status bar deserialize the same types.
//!
//! They are the wire format of `paneru query …` and `paneru subscribe`, so
//! nobody has to poke at untyped JSON to read them.

use serde::{Deserialize, Serialize};

/// Which query a caller is asking for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StateQueryKind {
    /// The complete state document.
    State,
    /// Just the virtual workspace rows.
    VirtualWorkspaces,
    /// Just the native macOS Spaces / Desktops across displays.
    Desktops,
    /// Just the active display/workspace/focus state.
    Active,
    /// Just the windows currently visible on screen.
    OnScreen,
}

impl StateQueryKind {
    /// Every query kind, in the order the CLI lists them.
    pub const ALL: [StateQueryKind; 5] = [
        StateQueryKind::State,
        StateQueryKind::VirtualWorkspaces,
        StateQueryKind::Desktops,
        StateQueryKind::Active,
        StateQueryKind::OnScreen,
    ];

    /// The `paneru.query_*` shorthand each kind is exposed under in the Lua API,
    /// paired with the kind it queries. Both Lua hosts (the embedded runtime and
    /// the loadable client module) iterate this so the shorthand name and the
    /// kind it maps to are defined exactly once.
    pub const SHORTHANDS: [(&'static str, StateQueryKind); 5] = [
        ("query_state", StateQueryKind::State),
        ("query_active", StateQueryKind::Active),
        ("query_workspaces", StateQueryKind::VirtualWorkspaces),
        ("query_desktops", StateQueryKind::Desktops),
        ("query_on_screen", StateQueryKind::OnScreen),
    ];

    /// The argv token naming this query (`paneru query <token> --json`).
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            StateQueryKind::State => "state",
            StateQueryKind::VirtualWorkspaces => "virtual-workspaces",
            StateQueryKind::Desktops => "desktops",
            StateQueryKind::Active => "active",
            StateQueryKind::OnScreen => "on-screen",
        }
    }

    /// Parses the token back, so the socket and the CLI agree on the spelling.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.token() == token)
    }

    /// Every token, comma separated, for "expected one of …" errors.
    #[must_use]
    pub fn tokens() -> String {
        Self::ALL
            .iter()
            .map(|kind| kind.token())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The complete state document (`paneru query state --json`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QueryState {
    pub version: u32,
    pub timestamp: u64,
    pub active: ActiveState,
    pub virtual_workspaces: Vec<VirtualWorkspaceState>,
    #[serde(default)]
    pub desktops: Vec<DesktopState>,
}

/// Classification of a native macOS Space in [`DesktopState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopKindState {
    Desktop,
    Fullscreen,
    Other(i32),
}

/// One native macOS Space / Desktop in `SLSCopyManagedDisplaySpaces` order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopState {
    pub space_id: u64,
    pub uuid: String,
    pub display_id: u32,
    /// 1-based Desktop number on `display_id` for ordinary Desktops (`None` for Fullscreen).
    pub number: Option<u32>,
    /// 0-based Space index within `display_id` across all managed Spaces.
    pub space_index: u32,
    pub kind: DesktopKindState,
    pub active: bool,
}

/// The active display, workspace and focused window.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ActiveState {
    pub display_id: Option<u32>,
    pub native_workspace_id: Option<u64>,
    #[serde(default)]
    pub desktop_number: Option<u32>,
    pub virtual_workspace_number: Option<u32>,
    pub focused_window_id: Option<i32>,
    pub focused_bundle_id: Option<String>,
    pub focused_app_name: Option<String>,
    pub focused_window_title: Option<String>,
}

/// One virtual workspace row and the windows on it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct VirtualWorkspaceState {
    pub number: u32,
    pub native_workspace_id: u64,
    pub active: bool,
    /// Whether this is the row its space shows: the active workspace, or on
    /// a space without OS focus, the one selected there. At most one row per
    /// `native_workspace_id` is shown.
    #[serde(default)]
    pub shown: bool,
    pub windows: Vec<WindowState>,
}

/// A window frame in global display coordinates.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Frame {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// A window, as reported by queries and subscription events.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WindowState {
    pub window_id: i32,
    pub bundle_id: String,
    pub app_name: String,
    pub title: String,
    /// Accessibility role (e.g. `AXWindow`), when the window reports one.
    pub role: Option<String>,
    /// Accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`), when the
    /// window reports one.
    pub subrole: Option<String>,
    pub focused: bool,
    pub floating: bool,
    /// Display the window is (mostly) on, when it overlaps one at all.
    pub display_id: Option<u32>,
    /// Frame in global display coordinates, when known.
    pub frame: Option<Frame>,
    /// Whether the window is meaningfully on screen right now: not minimized or
    /// hidden, and showing more than the sliver Paneru leaves poking out for
    /// off-screen windows.
    pub visible: bool,
    /// Zero-based column of a tiled window in its strip, left to right; `None`
    /// for floating windows.
    pub column: Option<u32>,
    /// Zero-based row of a tiled window within its column, top to bottom.
    /// Windows tabbed together share a row.
    pub row: Option<u32>,
    /// Whether the window's stack is shown as tabs (`window tabbeddisplay`):
    /// its windows share one frame, though each keeps its own row. Missing
    /// from a daemon that predates it.
    #[serde(default)]
    pub tabbed: bool,
    /// The width a tiled window was given, as a share of its display's padded
    /// viewport. The app may show it wider, and it can exceed 1. `None` for
    /// floating windows, and from a daemon that predates it.
    #[serde(default)]
    pub width_share: Option<f64>,
}

impl QueryState {
    /// The windows currently on screen, left to right per display. Drawn from
    /// the same rows as the rest of the document — there is no separate
    /// on-screen state, only the visible subset of it.
    #[must_use]
    pub fn on_screen(&self) -> Vec<&WindowState> {
        let mut on_screen = self
            .virtual_workspaces
            .iter()
            .flat_map(|workspace| workspace.windows.iter())
            .filter(|window| window.visible)
            .collect::<Vec<_>>();
        on_screen.sort_by_key(|window| {
            (
                window.display_id,
                window.frame.map(|frame| frame.x),
                window.window_id,
            )
        });
        on_screen
    }

    /// Serializes the slice of this document a query asked for.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails (it should not, barring a bug in
    /// this type's `Serialize` implementation).
    pub fn to_query_json(&self, kind: StateQueryKind) -> serde_json::Result<String> {
        match kind {
            StateQueryKind::State => serde_json::to_string(self),
            StateQueryKind::VirtualWorkspaces => serde_json::to_string(&self.virtual_workspaces),
            StateQueryKind::Desktops => serde_json::to_string(&self.desktops),
            StateQueryKind::Active => serde_json::to_string(&self.active),
            StateQueryKind::OnScreen => serde_json::to_string(&self.on_screen()),
        }
    }

    /// The same slice as [`Self::to_query_json`], typed for the wire.
    ///
    /// This is what actually crosses between processes; the two JSON spellings
    /// above are for a terminal and for the embedded Lua runtime. Takes `self`
    /// by value so wire replies move fields out without cloning.
    #[must_use]
    pub fn into_query_payload(self, kind: StateQueryKind) -> crate::types::wire::QueryPayload {
        use crate::types::wire::QueryPayload;
        match kind {
            StateQueryKind::State => QueryPayload::State(Box::new(self)),
            StateQueryKind::VirtualWorkspaces => {
                QueryPayload::VirtualWorkspaces(self.virtual_workspaces)
            }
            StateQueryKind::Desktops => QueryPayload::Desktops(self.desktops),
            StateQueryKind::Active => QueryPayload::Active(Box::new(self.active)),
            StateQueryKind::OnScreen => {
                let mut on_screen: Vec<WindowState> = self
                    .virtual_workspaces
                    .into_iter()
                    .flat_map(|workspace| workspace.windows)
                    .filter(|window| window.visible)
                    .collect();
                on_screen.sort_by_key(|window| {
                    (
                        window.display_id,
                        window.frame.map(|frame| frame.x),
                        window.window_id,
                    )
                });
                QueryPayload::OnScreen(on_screen)
            }
        }
    }

    /// The same slice as [`Self::to_query_json`], left as a JSON value.
    ///
    /// In-process callers (the embedded Lua runtime) convert straight from this
    /// instead of serializing and parsing a string back.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails (it should not, barring a bug in
    /// this type's `Serialize` implementation).
    pub fn to_query_value(&self, kind: StateQueryKind) -> serde_json::Result<serde_json::Value> {
        match kind {
            StateQueryKind::State => serde_json::to_value(self),
            StateQueryKind::VirtualWorkspaces => serde_json::to_value(&self.virtual_workspaces),
            StateQueryKind::Desktops => serde_json::to_value(&self.desktops),
            StateQueryKind::Active => serde_json::to_value(&self.active),
            StateQueryKind::OnScreen => serde_json::to_value(self.on_screen()),
        }
    }
}

/// An event pushed to `paneru subscribe` clients, one JSON object per line.
///
/// The serde tag is the `event` field consumers switch on, so the name and the
/// payload have a single definition shared by the daemon that emits them and
/// the clients that read them.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum StateEvent {
    /// The visible workspace changed (native Space or Paneru virtual row).
    VirtualWorkspaceChanged { active: ActiveState },
    /// The managed window list of the current workspace changed.
    WindowsChanged {
        virtual_workspace_number: Option<u32>,
        active: ActiveState,
    },
    /// Focus moved to another window.
    WindowFocused {
        window_id: Option<i32>,
        bundle_id: Option<String>,
        title: Option<String>,
        virtual_workspace_number: Option<u32>,
    },
    /// The set of windows actually visible on screen changed — including plain
    /// moves and resizes, which no other event covers.
    OnScreenChanged {
        windows: Vec<WindowState>,
        active: ActiveState,
    },
    /// A window's title changed.
    WindowTitleChanged { window_id: i32, title: String },
    /// Display configuration changed. `display_id` is `null` for a global
    /// change Paneru cannot pin to one display.
    DisplayChanged { display_id: Option<u32> },
    /// A tiled window is being dragged by its title bar, and `landing` is the
    /// slot it takes if let go now; sent as that changes, and with `landing`
    /// `null` once the drag ends.
    WindowDragged {
        window_id: i32,
        landing: Option<Frame>,
    },
    /// Native macOS Desktops changed (active Space switch, create, destroy, or reorder).
    DesktopsChanged {
        desktops: Vec<DesktopState>,
        active: ActiveState,
    },
}

impl StateEvent {
    /// The `event` tag name of this variant, matching its serde `snake_case` name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::VirtualWorkspaceChanged { .. } => "virtual_workspace_changed",
            Self::WindowsChanged { .. } => "windows_changed",
            Self::WindowFocused { .. } => "window_focused",
            Self::OnScreenChanged { .. } => "on_screen_changed",
            Self::WindowTitleChanged { .. } => "window_title_changed",
            Self::DisplayChanged { .. } => "display_changed",
            Self::WindowDragged { .. } => "window_dragged",
            Self::DesktopsChanged { .. } => "desktops_changed",
        }
    }

    /// The documented `{"event": …}` JSON that `paneru subscribe --json` prints.
    ///
    /// # Errors
    ///
    /// If serialization fails, which should not happen barring a bug in this
    /// type's `Serialize` impl.
    pub fn to_json(&self) -> serde_json::Result<serde_json::Value> {
        Ok(crate::types::json::flatten_tag(
            serde_json::to_value(self)?,
            "event",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::wire::{Codec, MessagePack};

    #[test]
    fn query_kinds_round_trip_through_their_tokens() {
        for kind in StateQueryKind::ALL {
            assert_eq!(StateQueryKind::parse(kind.token()), Some(kind));
        }
        assert_eq!(StateQueryKind::parse("nonsense"), None);
    }

    #[test]
    fn events_round_trip_through_json() {
        let event = StateEvent::OnScreenChanged {
            windows: vec![WindowState {
                window_id: 1,
                bundle_id: "com.example.app".into(),
                app_name: "Example".into(),
                title: "window".into(),
                role: Some("AXWindow".into()),
                subrole: Some("AXStandardWindow".into()),
                focused: true,
                floating: false,
                display_id: Some(1),
                frame: Some(Frame {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                }),
                visible: true,
                column: Some(0),
                row: Some(0),
                tabbed: false,
                width_share: None,
            }],
            active: ActiveState::default(),
        };

        let line = serde_json::to_string(&event.to_json().unwrap()).unwrap();
        assert!(line.contains(r#""event":"on_screen_changed""#));
        assert!(line.contains(r#""windows":"#));

        let bytes = MessagePack.encode(&event).unwrap();
        assert_eq!(
            MessagePack.decode::<StateEvent>(&bytes).unwrap(),
            event,
            "clients must decode exactly what the daemon emits"
        );
    }

    #[test]
    fn a_drag_says_where_the_window_lands_and_when_it_ends() {
        let landing = StateEvent::WindowDragged {
            window_id: 7,
            landing: Some(Frame {
                x: 400,
                y: 20,
                width: 400,
                height: 748,
            }),
        };
        let json = landing.to_json().unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "event": "window_dragged",
                "window_id": 7,
                "landing": {"x": 400, "y": 20, "width": 400, "height": 748},
            })
        );
        let ended = StateEvent::WindowDragged {
            window_id: 7,
            landing: None,
        };
        assert_eq!(ended.to_json().unwrap()["landing"], serde_json::Value::Null);
        for event in [landing, ended] {
            let bytes = MessagePack.encode(&event).unwrap();
            assert_eq!(MessagePack.decode::<StateEvent>(&bytes).unwrap(), event);
        }
    }

    /// A daemon from before `role`/`subrole` existed omits them; a newer client
    /// must still decode its windows, over both JSON and `MessagePack`.
    #[test]
    fn window_state_without_role_fields_decodes_as_none() {
        #[derive(Serialize)]
        struct OldWindowState {
            window_id: i32,
            bundle_id: String,
            app_name: String,
            title: String,
            focused: bool,
            floating: bool,
            display_id: Option<u32>,
            frame: Option<Frame>,
            visible: bool,
        }
        let old = OldWindowState {
            window_id: 1,
            bundle_id: "com.example.app".into(),
            app_name: "Example".into(),
            title: "window".into(),
            focused: true,
            floating: false,
            display_id: Some(1),
            frame: None,
            visible: true,
        };

        let from_json: WindowState =
            serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
        let from_msgpack: WindowState = MessagePack
            .decode(&MessagePack.encode(&old).unwrap())
            .unwrap();

        for window in [from_json, from_msgpack] {
            assert_eq!(window.window_id, 1);
            assert_eq!(window.title, "window");
            assert_eq!(window.role, None);
            assert_eq!(window.subrole, None);
            assert!(!window.tabbed);
            assert_eq!(window.width_share, None);
        }
    }

    #[test]
    fn on_screen_is_the_visible_subset_ordered_left_to_right() {
        let window = |window_id, x, visible| WindowState {
            window_id,
            bundle_id: String::new(),
            app_name: String::new(),
            title: String::new(),
            role: None,
            subrole: None,
            focused: false,
            floating: false,
            display_id: Some(1),
            frame: Some(Frame {
                x,
                y: 0,
                width: 100,
                height: 100,
            }),
            visible,
            column: None,
            row: None,
            tabbed: false,
            width_share: None,
        };

        let state = QueryState {
            version: 1,
            timestamp: 0,
            active: ActiveState::default(),
            virtual_workspaces: vec![VirtualWorkspaceState {
                number: 1,
                native_workspace_id: 1,
                active: true,
                shown: true,
                windows: vec![
                    window(1, 500, true),
                    window(2, 0, false),
                    window(3, 100, true),
                ],
            }],
            desktops: Vec::new(),
        };

        let visible: Vec<i32> = state
            .on_screen()
            .iter()
            .map(|window| window.window_id)
            .collect();
        assert_eq!(visible, vec![3, 1], "off-screen windows are left out");
    }

    #[test]
    fn state_event_name_matches_serialized_event_tag() {
        let events = [
            StateEvent::VirtualWorkspaceChanged {
                active: ActiveState::default(),
            },
            StateEvent::WindowsChanged {
                virtual_workspace_number: Some(1),
                active: ActiveState::default(),
            },
            StateEvent::WindowFocused {
                window_id: Some(1),
                bundle_id: None,
                title: None,
                virtual_workspace_number: Some(1),
            },
            StateEvent::OnScreenChanged {
                windows: Vec::new(),
                active: ActiveState::default(),
            },
            StateEvent::WindowTitleChanged {
                window_id: 1,
                title: String::new(),
            },
            StateEvent::DisplayChanged {
                display_id: Some(1),
            },
            StateEvent::WindowDragged {
                window_id: 1,
                landing: None,
            },
            StateEvent::DesktopsChanged {
                desktops: Vec::new(),
                active: ActiveState::default(),
            },
        ];
        for event in events {
            let json = event.to_json().expect("serializes");
            assert_eq!(
                json.get("event").and_then(|v| v.as_str()),
                Some(event.name())
            );
        }
    }
}
