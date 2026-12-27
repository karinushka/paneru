use arc_swap::{ArcSwap, Guard};
use bevy::ecs::resource::Resource;
use objc2_core_foundation::{CFData, CFString};
use regex::Regex;
use serde::{Deserialize, Deserializer, de};
use std::{
    collections::HashMap,
    env,
    ffi::c_void,
    fs::{OpenOptions, create_dir_all, read_to_string},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{Arc, LazyLock},
    time::Duration,
};
use stdext::function_name;
use tracing::{error, info};

use self::decorations::{
    BorderRadiusOption, DescriptorStyle, IndicatorFormat, IndicatorStyle, MenubarOrientation,
};
use self::swipe::SwipeGestureDirection;
use crate::tab_indicator::TabIndicatorPosition;

#[cfg(test)]
use crate::commands::{MoveFocus, Operation, ResizeDirection};
use crate::{
    commands::Command,
    manager::ProcessApi,
    platform::{Modifiers, OSStatus, macos_major_version},
};
use crate::{
    errors::{Error, Result},
    util::MacResult,
};
use crate::{platform::CFStringRef, util::AXUIWrapper};

pub mod decorations;
pub mod padding;
pub mod snippet;
pub mod swipe;

/// A `LazyLock` that determines the path to the application's configuration file.
/// When `PANERU_CONFIG` is set, it uses only that path. Otherwise it checks the user home directory, then standard XDG locations.
/// If no configuration file is found, a minimal one is created at
/// `$PANERU_CONFIG`, or else in the user's XDG configuration directory, so a
/// fresh app installation can start with the built-in defaults.
/// The TOML configuration file, if there is one to use. `None` when an
/// `init.lua` exists, since a script disables the TOML entirely (see
/// [`Config::defaults`]).
pub static CONFIGURATION_FILE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    #[cfg(feature = "lua")]
    if let Some(script) = discover_lua_file() {
        info!(
            "{}: {} is in charge; the TOML configuration is ignored",
            function_name!(),
            script.display()
        );
        return None;
    }
    if let Some(path) = discover_configuration_file() {
        return Some(path);
    }
    Some(create_default_configuration_file().unwrap_or_else(|error| {
        panic!(
            "{}: Unable to create default configuration: {error}",
            function_name!()
        )
    }))
});

const DEFAULT_CONFIGURATION: &str = "# Paneru configuration\n\n[options]\n\n[bindings]\n";
// The documented 0.1–2.0 range predates normalized touch deltas; scale the
// resolved value once so every swipe consumer sees the same calibration.
pub(crate) const SWIPE_SENSITIVITY_CALIBRATION: f64 = 5.0;
// The configured 1–10 range predates the current time-based inertia. Map it
// to a stronger per-second decay rate while keeping the control linear.
const SWIPE_DECELERATION_CALIBRATION: f64 = 2.0;

fn default_configuration_file() -> std::io::Result<PathBuf> {
    if let Some(path) = explicit_configuration_file() {
        return Ok(path);
    }
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })?;

    Ok(config_home.join("paneru").join("paneru.toml"))
}

fn create_default_configuration_file() -> std::io::Result<PathBuf> {
    let path = default_configuration_file()?;
    if create_configuration_file_at(&path)? {
        info!("Created default configuration at {}", path.display());
    }
    Ok(path)
}

fn create_configuration_file_at(path: &Path) -> std::io::Result<bool> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(ErrorKind::InvalidInput, "configuration path has no parent")
    })?;
    if !parent.as_os_str().is_empty() {
        create_dir_all(parent)?;
    }

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(DEFAULT_CONFIGURATION.as_bytes())?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn explicit_configuration_file() -> Option<PathBuf> {
    env::var_os("PANERU_CONFIG")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// Finds the first existing configuration file from supported locations.
/// Unlike [`CONFIGURATION_FILE`], this does not panic when no file is found.
/// When `$PANERU_CONFIG` is set, only that path is checked.
pub fn discover_configuration_file() -> Option<PathBuf> {
    if let Some(path) = explicit_configuration_file() {
        return path.exists().then_some(path);
    }

    let standard_paths = [
        env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".paneru")),
        env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".paneru.toml")),
    ];

    let xdg_dirs = xdg::BaseDirectories::with_prefix("paneru");
    let xdg_config_paths = xdg_dirs.find_config_files("paneru.toml");

    standard_paths
        .into_iter()
        .flatten()
        .chain(xdg_config_paths)
        .find(|path| path.exists())
}

/// The default Lua init script, written on first launch when no script exists so the
/// file watcher always has a concrete path to observe for hot reloading.
#[cfg(feature = "lua")]
const DEFAULT_LUA_SCRIPT: &str = "\
-- Paneru Lua configuration (hot-reloaded on save).
--
-- Hook into window-manager events:
--   paneru.on(\"window_focused\", function(e) paneru.log(\"focused \" .. e.window_id) end)
--
-- Bind keys to commands (chord syntax matches [bindings]):
--   paneru.bind(\"alt - b\", \"window balance\")
--
-- ...or to a function. Handlers are given the whole layout as a value they can
-- transform; nothing moves until you return one, so computing a layout and
-- discarding it costs nothing. See CONFIGURATION.md.
--   paneru.bind(\"alt - j\", function(ws)
--     return ws:focus(ws:east(ws:focused()))
--   end)
";

/// Returns the default location for the Lua init script (`<config>/paneru/init.lua`).
#[cfg(feature = "lua")]
fn default_lua_file() -> std::io::Result<PathBuf> {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })?;

    Ok(config_home.join("paneru").join("init.lua"))
}

/// Finds the first existing Lua init script from supported locations.
/// Honors `$PANERU_LUA` first, falling back to `$HOME/.paneru.lua` and XDG
/// locations if it does not exist.
#[cfg(feature = "lua")]
pub fn discover_lua_file() -> Option<PathBuf> {
    if let Ok(path_str) = env::var("PANERU_LUA") {
        let path = PathBuf::from(path_str);
        if path.exists() {
            return Some(path);
        }
        tracing::warn!(
            "{}: $PANERU_LUA is set to {}, but the file does not exist. Falling back to default locations.",
            function_name!(),
            path.display()
        );
    }

    let standard_paths = [env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".paneru.lua"))];

    let xdg_dirs = xdg::BaseDirectories::with_prefix("paneru");
    let xdg_paths = xdg_dirs.find_config_files("init.lua");

    standard_paths
        .into_iter()
        .flatten()
        .chain(xdg_paths)
        .find(|path| path.exists())
}

/// Returns the path to the Lua init script, creating a default one at the XDG
/// location if none exists.
///
/// Returns `Ok(None)` instead if a `paneru.toml` already exists or
/// `$PANERU_CONFIG` names one: planting a script beside a TOML would silently
/// override it (see [`CONFIGURATION_FILE`]).
#[cfg(feature = "lua")]
pub fn ensure_lua_file() -> std::io::Result<Option<PathBuf>> {
    if let Some(path) = discover_lua_file() {
        return Ok(Some(path));
    }
    if let Some(toml) = discover_configuration_file().or_else(explicit_configuration_file) {
        info!(
            "{}: {} is the active configuration; not creating a default init.lua",
            function_name!(),
            toml.display()
        );
        return Ok(None);
    }
    let path = default_lua_file()?;
    if create_lua_file_at(&path)? {
        info!("Created default Lua script at {}", path.display());
    }
    Ok(Some(path))
}

#[cfg(feature = "lua")]
fn create_lua_file_at(path: &Path) -> std::io::Result<bool> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(ErrorKind::InvalidInput, "Lua script path has no parent")
    })?;
    if !parent.as_os_str().is_empty() {
        create_dir_all(parent)?;
    }

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(DEFAULT_LUA_SCRIPT.as_bytes())?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// Returns the list of deprecated top-level `[options]` keys present in a TOML config.
pub fn deprecated_options_in_input(input: &str) -> Result<Vec<String>> {
    const DEPRECATED_KEYS: [&str; 16] = [
        "padding_top",
        "padding_bottom",
        "padding_left",
        "padding_right",
        "dim_inactive_windows",
        "dim_inactive_color",
        "border_active_window",
        "border_color",
        "border_opacity",
        "border_width",
        "border_radius",
        "swipe_gesture_fingers",
        "swipe_gesture_direction",
        "continuous_swipe",
        "swipe_sensitivity",
        "swipe_deceleration",
    ];

    let value: toml::Value = toml::from_str(input)?;
    let Some(options) = value.get("options").and_then(toml::Value::as_table) else {
        return Ok(Vec::new());
    };

    Ok(DEPRECATED_KEYS
        .into_iter()
        .filter(|key| options.contains_key(*key))
        .map(str::to_string)
        .collect())
}

/// Returns deprecated top-level `[options]` keys present in the config file.
pub fn deprecated_options_in_file(path: &Path) -> Result<Vec<String>> {
    let input = read_to_string(path)?;
    deprecated_options_in_input(&input)
}

/// Parses a command argument vector into a [`Command`] (e.g. `["window",
/// "focus", "east"]`), mapping the shared vocabulary crate's parse error into
/// this crate's configuration error.
pub fn parse_command(argv: &[&str]) -> Result<Command> {
    crate::types::commands::parse_command(argv)
        .map_err(|err| Error::InvalidConfig(format!("{}: {err}", function_name!())))
}

/// `Config` manages the application's configuration, including options, keybindings, and window-specific parameters.
/// It provides methods for loading, reloading, and querying configuration settings.
#[derive(Clone, Debug, Resource)]
pub struct Config {
    inner: Arc<ArcSwap<InnerConfig>>,
}

impl Config {
    /// Creates a new `Config` instance by loading the configuration from the specified path.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(Self)` if the configuration is loaded successfully, otherwise `Err(Error)` with an error message.
    pub fn new(path: &Path) -> Result<Self> {
        let input = read_to_string(path)?;
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(&input)?)),
        })
    }

    /// The configuration with every option left at its default, used when
    /// there is no TOML file (e.g. a Lua-only setup; see [`CONFIGURATION_FILE`]).
    /// Parses the same text the generated stub would contain.
    pub fn defaults() -> Result<Self> {
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(
                DEFAULT_CONFIGURATION,
            )?)),
        })
    }

    /// Loads `path` if there is one, otherwise falls back to the defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(path) => Self::new(path),
            None => Self::defaults(),
        }
    }

    /// Reloads the configuration from the specified path, updating the internal options and keybindings.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the new configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the configuration is reloaded successfully, otherwise `Err(Error)` with an error message.
    pub fn reload_config(&mut self, path: &Path) -> Result<()> {
        let input = read_to_string(path)?;
        let new = InnerConfig::new(&input)?;
        self.inner.store(Arc::new(new));
        Ok(())
    }

    /// Atomically adopts another config's inner data via a lock-free
    /// `ArcSwap::store`, so every shared handle to this `Config` observes the
    /// new settings. Used by the Lua hot-reload path.
    #[cfg(feature = "lua")]
    pub(crate) fn replace_inner_from(&self, other: &Config) {
        self.inner.store(other.inner.load_full());
    }

    /// Returns a read guard to the inner `InnerConfig` for read-only access.
    ///
    /// # Returns
    ///
    /// A `Guard<Arc<InnerConfig>>` allowing read access to `InnerConfig`.
    fn inner(&self) -> Guard<Arc<InnerConfig>> {
        self.inner.load()
    }

    /// Returns a clone of the `MainOptions` from the current configuration.
    #[cfg(feature = "lua")]
    pub fn options(&self) -> MainOptions {
        self.inner().options.clone()
    }

    /// Exponential ease-out decay rate (per second) consumed by the animation
    /// systems as `t = 1 - e^(-rate*dt)`. Higher values feel snappier; unset,
    /// `<= 0.0`, or non-finite values collapse to an instant snap.
    /// Suggested range: 8..20 for a fluid feel.
    pub fn animation_speed(&self) -> f64 {
        const INSTANT_ANIMATION_SPEED: f64 = 1_000_000.0;
        self.inner()
            .options
            .animation_speed
            .filter(|speed| speed.is_finite() && *speed > 0.0)
            .unwrap_or(INSTANT_ANIMATION_SPEED)
    }

    /// Finds a keybinding matching the given `keycode` and `modifier` mask.
    ///
    /// # Arguments
    ///
    /// * `keycode` - The raw key code of the keybinding to find.
    /// * `mask` - The modifier mask (e.g., `Alt`, `Shift`, `Cmd`, `Ctrl`) of the keybinding.
    ///
    /// # Returns
    ///
    /// `Some(Command)` if a matching keybinding is found, otherwise `None`.
    pub fn find_keybind(&self, keycode: u8, mask: Modifiers) -> Option<Command> {
        let config = self.inner();
        if mask.is_empty() && !config.has_unmodified_binding {
            return None;
        }
        config
            .bindings_by_code
            .get(&keycode)?
            .iter()
            .find_map(|(modifiers, command)| modifiers.matches(mask).then(|| command.clone()))
    }

    /// Returns `(swipe_gesture_fingers, overview_gesture_fingers)` from a single
    /// config snapshot load for the `CGEventTap` gesture hot path.
    pub(crate) fn gesture_finger_counts(
        &self,
        min_fingers: usize,
    ) -> (Option<usize>, Option<usize>) {
        let config = self.inner();
        let gesture = config.swipe.as_ref().and_then(|s| s.gesture.as_ref());
        let swipe_fingers = gesture
            .and_then(|g| g.fingers_count)
            .or(config.options.swipe_gesture_fingers);
        let swipe = swipe_fingers.filter(|fingers| *fingers >= min_fingers);
        let overview = gesture
            .and_then(|g| g.overview_fingers)
            .filter(|fingers| *fingers >= 3 && Some(*fingers) != swipe_fingers);
        (swipe, overview)
    }

    /// Finds window properties for a window.
    /// It iterates through configured window parameters and returns all matching rules.
    /// A rule matches when its title regex matches and each of its bundle ID, role
    /// and subrole (if set) equals the window's. A rule's role or subrole never
    /// matches a window that reports none.
    ///
    /// # Arguments
    ///
    /// * `title` - The title of the window to match.
    /// * `bundle_id` - The bundle identifier of the application owning the window.
    /// * `role` - The window's accessibility role, if it reports one.
    /// * `subrole` - The window's accessibility subrole, if it reports one.
    ///
    /// # Returns
    ///
    /// A `Vec<WindowParams>` containing all matching window rules.
    /// Whether any configured `[windows.<rule>]` specifies a `desktop` placement target.
    #[must_use]
    pub fn has_desktop_window_rules(&self) -> bool {
        self.inner()
            .windows
            .as_ref()
            .is_some_and(|windows| windows.values().any(|params| params.desktop.is_some()))
    }

    /// Whether any configured `[windows.<rule>]` sets `manage = true`.
    #[must_use]
    pub fn has_forced_manage_rules(&self) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            windows
                .values()
                .any(|params| params.manage.is_some_and(|manage| manage))
        })
    }

    /// Whether any configured `[windows.<rule>]` specifies `passthrough_keys`.
    #[must_use]
    pub fn has_passthrough_rules(&self) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            windows
                .values()
                .any(|params| !params.passthrough_keys().is_empty())
        })
    }

    /// Whether any configured `[windows.<rule>]` overrides `border_radius`.
    #[must_use]
    pub fn has_border_radius_rules(&self) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            windows
                .values()
                .any(|params| params.border_radius.is_some())
        })
    }

    pub fn find_window_properties(
        &self,
        title: &str,
        bundle_id: &str,
        role: Option<&str>,
        subrole: Option<&str>,
    ) -> Vec<WindowParams> {
        self.inner()
            .windows
            .as_ref()
            .map(|windows| {
                windows
                    .values()
                    .filter(|params| {
                        let bundle_match =
                            params.bundle_id.as_ref().map(|id| id.as_str() == bundle_id);
                        let role_match = params.role.as_deref().map(|r| Some(r) == role);
                        let subrole_match = params.subrole.as_deref().map(|s| Some(s) == subrole);
                        bundle_match.is_none_or(|m| m)
                            && role_match.is_none_or(|m| m)
                            && subrole_match.is_none_or(|m| m)
                            && params.title.is_match(title)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    /// Returns `true` if any window rule for the given bundle ID requests that the
    /// process be forcibly managed even when macOS reports it as unobservable.
    pub fn should_force_manage_process(&self, process: &dyn ProcessApi) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            let Some(bundle_id) = process.bundle_id() else {
                return false;
            };
            windows.values().any(|params| {
                params
                    .bundle_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == bundle_id)
                    && params.manage.is_some_and(|manage| manage)
            })
        })
    }

    pub fn sliver_height(&self) -> f64 {
        self.inner()
            .options
            .sliver_height
            .unwrap_or(1.0)
            .clamp(0.1, 1.0)
    }

    pub fn sliver_width(&self) -> i32 {
        i32::from(self.inner().options.sliver_width.unwrap_or(5)).max(1)
    }

    pub fn edge_padding(&self) -> (i32, i32, i32, i32) {
        let config = self.inner();
        let o = &config.options;
        let p = config.padding.as_ref();
        (
            i32::from(p.and_then(|p| p.top).or(o.padding_top).unwrap_or(0)),
            i32::from(p.and_then(|p| p.right).or(o.padding_right).unwrap_or(0)),
            i32::from(p.and_then(|p| p.bottom).or(o.padding_bottom).unwrap_or(0)),
            i32::from(p.and_then(|p| p.left).or(o.padding_left).unwrap_or(0)),
        )
    }

    pub fn preset_column_widths(&self) -> Vec<f64> {
        self.inner().options.preset_column_widths.clone()
    }

    pub fn preset_stack_heights(&self) -> Vec<f64> {
        self.inner().options.preset_stack_heights.clone()
    }

    pub fn swipe_gesture_direction(&self) -> SwipeGestureDirection {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.direction)
            .or(config.options.swipe_gesture_direction)
            .unwrap_or(SwipeGestureDirection::Natural)
    }

    pub fn swipe_gesture_fingers(&self) -> Option<usize> {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.fingers_count)
            .or(config.options.swipe_gesture_fingers)
    }

    pub fn swipe_gesture_paging(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.paging)
            .unwrap_or(false)
    }

    #[cfg(any(feature = "lua", test))]
    pub fn swipe_gesture_page_distance_cm(&self) -> f64 {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.page_distance_cm)
            .unwrap_or(2.0)
    }

    pub fn swipe_gesture_haptics(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.haptics)
            .unwrap_or(true)
    }

    pub fn swipe_gesture_rubber_band(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.rubber_band)
            .unwrap_or(true)
    }

    pub(crate) fn swipe_paging_config(
        &self,
    ) -> (bool, Option<usize>, SwipeGestureDirection, f64, bool) {
        let config = self.inner();
        let gesture = config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref());
        let paging = gesture.and_then(|g| g.paging).unwrap_or(false);
        let fingers = gesture
            .and_then(|g| g.fingers_count)
            .or(config.options.swipe_gesture_fingers);
        let direction = gesture
            .and_then(|g| g.direction)
            .or(config.options.swipe_gesture_direction)
            .unwrap_or(SwipeGestureDirection::Natural);
        let distance_cm = gesture.and_then(|g| g.page_distance_cm).unwrap_or(2.0);
        let haptics = gesture.and_then(|g| g.haptics).unwrap_or(true);
        (paging, fingers, direction, distance_cm, haptics)
    }

    /// Finger count for the overview gesture, if enabled and distinct from
    /// the window-swipe count.
    pub fn overview_gesture_fingers(&self) -> Option<usize> {
        let config = self.inner();
        let gesture = config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref());
        let swipe_fingers = gesture
            .and_then(|g| g.fingers_count)
            .or(config.options.swipe_gesture_fingers);
        gesture
            .and_then(|g| g.overview_fingers)
            .filter(|fingers| *fingers >= 3 && Some(*fingers) != swipe_fingers)
    }

    /// Most windows streaming live in the overview at once.
    pub fn overview_live_previews(&self) -> usize {
        self.inner()
            .overview
            .as_ref()
            .and_then(|o| o.live_previews)
            .unwrap_or(4)
    }

    /// See [`OverviewOptions::live_margin`].
    pub fn overview_live_margin(&self) -> f64 {
        self.inner()
            .overview
            .as_ref()
            .and_then(|o| o.live_margin)
            .filter(|m| m.is_finite())
            .unwrap_or(0.0)
            .max(0.0)
    }

    /// See [`OverviewOptions::ring_color`].
    pub fn overview_ring_color(&self) -> (f64, f64, f64) {
        self.inner()
            .overview
            .as_ref()
            .and_then(|o| o.ring_color.as_deref())
            .map_or((0.45, 0.65, 1.0), parse_hex_color)
    }

    /// See [`OverviewOptions::ring_width`].
    pub fn overview_ring_width(&self) -> f64 {
        self.inner()
            .overview
            .as_ref()
            .and_then(|o| o.ring_width)
            .filter(|w| w.is_finite())
            .unwrap_or(2.5)
            .max(0.0)
    }

    /// See [`OverviewOptions::ring_gap`].
    pub fn overview_ring_gap(&self) -> f64 {
        self.inner()
            .overview
            .as_ref()
            .and_then(|o| o.ring_gap)
            .filter(|g| g.is_finite())
            .unwrap_or(2.0)
            .max(0.0)
    }

    pub fn swipe_vertical(&self) -> bool {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.vertical)
            // Enabled by default
            .is_none_or(|vertical| vertical)
    }

    pub fn has_dim_inactive_color(&self) -> bool {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .is_some()
            || config.options.dim_inactive_color.is_some()
    }

    pub fn dim_inactive_opacity(&self) -> f32 {
        let config = self.inner();
        let color = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .or(config.options.dim_inactive_color.as_ref());
        if color.is_none() {
            return 0.0;
        }
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.opacity)
            .or(config.options.dim_inactive_windows)
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    pub fn dim_inactive_color(&self) -> (f64, f64, f64) {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_deref())
            .or(config.options.dim_inactive_color.as_deref())
            .map_or((0.0, 0.0, 0.0), parse_hex_color)
    }

    pub fn border_active_window(&self) -> bool {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.enabled)
            .or(config.options.border_active_window)
            .unwrap_or(false)
    }

    pub fn border_color(&self, is_dark: bool) -> (f64, f64, f64) {
        let config = self.inner();
        let border = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref());
        border
            .filter(|_| is_dark)
            .and_then(|border| border.color_night.as_deref())
            .or(border.and_then(|border| border.color.as_deref()))
            .or(config.options.border_color.as_deref())
            .map_or((1.0, 1.0, 1.0), parse_hex_color)
    }

    pub fn border_opacity(&self) -> f64 {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.opacity)
            .or(config.options.border_opacity)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    pub fn border_width(&self) -> f64 {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.width)
            .or(config.options.border_width)
            .unwrap_or(2.0)
            .max(0.0)
    }

    pub fn border_radius(&self) -> BorderRadiusOption {
        let config = self.inner();
        match config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.radius.clone())
            .or(config.options.border_radius.clone())
            .unwrap_or(BorderRadiusOption::Auto)
        {
            BorderRadiusOption::Auto if macos_major_version() == 26 => BorderRadiusOption::Auto,
            BorderRadiusOption::Value(value) => BorderRadiusOption::Value(value.max(0.0)),
            BorderRadiusOption::Auto => BorderRadiusOption::Value(10.0),
        }
    }

    pub fn menubar_height(&self) -> Option<i32> {
        self.inner().options.menubar_height.map(i32::from)
    }

    pub fn tab_indicator_enabled(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.enabled)
            .unwrap_or(true)
    }

    pub fn tab_indicator_position(&self) -> TabIndicatorPosition {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.position)
            .unwrap_or_default()
    }

    pub fn tab_indicator_width(&self) -> f64 {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.width)
            .unwrap_or(6.0)
            .max(0.0)
    }

    pub fn tab_indicator_gap(&self) -> f64 {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.gap)
            .unwrap_or(4.0)
            .max(0.0)
    }

    pub fn tab_indicator_segment_gap(&self) -> f64 {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.segment_gap)
            .unwrap_or(2.0)
            .max(0.0)
    }

    pub fn tab_indicator_active_color(&self) -> (f64, f64, f64) {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.active_color.as_deref())
            .map_or((0.353, 0.784, 0.980), parse_hex_color)
    }

    pub fn tab_indicator_inactive_color(&self) -> (f64, f64, f64) {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.tab_indicator.as_ref())
            .and_then(|tab_indicator| tab_indicator.inactive_color.as_deref())
            .map_or((0.4, 0.4, 0.4), parse_hex_color)
    }

    pub fn raw_swipe_sensitivity(&self) -> f64 {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.sensitivity)
            .or(config.options.swipe_sensitivity)
            .unwrap_or(0.35)
            .clamp(0.1, 2.0)
    }

    pub fn swipe_sensitivity(&self) -> f64 {
        self.raw_swipe_sensitivity() * SWIPE_SENSITIVITY_CALIBRATION
    }

    pub fn continuous_swipe(&self) -> bool {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.continuous)
            .or(config.options.continuous_swipe)
            // Default: true (enabled).
            .unwrap_or(true)
    }

    pub fn raw_swipe_deceleration(&self) -> f64 {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.deceleration)
            .or(config.options.swipe_deceleration)
            .unwrap_or(4.0)
            .clamp(1.0, 10.0)
    }

    pub fn swipe_deceleration(&self) -> f64 {
        self.raw_swipe_deceleration() * SWIPE_DECELERATION_CALIBRATION
    }

    pub fn mouse_resize_modifier(&self) -> Option<Modifiers> {
        self.inner().options.mouse_resize_modifier
    }

    pub fn ffm_disable_modifier(&self) -> Option<Modifiers> {
        self.inner().options.ffm_disable_modifier
    }

    pub fn restore_enabled(&self) -> bool {
        self.inner()
            .restore
            .as_ref()
            .and_then(|restore| restore.enabled)
            .unwrap_or(true)
    }

    pub fn restore_startup_grace(&self) -> Duration {
        Duration::from_millis(
            self.inner()
                .restore
                .as_ref()
                .and_then(|restore| restore.startup_grace_ms)
                .unwrap_or(2000),
        )
    }

    pub fn restore_missing_windows(&self) -> MissingWindowBehavior {
        self.inner()
            .restore
            .as_ref()
            .and_then(|restore| restore.missing_windows)
            .unwrap_or(MissingWindowBehavior::Ignore)
    }

    pub fn swipe_scroll_modifier(&self) -> Modifiers {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.modifier)
            .unwrap_or(Modifiers::ALT)
    }

    pub fn swipe_scroll_vertical_modifier(&self) -> Option<Modifiers> {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.vertical_modifier)
    }

    pub fn swipe_scroll_window_step(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.window_step)
            .unwrap_or(false)
    }

    pub fn window_dim_ratio(&self, is_dark: bool) -> Option<f32> {
        let config = self.inner();
        if config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .is_some()
            || config.options.dim_inactive_color.is_some()
        {
            // This is not our dimming - it's the color one.
            return None;
        }

        let dim = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref());

        if is_dark {
            dim.and_then(|d| d.opacity_night)
                .or(dim.and_then(|d| d.opacity))
                .or(config.options.dim_inactive_windows)
        } else {
            dim.and_then(|d| d.opacity)
                .or(config.options.dim_inactive_windows)
        }
    }

    /// Returns the allowed hidden fraction of a window before a focus change
    /// forces it into view. 0.0 = always bring into view (eager),
    /// 1.0 = never move unless fully invisible (lazy). Default: 0.0.
    pub fn window_hidden_ratio(&self) -> f64 {
        self.inner()
            .options
            .window_hidden_ratio
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    pub fn window_resize_cycle(&self) -> bool {
        self.inner().options.window_resize_cycle.unwrap_or(true)
    }

    /// The share of the viewport that one step resize adds or removes: the
    /// option when it is above 0 and at most 1, otherwise 0.05.
    pub fn window_resize_step(&self) -> f64 {
        self.inner()
            .options
            .window_resize_step
            .filter(|step| step.is_finite() && *step > 0.0 && *step <= 1.0)
            .unwrap_or(0.05)
    }

    pub fn auto_center(&self) -> bool {
        self.inner()
            .options
            .auto_center
            .is_some_and(|center| center)
    }

    pub fn horizontal_mouse_warp(&self) -> Option<i16> {
        self.inner().options.horizontal_mouse_warp
    }

    /// Returns `true` if focus should follow the mouse based on the current configuration.
    /// If the configuration option is not set, it defaults to `true`.
    pub fn focus_follows_mouse(&self) -> bool {
        // Default is enabled.
        self.inner()
            .options
            .focus_follows_mouse
            .is_none_or(|ffm| ffm)
    }

    /// Returns `true` if the mouse cursor should follow the focused window based on the current configuration.
    /// If the configuration option is not set, it defaults to `true`.
    pub fn mouse_follows_focus(&self) -> bool {
        // Default is enabled.
        self.inner()
            .options
            .mouse_follows_focus
            .is_none_or(|mff| mff)
    }

    pub fn horizontal_mouse_warp_offset(&self) -> i32 {
        self.inner()
            .options
            .horizontal_mouse_warp_offset
            .unwrap_or(0)
    }

    pub fn horizontal_mouse_warp_lowest_below(&self) -> bool {
        self.inner()
            .options
            .horizontal_mouse_warp_lowest_below
            .is_some_and(|below| below)
    }

    pub fn remember_display_setups(&self) -> bool {
        self.inner()
            .options
            .remember_display_setups
            .is_some_and(|remember| remember)
    }

    pub fn reap_empty_workspaces(&self) -> bool {
        // Default is disabled..
        self.inner()
            .options
            .reap_empty_workspaces
            .is_some_and(|reap| reap)
    }

    pub fn native_tabs_enabled(&self) -> bool {
        // Default is enabled.
        !self
            .inner()
            .options
            .disable_native_tabs
            .is_some_and(|disabled| disabled)
    }

    pub fn workspace_menu_status(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.workspace_menu_status)
            .is_none_or(|enabled| enabled)
    }

    pub fn workspace_popup_status(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.workspace_popup_status)
            .is_none_or(|enabled| enabled)
    }

    pub fn virtual_workspace_animations(&self) -> bool {
        // Default is disabled
        self.inner()
            .options
            .virtual_workspace_animations
            .is_some_and(|enabled| enabled)
    }

    /// Number of virtual workspaces to pre-create on each physical space at
    /// startup. Default: 1 (just the physical space itself, no extra virtual
    /// workspaces).
    pub fn default_workspaces(&self) -> u32 {
        self.inner().default_workspaces.unwrap_or(1).max(1)
    }

    pub fn insert_windows_mid_strip(&self) -> bool {
        // Default is disabled: appending to the end of the strip is the
        // expected behaviour, especially when moving several windows.
        self.inner()
            .options
            .insert_windows_mid_strip
            .is_some_and(|enabled| enabled)
    }

    pub fn create_workspace_automatically(&self) -> bool {
        self.inner()
            .options
            .create_virtual_workspace_automatically
            .is_some_and(|enabled| enabled)
    }
    pub fn menubar_enabled(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.enabled)
            .is_none_or(|enabled| enabled)
    }
    pub fn menubar_orientation(&self) -> MenubarOrientation {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.orientation)
            .unwrap_or(MenubarOrientation::Default)
    }
    pub fn menubar_gradient(&self) -> Vec<(f64, f64, f64)> {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.colors.as_ref())
            .into_iter()
            .flatten()
            .map(|hex_string| resolve_menubar_color(hex_string))
            .collect()
    }
    /// True when at least one menubar colour is an explicit hex stop rather than
    /// the empty-string system-appearance sentinel.
    pub fn menubar_has_external_gradient(&self) -> bool {
        self.menubar_gradient()
            .iter()
            .any(|(red, _, _)| !red.is_nan())
    }
    pub fn menubar_gradient_angle(&self) -> f64 {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.angle)
            .unwrap_or(90.0)
    }
    pub fn menubar_descriptor_style(&self) -> DescriptorStyle {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.style)
            .unwrap_or(DescriptorStyle::Symbol)
    }
    pub fn menubar_descriptor_text(&self) -> String {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.text.clone())
            .unwrap_or(String::from("VW"))
    }
    pub fn menubar_descriptor_symbol(&self) -> String {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.symbol.clone())
            .unwrap_or(String::from("fish.fill"))
    }
    pub fn menubar_indicator_style(&self) -> IndicatorStyle {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.style)
            .unwrap_or(IndicatorStyle::Mono)
    }
    pub fn menubar_indicator_format(&self) -> IndicatorFormat {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.format)
            .unwrap_or(IndicatorFormat::Default)
    }
    pub fn menubar_indicator_font_size(&self) -> f64 {
        const DEFAULT_FONT_SIZE: f64 = 13.0;
        const MIN_FONT_SIZE: f64 = 1.0;
        const MAX_FONT_SIZE: f64 = 24.0;
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.font_size)
            .filter(|font_size| font_size.is_finite())
            .unwrap_or(DEFAULT_FONT_SIZE)
            .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    }
    pub fn menubar_indicator_active_character(&self) -> char {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.active_character)
            .unwrap_or('☉')
    }
    pub fn menubar_indicator_inactive_character(&self) -> char {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.inactive_character)
            .unwrap_or('○')
    }
}

fn resolve_menubar_color(hex: &str) -> (f64, f64, f64) {
    let check_string = hex.is_empty();
    if !check_string {
        return parse_hex_color(hex);
    }
    (f64::NAN, f64::NAN, f64::NAN)
}

fn parse_hex_color(hex: &str) -> (f64, f64, f64) {
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.len() != 6 || !hex.is_ascii() {
        return (1.0, 1.0, 1.0);
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(255);
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(255);
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(255);
    (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    )
}

impl Default for Config {
    /// Returns a default `Config` instance with an empty `InnerConfig`.
    fn default() -> Self {
        Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::default())),
        }
    }
}

impl TryFrom<&str> for Config {
    type Error = crate::errors::Error;

    fn try_from(input: &str) -> std::result::Result<Self, Self::Error> {
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(input)?)),
        })
    }
}

impl From<(MainOptions, Vec<WindowParams>)> for Config {
    fn from((options, params): (MainOptions, Vec<WindowParams>)) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig {
                options,
                windows: params
                    .into_iter()
                    .enumerate()
                    .map(|(nr, param)| Some((format!("param{nr}"), param)))
                    .collect(),
                ..Default::default()
            })),
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum OneOrMore {
    Single(Keybinding),
    Multiple(Vec<Keybinding>),
}

impl OneOrMore {
    fn all(&self) -> &[Keybinding] {
        match self {
            OneOrMore::Single(one) => std::slice::from_ref(one),
            OneOrMore::Multiple(many) => many.as_slice(),
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&mut Keybinding) -> bool) {
        match self {
            OneOrMore::Single(one) => {
                if !keep(one) {
                    *self = OneOrMore::Multiple(Vec::new());
                }
            }
            OneOrMore::Multiple(many) => many.retain_mut(keep),
        }
    }
}

/// `InnerConfig` holds the actual configuration data parsed from a file, including options, keybindings, and window parameters.
/// It is typically accessed via an `Arc<RwLock<InnerConfig>>` within the `Config` struct.
#[derive(Deserialize, Debug, Default)]
struct InnerConfig {
    // Defaulted so a config may omit these; otherwise serde requires them.
    #[serde(default)]
    options: MainOptions,
    #[serde(default)]
    bindings: HashMap<String, OneOrMore>,
    #[serde(skip)]
    bindings_by_code: HashMap<u8, Vec<(Modifiers, Command)>>,
    #[serde(skip)]
    has_unmodified_binding: bool,
    windows: Option<HashMap<String, WindowParams>>,
    decorations: Option<decorations::DecorationsOptions>,
    default_workspaces: Option<u32>,
    swipe: Option<swipe::SwipeOptions>,
    padding: Option<padding::PaddingOptions>,
    restore: Option<RestoreOptions>,
    overview: Option<OverviewOptions>,
}

/// `[overview]`: the niri-style overview.
#[derive(Deserialize, Debug, Default, Clone)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct OverviewOptions {
    /// How many windows show live (streamed) previews at once; the others
    /// show snapshots. 0 turns live previews off. Default: 4.
    pub live_previews: Option<usize>,
    /// How far past the screen edge (as a fraction of the display height)
    /// a card keeps streaming, so cards scrolled just out of view don't
    /// stop and restart. Default: 0.
    pub live_margin: Option<f64>,
    /// Colour of the ring around the focused or selected card, as
    /// `"#rrggbb"`. Default: `"#73a6ff"`.
    pub ring_color: Option<String>,
    /// Width of that ring when fully open, in points. Default: 2.5.
    pub ring_width: Option<f64>,
    /// Space between a card's edge and its ring (which sits outside the
    /// card), in points when fully open. Default: 2.
    pub ring_gap: Option<f64>,
}

impl InnerConfig {
    /// Creates a new `InnerConfig` by reading and parsing the configuration file from the specified `path`.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(InnerConfig)` if the configuration is parsed successfully, otherwise `Err(Error)` with an error message.
    fn new(input: &str) -> Result<InnerConfig> {
        InnerConfig::parse_config(input)
    }

    /// Parses the configuration from a string `input`.
    /// It populates the `code` and `command` fields of `Keybinding` by looking up virtual keys and literal keycodes.
    ///
    /// # Arguments
    ///
    /// * `input` - The string content of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(InnerConfig)` if the parsing is successful, otherwise `Err(Error)` with an error message.
    fn parse_config(input: &str) -> Result<InnerConfig> {
        let config: InnerConfig = toml::from_str(input)?;
        if !config.needs_virtual_keys() {
            return Ok(config);
        }

        let virtual_keys = keymap_for_config_parsing();
        Self::parse_config_with_virtual_keys(input, &virtual_keys)
    }

    fn parse_config_with_virtual_keys(
        input: &str,
        virtual_keys: &[(String, u8)],
    ) -> Result<InnerConfig> {
        let mut config: InnerConfig = toml::from_str(input)?;

        for (command, bindings) in &mut config.bindings {
            let argv = command.split('_').collect::<Vec<_>>();
            let parsed = parse_command(&argv)?;
            let fn_name = function_name!();
            // An unresolved binding keeps the deserialized code 0, which is
            // the A key, so it must go.
            bindings.retain(|binding| {
                if let Some(code) = keycode_for_key_name(&binding.key, virtual_keys) {
                    binding.code = code;
                    binding.command = parsed.clone();
                    info!("bind: {binding:?}");
                    true
                } else {
                    error!("{fn_name}: invalid key '{}'", &binding.key);
                    false
                }
            });
        }
        config.rebuild_binding_index();

        // Resolve passthrough keybinding strings into (keycode, modifiers) pairs.
        if let Some(windows) = &mut config.windows {
            for params in windows.values_mut() {
                for input in &params.bindings_passthrough {
                    match resolve_keybinding_str(input, virtual_keys) {
                        Ok(pair) => params.parsed_passthrough.push(pair),
                        Err(err) => error!("passthrough: {err}"),
                    }
                }
            }
        }

        Ok(config)
    }

    fn rebuild_binding_index(&mut self) {
        self.bindings_by_code.clear();
        self.has_unmodified_binding = false;
        for binding in self.bindings.values().flat_map(OneOrMore::all) {
            if binding.modifiers.is_empty() {
                self.has_unmodified_binding = true;
            }
            self.bindings_by_code
                .entry(binding.code)
                .or_default()
                .push((binding.modifiers, binding.command.clone()));
        }
    }

    fn needs_virtual_keys(&self) -> bool {
        !self.bindings.is_empty()
            || self.windows.as_ref().is_some_and(|windows| {
                windows
                    .values()
                    .any(|params| !params.bindings_passthrough.is_empty())
            })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum MissingWindowBehavior {
    Ignore,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct RestoreOptions {
    pub enabled: Option<bool>,
    pub startup_grace_ms: Option<u64>,
    pub missing_windows: Option<MissingWindowBehavior>,
}

/// `MainOptions` represents the primary configuration options for the window manager.
/// These options control various behaviors such as mouse focus, gesture recognition, and window animation.
#[derive(Deserialize, Clone, Debug, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MainOptions {
    /// Enables or disables focus follows mouse behavior.
    pub focus_follows_mouse: Option<bool>,
    /// Enables or disables mouse follows focus behavior.
    pub mouse_follows_focus: Option<bool>,
    /// Warps the mouse to the closest screen when at the edge.
    pub horizontal_mouse_warp: Option<i16>,
    /// Vertical pixel offset applied to the warp landing position, signed by
    /// warp direction. Use to compensate for physical desk arrangement
    /// differing from the macOS arrangement (e.g. portrait monitor sitting
    /// higher or lower than the laptop). When warping downward (target below
    /// source) the offset is added; when warping upward, subtracted.
    pub horizontal_mouse_warp_offset: Option<i32>,
    /// Puts the lowest display below the warp row instead of in it.
    pub horizontal_mouse_warp_lowest_below: Option<bool>,
    /// A list of preset column widths (as ratios) used for resizing windows.
    #[serde(default = "default_preset_column_widths")]
    pub preset_column_widths: Vec<f64>,
    /// A list of preset heights (as ratios of the viewport) used when resizing
    /// a window vertically inside a stack.
    #[serde(default = "default_preset_stack_heights")]
    pub preset_stack_heights: Vec<f64>,
    /// Exponential ease-out decay rate (per second) for window animations.
    /// Unset, `<= 0.0`, or non-finite values disable animation (instant snap).
    pub animation_speed: Option<f64>,
    /// Automatically center the window when switching focus with keyboard.
    pub auto_center: Option<bool>,
    /// Height of off-screen window slivers as a ratio (0.0–1.0) of the display height.
    /// Lower values hide the window's corner radius at screen edges.
    /// Default: 1.0 (full height).
    pub sliver_height: Option<f64>,
    /// Width of off-screen window slivers in pixels.
    /// Default: 5 pixels.
    pub sliver_width: Option<u16>,
    /// Legacy top-level padding (deprecated; use `[padding]`).
    pub padding_top: Option<u16>,
    pub padding_bottom: Option<u16>,
    pub padding_left: Option<u16>,
    pub padding_right: Option<u16>,
    /// Legacy top-level dim options (deprecated; use `[decorations.inactive.dim]`).
    pub dim_inactive_windows: Option<f32>,
    pub dim_inactive_color: Option<String>,
    /// Legacy top-level border options (deprecated; use `[decorations.active.border]`).
    pub border_active_window: Option<bool>,
    pub border_color: Option<String>,
    pub border_opacity: Option<f64>,
    pub border_width: Option<f64>,
    #[serde(
        default,
        deserialize_with = "decorations::deserialize_border_radius_option"
    )]
    pub border_radius: Option<BorderRadiusOption>,
    /// Legacy top-level swipe options (deprecated; use `[swipe]`).
    pub swipe_gesture_fingers: Option<usize>,
    pub swipe_gesture_direction: Option<SwipeGestureDirection>,

    pub continuous_swipe: Option<bool>,
    pub swipe_sensitivity: Option<f64>,
    pub swipe_deceleration: Option<f64>,
    /// The modifier key used for mouse-based window resizing.
    #[serde(default, deserialize_with = "deserialize_modifier")]
    #[cfg_attr(test, serde(serialize_with = "serialize_modifier"))]
    pub mouse_resize_modifier: Option<Modifiers>,
    /// Modifier key(s) that temporarily suppress focus-follows-mouse while held.
    #[serde(default, deserialize_with = "deserialize_modifier")]
    #[cfg_attr(test, serde(serialize_with = "serialize_modifier"))]
    pub ffm_disable_modifier: Option<Modifiers>,
    /// Override the system menubar height (in pixels).
    /// When set, this value is used instead of the height reported by macOS.
    pub menubar_height: Option<u16>,
    /// How much of a window may be hidden before a focus change forces it into
    /// view. 0.0 (default) = always bring into view. 1.0 = never move unless
    /// fully invisible. E.g. 0.5 = tolerate up to 50% hidden.
    pub window_hidden_ratio: Option<f64>,

    /// Whether grow/shrink cycles back when reaching the end of presets. Applies
    /// to both the horizontal and the vertical resize commands.
    /// Default: true (cycles). Set to false to stop at the limits.
    pub window_resize_cycle: Option<bool>,

    /// The share of the viewport width or height (0.0-1.0) that the step
    /// resize commands add or remove. Default: 0.05.
    pub window_resize_step: Option<f64>,

    /// If enabled, an empty virtual workspace will be removed.
    /// Default: true.
    pub reap_empty_workspaces: Option<bool>,

    /// Remembers the layout of each display setup and restores it when that setup returns.
    /// Default: false.
    pub remember_display_setups: Option<bool>,

    /// Disable detection of native macOS tabs. When set, newly-spawned windows are
    /// never auto-merged into a tab group with an existing same-app sibling.
    /// Default: false.
    pub disable_native_tabs: Option<bool>,

    /// Enable animation of virtual workspace swaps.
    /// Off by default, because people use virtual workspaces due to the slow animation of the
    /// native macOS workspaces.
    pub virtual_workspace_animations: Option<bool>,

    /// When moving a window to another virtual workspace, insert it at the column
    /// matching its current on-screen position (keeping it where you see it,
    /// shifting the rest) instead of appending it to the end of the strip.
    /// Off by default.
    pub insert_windows_mid_strip: Option<bool>,

    /// If a non-enumerated (e.g. South) gesture or window movement would target a nonexistent
    /// virtual workspace, create the workspace automatically.
    pub create_virtual_workspace_automatically: Option<bool>,
}

/// Returns a default set of column widths.
pub fn default_preset_column_widths() -> Vec<f64> {
    vec![0.25, 0.33333, 0.50, 0.66667, 0.75, 1.0, 1.5, 2.0]
}

/// Returns a default set of stacked window heights. Unlike widths there is no
/// vertical scrolling, so ratios never exceed the viewport.
pub fn default_preset_stack_heights() -> Vec<f64> {
    vec![0.25, 0.33333, 0.50, 0.66667, 0.75]
}

/// `Keybinding` represents a keyboard shortcut and the command it triggers.
/// It includes the key, its raw keycode, modifier keys, and the associated command.
#[derive(Debug)]
pub struct Keybinding {
    pub key: String,
    pub code: u8,
    pub modifiers: Modifiers,
    pub command: Command,
}

impl<'de> Deserialize<'de> for Keybinding {
    /// Deserializes a `Keybinding` from a string input. The input string is expected to be in a format like "`modifier+modifier-key`" or "`key`".
    /// Examples: "`ctrl+alt-q`", "`shift-tab`", "`h`".
    ///
    /// # Arguments
    ///
    /// * `deserializer` - The deserializer used to parse the input.
    ///
    /// # Returns
    ///
    /// `Ok(Self)` if the deserialization is successful, otherwise `Err(D::Error)` with a custom error message.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = String::deserialize(deserializer)?;
        let mut parts = input.split('-').map(str::trim).collect::<Vec<_>>();
        let key = parts.pop();

        if parts.len() > 1 || key.is_none() {
            return Err(de::Error::custom(format!("Too many dashes: {input:?}")));
        }

        let modifiers = match parts.pop() {
            Some(modifiers) => parse_modifiers(modifiers).map_err(de::Error::custom)?,
            None => Modifiers::empty(),
        };

        Ok(Keybinding {
            key: key.unwrap().to_string(),
            code: 0,
            modifiers,
            command: Command::Quit,
        })
    }
}

/// The initial width of a managed window, either fixed or based on the focused window.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(untagged)]
pub enum InitialWindowWidth {
    Ratio(f64),
    Mode(InitialWindowWidthMode),
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialWindowWidthMode {
    ComplementFocused,
}

impl InitialWindowWidth {
    pub fn ratio(self, focused_ratio: Option<f64>) -> f64 {
        match self {
            Self::Ratio(ratio) => ratio,
            Self::Mode(InitialWindowWidthMode::ComplementFocused) => {
                // The first window, or one opened from an almost full-width
                // window, should occupy the display rather than a tiny sliver.
                let Some(ratio) = focused_ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0)
                else {
                    return 1.0;
                };
                if ratio >= 0.95 { 1.0 } else { 1.0 - ratio }
            }
        }
    }
}

#[test]
#[allow(clippy::float_cmp)]
fn test_initial_window_width_config() {
    let config = Config::try_from(
        r#"
[windows.dynamic]
title = ".*"
width = "complement_focused"
"#,
    )
    .expect("dynamic width rule parses");
    let width = config.find_window_properties("Window 1", "", None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.75);
    assert_eq!(width.ratio(Some(0.5)), 0.5);
    assert_eq!(width.ratio(Some(0.95)), 1.0);
    assert_eq!(width.ratio(Some(1.0)), 1.0);
    assert_eq!(width.ratio(None), 1.0);

    let config = Config::try_from(
        r#"
[windows.fixed]
title = ".*"
width = 0.5
"#,
    )
    .expect("fixed width rule still parses");
    let width = config.find_window_properties("Window 1", "", None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.5);
}

#[test]
fn test_window_desktop_rule_config() {
    let config = Config::try_from(
        r#"
[windows.slack]
title = "Slack"
desktop = 2

[windows.pip]
title = "PiP"
desktop = "all"
"#,
    )
    .expect("desktop window rules parse");

    let slack = config.find_window_properties("Slack", "", None, None);
    assert_eq!(
        slack[0].desktop,
        Some(DesktopRuleTarget::Number(
            std::num::NonZeroU32::new(2).unwrap()
        ))
    );
    let pip = config.find_window_properties("PiP", "", None, None);
    assert_eq!(pip[0].desktop, Some(DesktopRuleTarget::All));

    assert!(
        Config::try_from("[windows.bad]\ntitle = \".*\"\ndesktop = 0\n").is_err(),
        "desktop = 0 must be rejected"
    );
    assert!(
        Config::try_from("[windows.bad]\ntitle = \".*\"\ndesktop = \"current\"\n").is_err(),
        "unknown desktop string must be rejected"
    );
}

/// Target Desktop placement in a `[windows.<rule>]` entry (`desktop = 2` or `desktop = "all"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopRuleTarget {
    Number(std::num::NonZeroU32),
    All,
}

impl<'de> Deserialize<'de> for DesktopRuleTarget {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DesktopRuleVisitor;

        impl de::Visitor<'_> for DesktopRuleVisitor {
            type Value = DesktopRuleTarget;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 1-based desktop integer (>= 1) or \"all\"")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                u32::try_from(v)
                    .ok()
                    .and_then(std::num::NonZeroU32::new)
                    .map(DesktopRuleTarget::Number)
                    .ok_or_else(|| E::custom("desktop number must be >= 1"))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                u64::try_from(v)
                    .ok()
                    .ok_or_else(|| E::custom("desktop number must be >= 1"))
                    .and_then(|u| self.visit_u64(u))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                if v.is_finite() && v >= 1.0 && v.fract() == 0.0 && v <= f64::from(u32::MAX) {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    self.visit_u64(v as u64)
                } else {
                    Err(E::custom("desktop number must be an integer >= 1"))
                }
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                match v {
                    "all" => Ok(DesktopRuleTarget::All),
                    _ => Err(E::custom(format!(
                        "invalid desktop rule {v:?}: expected >= 1 or \"all\""
                    ))),
                }
            }
        }

        deserializer.deserialize_any(DesktopRuleVisitor)
    }
}

/// `WindowParams` defines rules and properties for specific windows based on their title or bundle ID.
/// These parameters can override default window management behavior, such as forcing a window to float or setting its initial index.
#[derive(Clone, Debug, Deserialize)]
pub struct WindowParams {
    /// A regular expression to match against the window's title.
    #[serde(deserialize_with = "deserialize_title")]
    title: Regex,
    /// An optional bundle identifier to match against the application's bundle ID.
    bundle_id: Option<String>,
    /// An optional accessibility role (e.g. `AXWindow`) the window must report exactly.
    role: Option<String>,
    /// An optional accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`) the
    /// window must report exactly.
    subrole: Option<String>,
    /// If `true`, the window will be managed as a floating window (not tiled).
    pub floating: Option<bool>,
    /// If `true`, force the process/window to be managed even if macOS reports it as
    /// unobservable or the window does not look like a standard window.
    pub manage: Option<bool>,
    /// An optional preferred index for the window's position in the window strip.
    pub index: Option<usize>,
    /// Native macOS Desktop placement when the window spawns (`2` or `"all"`).
    pub desktop: Option<DesktopRuleTarget>,
    pub vertical_padding: Option<i32>,
    pub horizontal_padding: Option<i32>,
    pub dont_focus: Option<bool>,
    /// A positive initial width ratio relative to the display width, or
    /// `"complement_focused"` to fill the width left by the focused window.
    /// Fixed ratios above 1.0 create an oversized, horizontally scrollable window.
    /// Overrides the default column width when the window is first managed.
    pub width: Option<InitialWindowWidth>,
    /// Grid placement for floating windows: "cols:rows:x:y:w:h".
    /// Divides the display into a grid and positions the window at the given cell/span.
    pub grid: Option<String>,
    /// Per-window override for the active window border corner radius.
    pub border_radius: Option<f64>,
    /// Keyboard shortcuts that should be passed through to this app instead of
    /// being intercepted by paneru. Uses the same `"modifier+modifier-key"`
    /// format as `[bindings]` (e.g. `"ctrl+alt-h"`).
    #[serde(default)]
    bindings_passthrough: Vec<String>,
    /// Resolved `(keycode, modifiers)` pairs from `bindings_passthrough`.
    #[serde(skip)]
    parsed_passthrough: Vec<(u8, Modifiers)>,
}

impl WindowParams {
    #![allow(unused)]
    pub fn new(title: &str, bundle_id: Option<String>) -> Self {
        Self {
            title: Regex::new(title).unwrap(),
            bundle_id,
            role: None,
            subrole: None,
            floating: None,
            manage: None,
            index: None,
            desktop: None,
            vertical_padding: None,
            horizontal_padding: None,
            dont_focus: None,
            width: None,
            grid: None,
            border_radius: None,
            bindings_passthrough: Vec::new(),
            parsed_passthrough: Vec::new(),
        }
    }

    /// Returns the resolved passthrough keybindings for this window rule.
    pub fn passthrough_keys(&self) -> &[(u8, Modifiers)] {
        &self.parsed_passthrough
    }

    /// Parses the grid string into `(x_ratio, y_ratio, w_ratio, h_ratio)`, all 0.0–1.0.
    pub fn grid_ratios(&self) -> Option<(f64, f64, f64, f64)> {
        let grid = self.grid.as_ref()?;
        let parts: Vec<f64> = grid.split(':').filter_map(|s| s.parse().ok()).collect();
        if parts.len() != 6 {
            return None;
        }
        let (cols, rows) = (parts[0], parts[1]);
        if cols <= 0.0 || rows <= 0.0 {
            return None;
        }
        Some((
            parts[2] / cols,
            parts[3] / rows,
            parts[4] / cols,
            parts[5] / rows,
        ))
    }
}

/// Deserializes a regular expression from a string for window titles.
fn deserialize_title<'de, D>(deserializer: D) -> std::result::Result<Regex, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Regex::new(&s).map_err(de::Error::custom)
}

fn deserialize_modifier<'de, D>(deserializer: D) -> std::result::Result<Option<Modifiers>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(s) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    parse_modifiers(&s)
        .map(Some)
        .map_err(|e: Error| serde::de::Error::custom(e.to_string()))
}

#[cfg(test)]
#[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)]
pub(crate) fn serialize_modifier<S: serde::Serializer>(
    val: &Option<Modifiers>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_some(&val.as_ref().map(Modifiers::bits))
}

#[cfg(feature = "lua")]
pub(crate) fn format_modifiers(modifiers: Modifiers) -> String {
    let mut rem = modifiers;
    let mut parts = Vec::new();
    for (mask, name) in [
        (Modifiers::ALT, "alt"),
        (Modifiers::LALT, "lalt"),
        (Modifiers::RALT, "ralt"),
        (Modifiers::SHIFT, "shift"),
        (Modifiers::LSHIFT, "lshift"),
        (Modifiers::RSHIFT, "rshift"),
        (Modifiers::CMD, "cmd"),
        (Modifiers::LCMD, "lcmd"),
        (Modifiers::RCMD, "rcmd"),
        (Modifiers::CTRL, "ctrl"),
        (Modifiers::LCTRL, "lctrl"),
        (Modifiers::RCTRL, "rctrl"),
        (Modifiers::FN, "fn"),
    ] {
        if rem.contains(mask) {
            parts.push(name);
            rem.remove(mask);
        }
    }
    parts.join(" + ")
}

/// Builds a [`Config`] from the Lua table passed to `paneru.setup{...}`,
/// reusing the same serde `Deserialize` that parses the TOML file. Keybindings
/// are not read here — they go through the Lua keybind pipeline via
/// `paneru.bind` — so any `bindings` field is cleared.
///
/// # Errors
///
/// Returns an error if `value` is not a table or fails to deserialize.
#[cfg(feature = "lua")]
pub(crate) fn config_from_lua(lua: &mlua::Lua, value: mlua::Value) -> mlua::Result<Config> {
    use mlua::LuaSerdeExt;

    if !value.is_table() {
        return Err(mlua::Error::RuntimeError(
            "paneru.setup: expected a table".to_string(),
        ));
    }

    let mut inner: InnerConfig = lua.from_value(value)?;
    inner.bindings.clear();

    // Resolve window passthrough chords into keycodes, mirroring the TOML
    // second pass. `parsed_passthrough` is `#[serde(skip)]`, so it starts empty.
    let needs_keys = inner.windows.as_ref().is_some_and(|windows| {
        windows
            .values()
            .any(|params| !params.bindings_passthrough.is_empty())
    });
    if needs_keys {
        // The primed keymap, not a fresh one: this runs on the Lua worker, and
        // generating it goes through Carbon/TIS. See [`prime_virtual_keymap`].
        let virtual_keys = virtual_keymap();
        if let Some(windows) = &mut inner.windows {
            for params in windows.values_mut() {
                for chord in &params.bindings_passthrough {
                    match resolve_keybinding_str(chord, virtual_keys) {
                        Ok(pair) => params.parsed_passthrough.push(pair),
                        Err(err) => error!("paneru.setup passthrough: {err}"),
                    }
                }
            }
        }
    }

    Ok(Config {
        inner: Arc::new(ArcSwap::from_pointee(inner)),
    })
}

/// Resolves a keybinding chord string like `"ctrl+alt-h"` into a `(keycode, Modifiers)`
/// pair, generating the layout-aware virtual keymap on demand.
///
/// This is the entry point used by the Lua runtime's `paneru.bind`, so scripted
/// keybinds accept the exact same chord syntax as the TOML `[bindings]` table.
#[cfg(feature = "lua")]
pub(crate) fn resolve_chord(input: &str) -> Result<(u8, Modifiers)> {
    // Fast path: avoids the virtual keymap for common chords, keeping this
    // testable headlessly.
    if let Ok(resolved) = resolve_keybinding_str(input, &[]) {
        return Ok(resolved);
    }
    resolve_keybinding_str(input, virtual_keymap())
}

/// The layout-aware virtual keymap, computed once.
///
/// `generate_virtual_keymap` goes through Carbon/TIS, which is main-thread/
/// GUI-session sensitive, but `paneru.bind` runs on the Lua worker thread. So
/// the daemon primes this from the main thread at startup; the worker only
/// ever reads what was left behind.
#[cfg(feature = "lua")]
static VIRTUAL_KEYMAP: std::sync::OnceLock<Vec<(String, u8)>> = std::sync::OnceLock::new();

/// Computes the virtual keymap now, on the calling thread. Call once from the
/// main thread before anything can reach [`resolve_chord`].
#[cfg(feature = "lua")]
pub(crate) fn prime_virtual_keymap() {
    let _ = VIRTUAL_KEYMAP.set(generate_virtual_keymap());
}

/// The primed keymap. Falls back to computing it in place if priming never
/// happened (harmless in unit tests, rare elsewhere).
#[cfg(feature = "lua")]
fn virtual_keymap() -> &'static [(String, u8)] {
    VIRTUAL_KEYMAP.get_or_init(keymap_for_config_parsing)
}

#[cfg(not(test))]
fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    generate_virtual_keymap()
}

#[cfg(test)]
fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    test_virtual_keymap()
}

/// Resolves a keybinding string like `"ctrl+alt-h"` into a `(keycode, Modifiers)` pair.
fn resolve_keybinding_str(input: &str, virtual_keys: &[(String, u8)]) -> Result<(u8, Modifiers)> {
    let mut parts: Vec<&str> = input.split('-').map(str::trim).collect();
    let key = parts
        .pop()
        .ok_or_else(|| Error::InvalidConfig("Empty keybinding string".to_string()))?;

    let modifiers = match parts.pop() {
        Some(mods) => parse_modifiers(mods)?,
        None => Modifiers::empty(),
    };

    if !parts.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "Too many dashes in keybinding: {input:?}"
        )));
    }

    let code = keycode_for_key_name(key, virtual_keys).ok_or_else(|| {
        Error::InvalidConfig(format!("Unknown key '{key}' in keybinding: {input:?}"))
    })?;

    Ok((code, modifiers))
}

fn keycode_for_key_name(key: &str, virtual_keys: &[(String, u8)]) -> Option<u8> {
    // A keypad key yields to the US position of the same name. On AZERTY only
    // the keypad types digits, and "1" must still bind the top-row key.
    let typed_by = |keypad: bool| {
        virtual_keys
            .iter()
            .find(|(k, c)| k == key && is_keypad(*c) == keypad)
            .map(|(_, c)| *c)
    };
    typed_by(false)
        .or_else(|| virtual_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
        .or_else(|| typed_by(true))
        .or_else(|| literal_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
}

fn is_keypad(code: u8) -> bool {
    virtual_keycode().any(|(name, c)| *c == code && name.starts_with("keypad"))
}

/// Parses a string containing modifier names (e.g., "alt", "shift", "cmd", "ctrl") separated by "+", and returns their combined bitmask.
///
/// # Arguments
///
/// * `input` - The string containing modifier names (e.g., "ctrl+alt").
///
/// # Returns
///
/// `Ok(Modifiers)` with the combined modifier bitmask if parsing is successful, otherwise `Err(String)` with an error message for an invalid modifier.
fn parse_modifiers(input: &str) -> Result<Modifiers> {
    let mut out = Modifiers::empty();

    let modifiers = input.split('+').map(str::trim).collect::<Vec<_>>();
    for modifier in &modifiers {
        out |= match *modifier {
            "alt" => Modifiers::ALT,
            "lalt" => Modifiers::LALT,
            "ralt" => Modifiers::RALT,
            "shift" => Modifiers::SHIFT,
            "lshift" => Modifiers::LSHIFT,
            "rshift" => Modifiers::RSHIFT,
            "cmd" => Modifiers::CMD,
            "lcmd" => Modifiers::LCMD,
            "rcmd" => Modifiers::RCMD,
            "ctrl" => Modifiers::CTRL,
            "lctrl" => Modifiers::LCTRL,
            "rctrl" => Modifiers::RCTRL,
            "fn" => Modifiers::FN,
            _ => {
                return Err(Error::InvalidConfig(format!(
                    "{}: Invalid modifier: {modifier}",
                    function_name!()
                )));
            }
        }
    }
    Ok(out)
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// Returns a reference to the currently selected keyboard layout input source that is ASCII-capable.
    ///
    /// # Returns
    ///
    /// A raw pointer to the `TISInputSourceRef` (a `c_void` pointer) if successful, otherwise `null_mut()`.
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;

    /// Retrieves a specified property of an input source.
    ///
    /// # Arguments
    ///
    /// * `keyboard` - The raw pointer to the `TISInputSourceRef`.
    /// * `property` - The `CFStringRef` representing the property to retrieve (e.g., `kTISPropertyUnicodeKeyLayoutData`).
    ///
    /// # Returns
    ///
    /// A raw pointer to `CFData` containing the property value.
    fn TISGetInputSourceProperty(keyboard: *const c_void, property: CFStringRef) -> *mut CFData;

    /// Translates a virtual key code to a Unicode string according to the specified keyboard layout.
    ///
    /// # Arguments
    ///
    /// * `keyLayoutPtr` - A pointer to the keyboard layout data.
    /// * `virtualKeyCode` - The virtual key code to translate.
    /// * `keyAction` - The key action (e.g., `UCKeyAction::Down`).
    /// * `modifierKeyState` - The state of the modifier keys (e.g., `kUCKeyModifierAlphaLockBit`).
    /// * `keyboardType` - The type of keyboard, typically obtained from `LMGetKbdType()`.
    /// * `keyTranslateOptions` - Options for the translation process.
    /// * `deadKeyState` - A mutable reference to a `u32` representing the dead key state.
    /// * `maxStringLength` - The maximum length of the output Unicode string buffer.
    /// * `actualStringLength` - A mutable reference to an `isize` to store the actual length of the output Unicode string.
    /// * `unicodeString` - A mutable pointer to the buffer to store the resulting Unicode string.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    fn UCKeyTranslate(
        keyLayoutPtr: *mut u8,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: &mut u32,
        maxStringLength: usize,
        actualStringLength: &mut isize,
        unicodeString: *mut u16,
    ) -> OSStatus;

    /// Returns the keyboard type for the system.
    ///
    /// # Returns
    ///
    /// A `u8` representing the keyboard type.
    fn LMGetKbdType() -> u8;

    /// A constant `CFStringRef` representing the property key for Unicode keyboard layout data.
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;

}

/// Returns an iterator over static tuples of virtual key names and their corresponding keycodes.
/// These keycodes identify physical keys on an ANSI-standard US keyboard layout.
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
fn virtual_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /*
     *  Summary:
     *    Virtual keycodes
     *
     *  Discussion:
     *    These constants are the virtual keycodes defined originally in
     *    Inside Mac Volume V, pg. V-191. They identify physical keys on a
     *    keyboard. Those constants with "ANSI" in the name are labeled
     *    according to the key position on an ANSI-standard US keyboard.
     *    For example, kVK_ANSI_A indicates the virtual keycode for the key
     *    with the letter 'A' in the US keyboard layout. Other keyboard
     *    layouts may have the 'A' key label on a different physical key;
     *    in this case, pressing 'A' will generate a different virtual
     *    keycode.
     */
    static VIRTUAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("a", 0x00),
            ("s", 0x01),
            ("d", 0x02),
            ("f", 0x03),
            ("h", 0x04),
            ("g", 0x05),
            ("z", 0x06),
            ("x", 0x07),
            ("c", 0x08),
            ("v", 0x09),
            ("section", 0x0a), // iso keyboards only.
            ("b", 0x0b),
            ("q", 0x0c),
            ("w", 0x0d),
            ("e", 0x0e),
            ("r", 0x0f),
            ("y", 0x10),
            ("t", 0x11),
            ("1", 0x12),
            ("2", 0x13),
            ("3", 0x14),
            ("4", 0x15),
            ("6", 0x16),
            ("5", 0x17),
            ("equal", 0x18),
            ("9", 0x19),
            ("7", 0x1a),
            ("minus", 0x1b),
            ("8", 0x1c),
            ("0", 0x1d),
            ("rightbracket", 0x1e),
            ("o", 0x1f),
            ("u", 0x20),
            ("leftbracket", 0x21),
            ("i", 0x22),
            ("p", 0x23),
            ("l", 0x25),
            ("j", 0x26),
            ("quote", 0x27),
            ("k", 0x28),
            ("semicolon", 0x29),
            ("backslash", 0x2a),
            ("comma", 0x2b),
            ("slash", 0x2c),
            ("n", 0x2d),
            ("m", 0x2e),
            ("period", 0x2f),
            ("grave", 0x32),
            ("keypaddecimal", 0x41),
            ("keypadmultiply", 0x43),
            ("keypadplus", 0x45),
            ("keypadclear", 0x47),
            ("keypaddivide", 0x4b),
            ("keypadenter", 0x4c),
            ("keypadminus", 0x4e),
            ("keypadequals", 0x51),
            ("keypad0", 0x52),
            ("keypad1", 0x53),
            ("keypad2", 0x54),
            ("keypad3", 0x55),
            ("keypad4", 0x56),
            ("keypad5", 0x57),
            ("keypad6", 0x58),
            ("keypad7", 0x59),
            ("keypad8", 0x5b),
            ("keypad9", 0x5c),
        ]
    });
    VIRTUAL_KEYCODE.iter()
}

/// Returns an iterator over static tuples of literal key names and their corresponding keycodes.
/// These keycodes are for keys that are independent of the keyboard layout (e.g., Return, Tab, Space).
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
fn literal_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /* keycodes for keys that are independent of keyboard layout*/
    static LITERAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("return", 0x24),
            ("tab", 0x30),
            ("space", 0x31),
            ("delete", 0x33),
            ("escape", 0x35),
            ("command", 0x37),
            ("shift", 0x38),
            ("capslock", 0x39),
            ("option", 0x3a),
            ("control", 0x3b),
            ("rightcommand", 0x36),
            ("rightshift", 0x3c),
            ("rightoption", 0x3d),
            ("rightcontrol", 0x3e),
            ("function", 0x3f),
            ("f17", 0x40),
            ("volumeup", 0x48),
            ("volumedown", 0x49),
            ("mute", 0x4a),
            ("f18", 0x4f),
            ("f19", 0x50),
            ("f20", 0x5a),
            ("f5", 0x60),
            ("f6", 0x61),
            ("f7", 0x62),
            ("f3", 0x63),
            ("f8", 0x64),
            ("f9", 0x65),
            ("f11", 0x67),
            ("f13", 0x69),
            ("f16", 0x6a),
            ("f14", 0x6b),
            ("f10", 0x6d),
            ("contextualmenu", 0x6e),
            ("f12", 0x6f),
            ("f15", 0x71),
            ("help", 0x72),
            ("home", 0x73),
            ("pageup", 0x74),
            ("forwarddelete", 0x75),
            ("f4", 0x76),
            ("end", 0x77),
            ("f2", 0x78),
            ("pagedown", 0x79),
            ("f1", 0x7a),
            ("leftarrow", 0x7b),
            ("rightarrow", 0x7c),
            ("downarrow", 0x7d),
            ("uparrow", 0x7e),
        ]
    });
    LITERAL_KEYCODE.iter()
}

/// Represents the action of a key, used in `UCKeyTranslate`.
enum UCKeyAction {
    /// The key is going down.
    Down = 0, // key is going down
              /*
              Up = 1,      // key is going up
              AutoKey = 2, // auto-key down
              Display = 3, // get information for key display (as in Key Caps)
              */
}

/// Generates a vector of (`key_name`, keycode) tuples for virtual keys based on the current ASCII-capable keyboard layout.
/// This involves using macOS Carbon API functions to translate virtual keycodes to Unicode characters.
///
/// # Returns
///
/// A `Vec<(String, u8)>` containing the translated key names and their keycodes. Returns an empty vector if an error occurs during keyboard layout fetching.
fn generate_virtual_keymap() -> Vec<(String, u8)> {
    // HIToolbox aborts the process when two threads call TIS at once, as
    // parallel tests do.
    static TIS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = TIS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let keyboard = AXUIWrapper::from_retained(unsafe {
        TISCopyCurrentASCIICapableKeyboardLayoutInputSource()
    })
    .ok();
    let keyboard_layout = keyboard
        .and_then(|keyboard| {
            NonNull::new(unsafe {
                TISGetInputSourceProperty(
                    keyboard.as_ptr::<c_void>(),
                    kTISPropertyUnicodeKeyLayoutData,
                )
            })
        })
        .and_then(|uchr| NonNull::new(unsafe { CFData::byte_ptr(uchr.as_ref()).cast_mut() }));
    let Some(keyboard_layout) = keyboard_layout else {
        error!(
            "{}: problem fetching current virtual keyboard layout.",
            function_name!()
        );
        return vec![];
    };

    let mut state = 0u32;
    let mut chars = vec![0u16; 256];
    let mut got: isize = 0;
    virtual_keycode()
        .filter_map(|(_, keycode)| {
            unsafe {
                UCKeyTranslate(
                    keyboard_layout.as_ptr(),
                    (*keycode).into(),
                    UCKeyAction::Down as u16,
                    0,
                    LMGetKbdType().into(),
                    1,
                    &mut state,
                    chars.len(),
                    &mut got,
                    chars.as_mut_ptr(),
                )
            }
            .to_result(function_name!())
            .ok()
            .map(|()| {
                let name = unsafe { CFString::with_characters(None, chars.as_ptr(), got) }
                    .map(|chars| chars.to_string());
                name.zip(Some(*keycode))
            })
        })
        .flatten()
        .collect()
}

#[test]
fn test_keymaps_built_on_several_threads_at_once_do_not_abort() {
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..5 {
                    generate_virtual_keymap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("building a keymap");
    }
}

#[cfg(test)]
fn test_virtual_keymap() -> Vec<(String, u8)> {
    virtual_keycode()
        .map(|(key, code)| ((*key).to_string(), *code))
        .collect()
}

#[test]
#[allow(clippy::float_cmp)]
#[allow(clippy::too_many_lines)]
fn test_config_parsing() {
    let input = r#"
[options]
focus_follows_mouse = true

[bindings]
quit = "ctrl+alt-q"
window_manage = "ctrl+alt-t"
window_stack = ["ctrl-s", "alt-s"]
window_shrink = "alt-d"
window_snap = "fn-x"

[windows]

[windows.pip]
title = "picture.*picture"
bundle_id = "com.something.apple"
floating = true
index = 1
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };

    assert_eq!(config.inner().options.focus_follows_mouse, Some(true));

    // Modifiers: alt = 1<<0, ctrl = 1<<3.
    let keycode = find_key('q');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT | Modifiers::CTRL),
        Some(Command::Quit)
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT | Modifiers::LCTRL),
        Some(Command::Quit)
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT | Modifiers::RCTRL),
        Some(Command::Quit)
    ));

    let keycode = find_key('t');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT | Modifiers::CTRL),
        Some(Command::Window(Operation::Manage))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT | Modifiers::LCTRL),
        Some(Command::Window(Operation::Manage))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT | Modifiers::RCTRL),
        Some(Command::Window(Operation::Manage))
    ));

    let keycode = find_key('s');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CTRL),
        Some(Command::Window(Operation::Stack(true)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LCTRL),
        Some(Command::Window(Operation::Stack(true)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RCTRL),
        Some(Command::Window(Operation::Stack(true)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Stack(true)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT),
        Some(Command::Window(Operation::Stack(true)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT),
        Some(Command::Window(Operation::Stack(true)))
    ));

    let keycode = find_key('d');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    let props =
        config.find_window_properties("picture in picture", "com.something.apple", None, None);
    assert_eq!(props[0].floating, Some(true));
    assert_eq!(props[0].index, Some(1));

    let keycode = find_key('x');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::FN),
        Some(Command::Window(Operation::Snap))
    ));

    let defaults = Config::default();
    assert_eq!(defaults.swipe_sensitivity(), 1.75);
    assert_eq!(defaults.swipe_deceleration(), 8.0);

    let fastest = Config::try_from("[swipe]\nsensitivity = 2.0\ndeceleration = 10.0\n").unwrap();
    assert_eq!(fastest.swipe_sensitivity(), 10.0);
    assert_eq!(fastest.swipe_deceleration(), 20.0);
}

#[test]
fn test_config_parsing_absolute_virtual_workspace_bindings() {
    let input = r#"
[options]

[bindings]
window_virtualnum_3 = "cmd + alt - 3"
window_virtualsendnum_3 = "cmd + alt + shift - 3"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };
    let keycode = find_key('3');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT),
        Some(Command::Window(Operation::VirtualNumber(2)))
    ));
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT | Modifiers::SHIFT),
        Some(Command::Window(Operation::VirtualMoveNumber(
            2,
            MoveFocus::Stay
        )))
    ));
}

#[test]
fn test_overview_binding() {
    let config = Config::try_from("[bindings]\noverview = \"alt - o\"\n").expect("parses");
    let keycode = virtual_keycode()
        .find_map(|(s, v)| (*s == "o").then_some(*v))
        .unwrap();
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT),
        Some(Command::Overview)
    ));
}

#[test]
fn test_parse_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "resize"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "grow"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
}

#[test]
fn test_parse_vertical_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "vertical"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "grow"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(parse_command(&["window", "vertical", "wider"]).is_err());
}

#[test]
fn test_parse_step_resize_commands() {
    let parse = |key: &str| parse_command(&key.split('_').collect::<Vec<_>>()).unwrap();
    assert!(matches!(
        parse("window_step"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_step_grow"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_step_shrink"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse("window_vertical_step"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_vertical_step_grow"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_vertical_step_shrink"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Shrink))
    ));
    assert!(parse_command(&["window", "step", "wider"]).is_err());
}

#[test]
fn test_window_resize_step_falls_back_to_five_points() {
    let step = |options: &str| {
        Config::try_from(format!("[options]\n{options}\n[bindings]\n").as_str())
            .unwrap()
            .window_resize_step()
    };
    assert!((step("") - 0.05).abs() < f64::EPSILON);
    assert!((step("window_resize_step = 0.1") - 0.1).abs() < f64::EPSILON);
    assert!((step("window_resize_step = 1.0") - 1.0).abs() < f64::EPSILON);
    for invalid in ["0.0", "-0.1", "1.5"] {
        assert!(
            (step(&format!("window_resize_step = {invalid}")) - 0.05).abs() < f64::EPSILON,
            "window_resize_step = {invalid} must fall back to the default"
        );
    }
}

#[test]
fn test_parse_restart_command() {
    assert!(matches!(
        parse_command(&["restart"]).unwrap(),
        Command::Restart
    ));
}

#[test]
fn test_parse_absolute_virtual_workspace_commands() {
    assert!(matches!(
        parse_command(&["window", "virtualnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualNumber(2))
    ));
    assert!(parse_command(&["workspace", "virtual", "3"]).is_err());
    assert!(matches!(
        parse_command(&["window", "virtualmove", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsend", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualmovenum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsendnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualadd"]).unwrap(),
        Command::Window(Operation::VirtualAdd)
    ));
}

#[test]
fn test_default_workspaces() {
    let base = "[options]\n[bindings]\n";
    let config = Config::try_from(base).unwrap();
    assert_eq!(config.default_workspaces(), 1);

    let config = Config::try_from(&*format!("default_workspaces = 4\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 4);

    // Zero is clamped up to 1 (the physical space always exists).
    let config = Config::try_from(&*format!("default_workspaces = 0\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 1);
}

#[test]
#[allow(clippy::float_cmp)]
fn test_grid_ratios() {
    use regex::Regex;

    let make = |grid: Option<&str>| WindowParams {
        title: Regex::new(".*").unwrap(),
        bundle_id: None,
        role: None,
        subrole: None,
        floating: None,
        manage: None,
        index: None,
        desktop: None,
        vertical_padding: None,
        horizontal_padding: None,
        dont_focus: None,
        width: None,
        grid: grid.map(Into::into),
        border_radius: None,
        bindings_passthrough: vec![],
        parsed_passthrough: vec![],
    };

    // Standard 2x2 grid, cell (1,1), span 1x1 → bottom-right quarter.
    assert_eq!(
        make(Some("2:2:1:1:1:1")).grid_ratios(),
        Some((0.5, 0.5, 0.5, 0.5))
    );

    // 3x3 grid, cell (0,0), span 2x1 → top-left, 2/3 width, 1/3 height.
    assert_eq!(
        make(Some("3:3:0:0:2:1")).grid_ratios(),
        Some((0.0, 0.0, 2.0 / 3.0, 1.0 / 3.0))
    );

    // Full screen: 1x1 grid, cell (0,0), span 1x1.
    assert_eq!(
        make(Some("1:1:0:0:1:1")).grid_ratios(),
        Some((0.0, 0.0, 1.0, 1.0))
    );

    // Invalid: too few parts.
    assert_eq!(make(Some("2:2:1:1")).grid_ratios(), None);

    // Invalid: zero columns.
    assert_eq!(make(Some("0:2:0:0:1:1")).grid_ratios(), None);

    // No grid set.
    assert_eq!(make(None).grid_ratios(), None);
}

#[test]
fn test_parse_hex_color_valid() {
    assert_eq!(
        parse_hex_color("#89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("#000000"), (0.0, 0.0, 0.0));
    assert_eq!(parse_hex_color("#FFFFFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_no_hash() {
    assert_eq!(
        parse_hex_color("89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_invalid_length() {
    // Short strings fall back to white.
    assert_eq!(parse_hex_color("#FFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color(""), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF"), (1.0, 1.0, 1.0));
}

#[test]
fn test_parse_hex_color_malformed_hex() {
    // Non-hex digits fall back to 255 per channel.
    assert_eq!(parse_hex_color("ZZZZZZ"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("GG0000"), (1.0, 0.0, 0.0));
    assert_eq!(parse_hex_color("#€€"), (1.0, 1.0, 1.0));
}

#[test]
fn test_border_color_night_fallback() {
    const RED: (f64, f64, f64) = (1.0, 0.0, 0.0);
    const GREEN: (f64, f64, f64) = (0.0, 1.0, 0.0);
    const BLUE: (f64, f64, f64) = (0.0, 0.0, 1.0);
    const WHITE: (f64, f64, f64) = (1.0, 1.0, 1.0);
    let cases = [
        ("color = '#FF0000'\ncolor_night = '#00FF00'", "", RED, GREEN),
        ("color = '#FF0000'", "border_color = '#0000FF'", RED, RED),
        (
            "color_night = '#00FF00'",
            "border_color = '#0000FF'",
            BLUE,
            GREEN,
        ),
        ("color_night = '#00FF00'", "", WHITE, GREEN),
        ("", "border_color = '#0000FF'", BLUE, BLUE),
        ("", "", WHITE, WHITE),
    ];
    for (border, legacy, light, dark) in cases {
        let config = Config::try_from(&*format!(
            "[options]\n{legacy}\n[bindings]\n[decorations.active.border]\n{border}"
        ))
        .unwrap();
        assert_eq!(
            config.border_color(false),
            light,
            "light: {border} {legacy}"
        );
        assert_eq!(config.border_color(true), dark, "dark: {border} {legacy}");
    }
}

#[test]
#[allow(clippy::float_cmp)]
fn test_config_defaults() {
    let config = Config::default();
    assert_eq!(config.dim_inactive_opacity(), 0.0);
    assert_eq!(config.dim_inactive_color(), (0.0, 0.0, 0.0));
    assert!(!config.border_active_window());
    assert_eq!(config.border_color(false), (1.0, 1.0, 1.0));
    assert_eq!(config.border_color(true), (1.0, 1.0, 1.0));
    assert_eq!(config.border_opacity(), 1.0);
    assert_eq!(config.border_width(), 2.0);
    // Automatic radius detection is only enabled on macOS 26; other
    // releases use the fixed-radius fallback.
    let expected_radius = if macos_major_version() == 26 {
        BorderRadiusOption::Auto
    } else {
        BorderRadiusOption::Value(10.0)
    };
    assert_eq!(config.border_radius(), expected_radius);
    assert_eq!(config.menubar_height(), None);
    assert!(config.menubar_enabled());
}

#[test]
fn test_menubar_enabled_is_independent_of_workspace_indicator() {
    for menu_options in [
        "",
        "[decorations.menu]\n",
        "[decorations.menu]\nenabled = true",
    ] {
        let config = Config::try_from(
            format!(
                "[options]\n[bindings]\n[decorations]\nworkspace_menu_status = false\n{menu_options}"
            )
            .as_str(),
        )
        .expect("config should parse");
        assert!(config.menubar_enabled());
        assert!(!config.workspace_menu_status());
    }

    let config = Config::try_from("[options]\n[bindings]\n[decorations.menu]\nenabled = false")
        .expect("config should parse");
    assert!(!config.menubar_enabled());
    assert!(config.workspace_menu_status());
}

#[test]
fn test_first_launch_creates_parseable_config_without_overwriting_it() {
    let unique = format!(
        "paneru-first-launch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let directory = std::env::temp_dir().join(unique);
    let path = directory.join("paneru.toml");

    assert!(create_configuration_file_at(&path).unwrap());
    Config::new(&path).expect("generated configuration should parse");

    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&path, custom).unwrap();
    assert!(!create_configuration_file_at(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(test)]
const STARTUP_LOOKUP_CHILD: &str = "PANERU_TEST_STARTUP_LOOKUP_CHILD";

/// Child half of [`startup_config_lookup`]. The guard keeps an
/// `--include-ignored` run from reading the real environment.
#[test]
#[ignore = "run by startup_config_lookup in a child process"]
fn startup_config_lookup_child() {
    if env::var_os(STARTUP_LOOKUP_CHILD).is_none() {
        return;
    }
    // Same order as `setup_bevy_app`.
    #[cfg(feature = "lua")]
    ensure_lua_file().unwrap();
    let found = CONFIGURATION_FILE
        .as_deref()
        .map(|path| path.display().to_string());
    println!("{STARTUP_LOOKUP_CHILD}={}", found.unwrap_or_default());
}

/// Resolves the startup configuration in a child test process whose `HOME`,
/// XDG directories, and `$PANERU_CONFIG` all point into `root`. The lookup
/// reads process-wide state (the environment and a `LazyLock`), so it cannot
/// run in this shared test process.
#[cfg(test)]
fn startup_config_lookup(root: &Path, explicit: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new(env::current_exe().unwrap())
        .args([
            "config::startup_config_lookup_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(root)
        .env(STARTUP_LOOKUP_CHILD, "1")
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .env("XDG_CONFIG_DIRS", root.join("xdg-dirs"))
        .env("PANERU_CONFIG", explicit)
        .env_remove("PANERU_LUA")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child lookup failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let found = stdout
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{STARTUP_LOOKUP_CHILD}=")))
        .unwrap_or_else(|| panic!("child lookup did not run:\n{stdout}"));
    (!found.is_empty()).then(|| PathBuf::from(found))
}

#[cfg(test)]
fn scratch_config_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "paneru-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(root.join("home")).unwrap();
    root
}

#[test]
fn test_explicit_config_path_wins_over_a_config_in_home() {
    let root = scratch_config_root("explicit-over-home");
    let standalone = root.join("home").join(".paneru.toml");
    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&standalone, custom).unwrap();
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, &explicit),
        Some(explicit.clone())
    );
    assert_eq!(
        std::fs::read_to_string(&explicit).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert_eq!(std::fs::read_to_string(&standalone).unwrap(), custom);

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_missing_explicit_config_is_created_at_that_path() {
    let root = scratch_config_root("explicit-missing");
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, &explicit),
        Some(explicit.clone())
    );
    assert_eq!(
        std::fs::read_to_string(&explicit).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert!(
        !root.join("xdg").exists(),
        "nothing should be created in the XDG configuration directory"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_bare_relative_explicit_config_is_created_in_working_directory() {
    let root = scratch_config_root("explicit-bare-relative");
    let explicit = Path::new("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, explicit),
        Some(explicit.to_path_buf())
    );
    assert_eq!(
        std::fs::read_to_string(root.join(explicit)).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert!(
        !root.join("xdg").exists(),
        "nothing should be created in the XDG configuration directory"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_empty_explicit_config_falls_back_to_standard_locations() {
    let root = scratch_config_root("explicit-empty");
    let standalone = root.join("home").join(".paneru.toml");
    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&standalone, custom).unwrap();

    assert_eq!(
        startup_config_lookup(&root, Path::new("")),
        Some(standalone.clone())
    );
    assert_eq!(std::fs::read_to_string(&standalone).unwrap(), custom);

    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(feature = "lua")]
#[test]
fn test_existing_lua_script_takes_precedence_over_missing_explicit_config() {
    let root = scratch_config_root("explicit-under-lua");
    let lua_dir = root.join("xdg").join("paneru");
    create_dir_all(&lua_dir).unwrap();
    std::fs::write(lua_dir.join("init.lua"), "-- custom lua\n").unwrap();
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(startup_config_lookup(&root, &explicit), None);
    assert!(
        !explicit.exists(),
        "explicit TOML must not be created when an init.lua already exists"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn defaults_config_matches_the_generated_stub() {
    let stub = InnerConfig::new(DEFAULT_CONFIGURATION).expect("the stub should parse");
    let defaults = Config::defaults().expect("defaults should always build");
    assert_eq!(
        format!("{stub:?}"),
        format!("{:?}", defaults.inner.load()),
        "a missing TOML should behave exactly like the generated stub"
    );
}

#[test]
fn test_window_rules_manage() {
    let input = r#"
[options]

[bindings]

[windows.btt_main]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "BetterTouchTool"
manage = true

[windows.btt_floating]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "Screenshot.*"
floating = true
"#;
    let config = Config::try_from(input).expect("config should parse");

    // Main window should match the manage rule.
    let props = config.find_window_properties(
        "BetterTouchTool",
        "com.hegenberg.BetterTouchTool",
        None,
        None,
    );
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].manage, Some(true));

    // Screenshot window matches the floating rule.
    let props =
        config.find_window_properties("Screenshot 1", "com.hegenberg.BetterTouchTool", None, None);
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].floating, Some(true));
}

#[test]
fn test_window_rules_match_role_and_subrole() {
    let input = r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true

[windows.sheets]
title = ".*"
role = "AXSheet"
index = 3

[windows.app_standard]
bundle_id = "com.example.app"
title = ".*"
role = "AXWindow"
subrole = "AXStandardWindow"
width = 0.5

[windows.plain]
bundle_id = "com.example.plain"
title = ".*"
dont_focus = true
"#;
    let config = Config::try_from(input).expect("config should parse");
    let matched = |title, bundle_id, role, subrole| {
        let mut names = config
            .find_window_properties(title, bundle_id, role, subrole)
            .iter()
            .map(|params| {
                if params.floating == Some(true) {
                    "dialogs"
                } else if params.index == Some(3) {
                    "sheets"
                } else if matches!(params.width, Some(InitialWindowWidth::Ratio(0.5))) {
                    "app_standard"
                } else {
                    "plain"
                }
            })
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };

    // A subrole-only rule matches any app's dialog, and nothing else.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), Some("AXDialog")),
        vec!["dialogs"]
    );
    assert_eq!(
        matched(
            "Main",
            "com.other",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        Vec::<&str>::new()
    );
    // A rule's subrole never matches a window that reports none.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), None),
        Vec::<&str>::new()
    );

    // A role-only rule: the role must match.
    assert_eq!(
        matched("Sheet", "com.other", Some("AXSheet"), None),
        vec!["sheets"]
    );
    assert_eq!(
        matched("Sheet", "com.other", None, None),
        Vec::<&str>::new()
    );

    // Role and subrole together: both must match, alongside bundle_id.
    assert_eq!(
        matched(
            "Main",
            "com.example.app",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        vec!["app_standard"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.app",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs"],
        "app_standard's subrole excludes the app's dialog"
    );

    // A rule without role/subrole matches as before, whatever the window reports.
    assert_eq!(
        matched("Main", "com.example.plain", None, None),
        vec!["plain"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.plain",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs", "plain"]
    );
}

#[test]
fn test_restore_config_defaults() {
    let config = Config::try_from("[options]\n\n[bindings]\n").expect("config should parse");

    assert!(config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_secs(2));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_explicit_values() {
    let config = Config::try_from(
        r#"
[options]

[restore]
enabled = false
startup_grace_ms = 750
missing_windows = "ignore"

[bindings]
"#,
    )
    .expect("config should parse");

    assert!(!config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_millis(750));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_rejects_unsupported_missing_window_policy() {
    let err = Config::try_from(
        r#"
[options]

[restore]
missing_windows = "reserve"

[bindings]
"#,
    )
    .expect_err("unsupported restore missing-window policy should fail");

    assert!(err.to_string().contains("unknown variant"));
}

#[test]
fn test_static_virtual_key_names_can_be_bound() {
    let config = Config::try_from(
        r#"
[options]

[bindings]
window_grow = "alt - minus"
"#,
    )
    .unwrap();
    let minus_keycode = virtual_keycode()
        .find_map(|(key, code)| (*key == "minus").then_some(*code))
        .unwrap();

    assert!(matches!(
        config.find_keybind(minus_keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Grow)))
    ));
}

#[test]
fn test_digit_names_bind_the_top_row_when_only_the_keypad_types_digits() {
    // The characters French AZERTY types without Shift.
    let azerty = [
        (0x00, "q"),
        (0x06, "w"),
        (0x0c, "a"),
        (0x0d, "z"),
        (0x12, "&"),
        (0x13, "é"),
        (0x14, "\""),
        (0x15, "'"),
        (0x16, "§"),
        (0x17, "("),
        (0x19, "ç"),
        (0x1a, "è"),
        (0x1c, "!"),
        (0x1d, "à"),
        (0x43, "*"),
        (0x52, "0"),
        (0x53, "1"),
        (0x54, "2"),
        (0x55, "3"),
        (0x56, "4"),
        (0x57, "5"),
        (0x58, "6"),
        (0x59, "7"),
        (0x5b, "8"),
        (0x5c, "9"),
    ];
    let virtual_keys = test_virtual_keymap()
        .into_iter()
        .map(
            |(name, code)| match azerty.iter().find(|(c, _)| *c == code) {
                Some((_, character)) => ((*character).to_string(), code),
                None => (name, code),
            },
        )
        .collect::<Vec<_>>();
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys);

    for (digit, top_row) in [
        ("1", 0x12),
        ("2", 0x13),
        ("3", 0x14),
        ("4", 0x15),
        ("5", 0x17),
        ("6", 0x16),
        ("7", 0x1a),
        ("8", 0x1c),
        ("9", 0x19),
        ("0", 0x1d),
    ] {
        assert_eq!(
            keycode(digit),
            Some(top_row),
            "{digit} must bind the top-row key"
        );
    }
    assert_eq!(keycode("&"), Some(0x12));
    assert_eq!(
        keycode("a"),
        Some(0x0c),
        "a letter must bind the key that types it, not its US position"
    );
    assert_eq!(
        keycode("keypad1"),
        Some(0x53),
        "keypad names must still bind the keypad"
    );
    assert_eq!(
        keycode("*"),
        Some(0x43),
        "a character that only a keypad key types must still bind that key"
    );
}

#[test]
fn test_unknown_key_name_does_not_bind_the_a_key() {
    let input = r#"
[bindings]
window_focus_west = ["ctrl+alt-lefarrow", "ctrl+alt-h"]
window_focus_east = "ctrl+alt-rigtharrow"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("an unknown key name must not reject the whole file"),
        )),
    };
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys).unwrap();
    let chord = Modifiers::CTRL | Modifiers::ALT;

    assert_eq!(keycode("a"), 0);
    assert_eq!(
        config.find_keybind(keycode("a"), chord),
        None,
        "a mistyped key name must not bind the A key"
    );
    assert_eq!(
        config.find_keybind(keycode("h"), chord),
        Some(Command::Window(Operation::Focus(
            crate::commands::Direction::West
        ))),
        "the valid chords of the same command must still bind"
    );
}

#[test]
fn test_unknown_command_with_no_keys_is_rejected() {
    let virtual_keys = test_virtual_keymap();
    assert!(
        InnerConfig::parse_config_with_virtual_keys("[bindings]\nbogus_cmd = []\n", &virtual_keys)
            .is_err(),
        "an unknown command name must be rejected even with no keys"
    );
}

#[cfg(all(test, feature = "lua"))]
mod lua_setup_tests {
    use super::*;
    use mlua::Lua;

    /// Runs a `paneru.setup`-style table (as a Lua chunk that returns it) through
    /// the same `config_from_lua` path `paneru.setup` uses.
    fn config_from_source(source: &str) -> Config {
        let lua = Lua::new();
        let value: mlua::Value = lua.load(source).eval().expect("lua chunk should evaluate");
        config_from_lua(&lua, value).expect("config_from_lua should succeed")
    }

    #[test]
    fn setup_table_populates_accessors() {
        let config = config_from_source(
            r"return {
                default_workspaces = 3,
                options = {
                    sliver_width = 9,
                    focus_follows_mouse = false,
                    preset_stack_heights = { 0.3, 0.7 },
                },
                padding = { top = 10, bottom = 4 },
            }",
        );
        assert_eq!(config.default_workspaces(), 3);
        assert_eq!(config.sliver_width(), 9);
        assert!(!config.focus_follows_mouse());
        assert_eq!(config.preset_stack_heights(), vec![0.3, 0.7]);
        let (top, _right, bottom, _left) = config.edge_padding();
        assert_eq!((top, bottom), (10, 4));
    }

    #[test]
    fn missing_options_and_bindings_are_ok() {
        // Regression guard for the `#[serde(default)]` fix: a table that omits
        // `options` and `bindings` must still deserialize.
        let config = config_from_source(r"return { padding = { top = 4 } }");
        assert_eq!(config.default_workspaces(), 1);
        assert_eq!(config.edge_padding().0, 4);
    }

    #[test]
    fn window_rule_passthrough_is_resolved() {
        let config = config_from_source(
            r#"return {
                windows = { term = { title = "kitty", bindings_passthrough = { "ctrl+alt-h" } } },
            }"#,
        );
        let rules = config.find_window_properties("kitty", "", None, None);
        assert_eq!(rules.len(), 1);
        assert!(
            !rules[0].passthrough_keys().is_empty(),
            "passthrough chords should resolve to keycodes"
        );
    }

    #[test]
    fn window_rule_role_and_subrole_are_matched() {
        let config = config_from_source(
            r#"return {
                windows = {
                    dialogs = { title = ".*", subrole = "AXDialog", floating = true },
                    sheets = { title = ".*", role = "AXSheet", index = 2 },
                },
            }"#,
        );

        let rules = config.find_window_properties("Save", "", Some("AXWindow"), Some("AXDialog"));
        assert_eq!(rules.len(), 1, "only the subrole rule matches a dialog");
        assert_eq!(rules[0].floating, Some(true));

        let rules = config.find_window_properties("Sheet", "", Some("AXSheet"), None);
        assert_eq!(rules.len(), 1, "only the role rule matches a sheet");
        assert_eq!(rules[0].index, Some(2));

        assert!(
            config
                .find_window_properties("Main", "", Some("AXWindow"), Some("AXStandardWindow"))
                .is_empty(),
            "neither rule matches a standard window"
        );
    }

    #[test]
    fn non_table_argument_is_rejected() {
        let lua = Lua::new();
        assert!(config_from_lua(&lua, mlua::Value::Integer(3)).is_err());
    }

    #[test]
    fn setup_table_populates_ffm_disable_modifier_and_rubber_band() {
        let config = config_from_source(
            r#"return {
                options = { ffm_disable_modifier = "fn + lalt" },
                swipe = {
                    sensitivity = 0.75,
                    deceleration = 6.0,
                    gesture = { rubber_band = false },
                },
            }"#,
        );
        assert_eq!(
            config.ffm_disable_modifier(),
            Some(Modifiers::FN | Modifiers::LALT)
        );
        assert!(!config.swipe_gesture_rubber_band());
        assert!((config.raw_swipe_sensitivity() - 0.75).abs() < f64::EPSILON);
        assert!((config.raw_swipe_deceleration() - 6.0).abs() < f64::EPSILON);
    }
}

#[test]
fn gesture_paging_defaults_and_overrides_are_resolved() {
    let defaults = Config::default();
    assert!(!defaults.swipe_gesture_paging());
    assert_eq!(defaults.swipe_gesture_page_distance_cm(), 2.0);
    assert!(defaults.swipe_gesture_haptics());
    assert!(defaults.swipe_gesture_rubber_band());

    let enabled = Config::try_from(
        "[swipe.gesture]\npaging = true\npage_distance_cm = 3.5\nhaptics = false\nrubber_band = false\n",
    )
    .unwrap();
    assert!(enabled.swipe_gesture_paging());
    assert_eq!(enabled.swipe_gesture_page_distance_cm(), 3.5);
    assert!(!enabled.swipe_gesture_haptics());
    assert!(!enabled.swipe_gesture_rubber_band());

    let disabled =
        Config::try_from("[swipe.gesture]\npaging = false\nhaptics = true\nrubber_band = true\n")
            .unwrap();
    assert!(!disabled.swipe_gesture_paging());
    assert!(disabled.swipe_gesture_haptics());
    assert!(disabled.swipe_gesture_rubber_band());
}

#[test]
fn ffm_disable_modifier_defaults_to_none_and_parses_modifiers() {
    assert_eq!(Config::default().ffm_disable_modifier(), None);

    let fn_only = Config::try_from("[options]\nffm_disable_modifier = \"fn\"\n").unwrap();
    assert_eq!(fn_only.ffm_disable_modifier(), Some(Modifiers::FN));

    let combo = Config::try_from("[options]\nffm_disable_modifier = \"lctrl + alt\"\n").unwrap();
    assert_eq!(
        combo.ffm_disable_modifier(),
        Some(Modifiers::LCTRL | Modifiers::ALT)
    );
}

#[test]
fn gesture_page_distance_rejects_nonpositive_and_nonfinite_values() {
    for value in ["0", "-1", "nan", "inf", "-inf"] {
        let source = format!("[swipe.gesture]\npage_distance_cm = {value}\n");
        assert!(
            Config::try_from(source.as_str()).is_err(),
            "accepted {value}"
        );
    }
}

#[test]
#[allow(clippy::float_cmp)]
fn test_overview_live_preview_config() {
    let defaults = Config::try_from("").expect("empty config parses");
    assert_eq!(defaults.overview_live_previews(), 4);
    assert_eq!(defaults.overview_live_margin(), 0.0);
    let config = Config::try_from(
        r"
[overview]
live_previews = 7
live_margin = 0.5
",
    )
    .expect("overview section parses");
    assert_eq!(config.overview_live_previews(), 7);
    assert_eq!(config.overview_live_margin(), 0.5);
    let negative = Config::try_from("[overview]\nlive_margin = -1.0\n").expect("parses");
    assert_eq!(negative.overview_live_margin(), 0.0);
    assert_eq!(defaults.overview_ring_width(), 2.5);
    let ring = Config::try_from("[overview]\nring_color = \"#ff8800\"\nring_width = 4.0\n")
        .expect("parses");
    assert_eq!(ring.overview_ring_color(), (1.0, 136.0 / 255.0, 0.0));
    assert_eq!(ring.overview_ring_width(), 4.0);
    assert_eq!(defaults.overview_ring_gap(), 2.0);
}

#[test]
#[allow(clippy::float_cmp)]
fn test_animation_speed_nonpositive_and_nonfinite_snap_instantly() {
    let instant = Config::try_from("")
        .expect("empty config parses")
        .animation_speed();
    assert_eq!(instant, 1_000_000.0);

    for value in [0.0, -0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let config: Config = (
            MainOptions {
                animation_speed: Some(value),
                ..Default::default()
            },
            vec![],
        )
            .into();
        assert_eq!(
            config.animation_speed(),
            instant,
            "animation_speed {value:?} should snap instantly instead of stalling"
        );
    }

    let smooth = Config::try_from("[options]\nanimation_speed = 12.5\n").expect("parses");
    assert_eq!(smooth.animation_speed(), 12.5);
}
