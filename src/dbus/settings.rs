//! Settings D-Bus interface implementation.
//!
//! Implements `org.freedesktop.impl.portal.Settings` version 2.
//!
//! Serves desktop appearance preferences to sandboxed applications. GTK4/Qt6
//! Flatpak apps use this to detect dark mode, accent color, and other system
//! appearance properties.
//!
//! # Configuration
//!
//! The portal mirrors Knave's effective appearance from the merged canonical
//! configuration (built-in, system, and user layers) so applications never
//! disagree with Knave surfaces:
//!
//! - `color-scheme` follows `[appearance.theme].mode`; `system` resolves to dark
//!   like every Knave surface, so the value is 1 (dark) or 2 (light).
//! - `contrast` follows `[appearance.theme].contrast`.
//! - `accent-color` is the active theme's accent: `--accent` (or `--primary`)
//!   from `$XDG_DATA_HOME/knave/themes/<theme>/<dark|light>.css` when present,
//!   otherwise the bundled Knave accent for the effective mode.
//! - `reduced-motion` follows `[portal] reduced_motion`.
//!
//! `org.gnome.desktop.wm.preferences` `button-layout` follows
//! `[session] window_controls` (and titlebars while it is `auto`). GTK reads
//! this key through the portal, so GTK4 and sandboxed apps follow changes live.

//!
//! The portal watches these files and re-publishes `SettingChanged` when they
//! change. Environment variables override the configuration:
//!
//! - `XDP_KNAVE_COLOR_SCHEME` — `0` (no preference), `1` (dark), `2` (light)
//! - `XDP_KNAVE_ACCENT_COLOR` — `r,g,b` as floats (e.g., `0.21,0.52,0.89`)
//! - `XDP_KNAVE_CONTRAST` — `0` (default), `1` (high)
//! - `XDP_KNAVE_REDUCED_MOTION` — `0` (normal), `1` (reduced)
//!
//! Only when the configuration cannot be read does the portal fall back to
//! detecting dark mode from `GTK_THEME`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use knave_config::{AppearanceConfig, Config, Theme};
use zbus::{
    interface,
    object_server::SignalEmitter,
    zvariant::{OwnedValue, Value},
};

/// The freedesktop appearance namespace.
const NS_APPEARANCE: &str = "org.freedesktop.appearance";

/// The GNOME window-manager namespace GTK reads its titlebar button layout from.
const NS_WM_PREFERENCES: &str = "org.gnome.desktop.wm.preferences";

/// Bundled Knave dark accent, `#60CBED`.
const DARK_ACCENT: Rgb = (96.0 / 255.0, 203.0 / 255.0, 237.0 / 255.0);
/// Bundled Knave light accent, `#007A9C`.
const LIGHT_ACCENT: Rgb = (0.0, 122.0 / 255.0, 156.0 / 255.0);
/// Matches the Knave UI theme loader limit.
const MAX_THEME_CSS_BYTES: u64 = 64 * 1024;
/// Neutral fallback used only when the Knave configuration cannot be read.
const UNCONFIGURED_ACCENT: Rgb = (0.21, 0.52, 0.89);

type Rgb = (f64, f64, f64);

/// Explicit `XDP_KNAVE_*` appearance overrides, parsed once per refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Overrides {
    color_scheme: Option<u32>,
    accent: Option<Rgb>,
    contrast: Option<u32>,
    reduced_motion: Option<u32>,
}

impl Overrides {
    fn from_env() -> Self {
        Self {
            color_scheme: bounded_env("COLOR_SCHEME", 2),
            accent: crate::env::var("ACCENT_COLOR")
                .ok()
                .and_then(|value| parse_accent_triplet(&value)),
            contrast: bounded_env("CONTRAST", 1),
            reduced_motion: bounded_env("REDUCED_MOTION", 1),
        }
    }
}

fn bounded_env(suffix: &str, max: u32) -> Option<u32> {
    crate::env::var(suffix)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value <= max)
}

fn parse_accent_triplet(value: &str) -> Option<Rgb> {
    let parts: Vec<f64> = value
        .split(',')
        .map(|part| part.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .ok()?;
    match parts.as_slice() {
        [r, g, b] if [r, g, b].iter().all(|n| n.is_finite()) => {
            Some((r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)))
        }
        _ => None,
    }
}

/// The XDG data home, resolved without mutating the process environment.
fn data_home() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
}

/// Theme CSS for a named theme and mode, matching the Knave UI layout.
///
/// Returns `None` for names that could escape the themes directory.
fn theme_css_path(data_home: &Path, name: &str, theme: Theme) -> Option<PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return None;
    }
    let file = if theme.is_light() {
        "light.css"
    } else {
        "dark.css"
    };
    Some(data_home.join("knave/themes").join(name).join(file))
}

/// Theme CSS files the portal should watch for the selected theme name.
pub(crate) fn theme_watch_paths(appearance: &AppearanceConfig) -> Vec<PathBuf> {
    let Some(data) = data_home() else {
        return Vec::new();
    };
    [Theme::Dark, Theme::Light]
        .into_iter()
        .filter_map(|theme| theme_css_path(&data, &appearance.theme_name, theme))
        .collect()
}

/// Read bounded UTF-8 theme CSS. A missing file means the theme has no override.
fn load_theme_css(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_THEME_CSS_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_THEME_CSS_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "theme CSS exceeds 64 KiB",
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Accent of the active Knave theme for its effective mode.
fn theme_accent(appearance: &AppearanceConfig, data_home: Option<&Path>) -> Rgb {
    let theme = appearance.effective_theme();
    let bundled = if theme.is_light() {
        LIGHT_ACCENT
    } else {
        DARK_ACCENT
    };
    let Some(path) = data_home.and_then(|data| theme_css_path(data, &appearance.theme_name, theme))
    else {
        return bundled;
    };
    match load_theme_css(&path) {
        Ok(Some(css)) => css_accent(&css).unwrap_or(bundled),
        Ok(None) => bundled,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "using the bundled accent for unreadable theme CSS");
            bundled
        }
    }
}

/// Resolve `--accent` (falling back to `--primary`) from theme CSS.
///
/// Later declarations win, matching the cascade for the `:root` variables
/// Knave themes define. `var()` references resolve one level against these
/// two variables.
fn css_accent(css: &str) -> Option<Rgb> {
    let mut accent = None;
    let mut primary = None;
    for declaration in strip_css_comments(css).split([';', '{', '}']) {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let value = value
            .strip_suffix("!important")
            .map_or(value, str::trim_end);
        match name.trim() {
            "--accent" => accent = Some(value.to_owned()),
            "--primary" => primary = Some(value.to_owned()),
            _ => {}
        }
    }
    let resolve = |value: &str| -> Option<Rgb> {
        let Some(inner) = value
            .strip_prefix("var(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return parse_css_color(value);
        };
        let (name, fallback) = inner
            .split_once(',')
            .map_or((inner.trim(), None), |(name, fallback)| {
                (name.trim(), Some(fallback.trim()))
            });
        let referenced = match name {
            "--primary" => primary.as_deref(),
            "--accent" => accent.as_deref(),
            _ => None,
        };
        referenced
            .and_then(parse_css_color)
            .or_else(|| fallback.and_then(parse_css_color))
    };
    accent
        .as_deref()
        .and_then(resolve)
        .or_else(|| primary.as_deref().and_then(resolve))
}

fn strip_css_comments(css: &str) -> String {
    let mut output = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        output.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return output,
        }
    }
    output.push_str(rest);
    output
}

/// Parse `#rgb[a]`, `#rrggbb[aa]`, and `rgb()`/`rgba()` colors, ignoring alpha.
fn parse_css_color(value: &str) -> Option<Rgb> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |digits: &str| u8::from_str_radix(digits, 16).ok();
        let (r, g, b) = match hex.len() {
            3 | 4 => {
                let expand = |index: usize| channel(&hex[index..=index]).map(|n| n * 17);
                (expand(0)?, expand(1)?, expand(2)?)
            }
            6 | 8 => (
                channel(&hex[0..2])?,
                channel(&hex[2..4])?,
                channel(&hex[4..6])?,
            ),
            _ => return None,
        };
        return Some((
            f64::from(r) / 255.0,
            f64::from(g) / 255.0,
            f64::from(b) / 255.0,
        ));
    }
    let lower = value.to_ascii_lowercase();
    let arguments = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let color = arguments.split('/').next()?;
    let channels: Vec<&str> = if color.contains(',') {
        color.split(',').map(str::trim).collect()
    } else {
        color.split_whitespace().collect()
    };
    let channels = match channels.as_slice() {
        [r, g, b] | [r, g, b, _] => [*r, *g, *b],
        _ => return None,
    };
    let mut rgb = [0.0; 3];
    for (slot, channel) in rgb.iter_mut().zip(channels) {
        let value = match channel.strip_suffix('%') {
            Some(percent) => percent.trim().parse::<f64>().ok()? / 100.0,
            None => channel.parse::<f64>().ok()? / 255.0,
        };
        if !value.is_finite() {
            return None;
        }
        *slot = value.clamp(0.0, 1.0);
    }
    Some((rgb[0], rgb[1], rgb[2]))
}

/// Settings portal interface implementation.
pub struct SettingsInterface {
    /// Cached settings organized by namespace → key → value.
    settings: HashMap<String, HashMap<String, OwnedValue>>,
}

impl Default for SettingsInterface {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsInterface {
    /// Create a new Settings interface from the effective Knave appearance.
    pub fn new() -> Self {
        let document = knave_config::ConfigDocument::at_default_path()
            .inspect_err(|error| tracing::warn!(%error, "could not read canonical portal settings"))
            .ok();
        Self {
            settings: Self::read_settings(
                document.as_ref().map(knave_config::ConfigDocument::config),
            ),
        }
    }

    /// Without a readable configuration the window-manager key is left unset,
    /// so the frontend falls back to the next Settings backend.
    fn read_settings(
        config: Option<&knave_config::Config>,
    ) -> HashMap<String, HashMap<String, OwnedValue>> {
        let mut settings = HashMap::new();
        let overrides = Overrides::from_env();
        let appearance = match config {
            Some(config) => Self::appearance_from_config(config, data_home().as_deref(), overrides),
            None => Self::unconfigured_appearance(overrides, std::env::var("GTK_THEME").ok()),
        };
        settings.insert(NS_APPEARANCE.to_string(), appearance);
        if let Some(config) = config {
            settings.insert(NS_WM_PREFERENCES.to_string(), Self::wm_preferences(config));
        }
        settings
    }

    /// The GTK button layout the Knave session applies.
    ///
    /// The session also publishes this layout through a dconf policy, but
    /// long-running processes, including other portal backends, never reload
    /// that policy after it changes. Serving it here lets apps that read
    /// settings through the portal follow changes live.
    fn wm_preferences(config: &knave_config::Config) -> HashMap<String, OwnedValue> {
        let layout = zvariant::Str::from_static(config.effective_gtk_button_layout());
        HashMap::from([("button-layout".to_string(), OwnedValue::from(layout))])
    }

    /// Mirror Knave's effective appearance, applying explicit overrides.
    fn appearance_from_config(
        config: &Config,
        data_home: Option<&Path>,
        overrides: Overrides,
    ) -> HashMap<String, OwnedValue> {
        let appearance = &config.appearance;
        let color_scheme = overrides
            .color_scheme
            .unwrap_or_else(|| u32::from(appearance.effective_theme().color_scheme()));
        let accent = overrides
            .accent
            .unwrap_or_else(|| theme_accent(appearance, data_home));
        let contrast = overrides
            .contrast
            .unwrap_or_else(|| u32::from(appearance.high_contrast()));
        let reduced_motion = overrides
            .reduced_motion
            .unwrap_or_else(|| u32::from(config.portal.reduced_motion));
        Self::appearance_map(color_scheme, accent, contrast, reduced_motion)
    }

    /// Fallback used only when the Knave configuration is unreadable.
    fn unconfigured_appearance(
        overrides: Overrides,
        gtk_theme: Option<String>,
    ) -> HashMap<String, OwnedValue> {
        let color_scheme = overrides.color_scheme.unwrap_or_else(|| {
            u32::from(gtk_theme.is_some_and(|theme| theme.to_lowercase().contains("dark")))
        });
        Self::appearance_map(
            color_scheme,
            overrides.accent.unwrap_or(UNCONFIGURED_ACCENT),
            overrides.contrast.unwrap_or(0),
            overrides.reduced_motion.unwrap_or(0),
        )
    }

    fn appearance_map(
        color_scheme: u32,
        accent: Rgb,
        contrast: u32,
        reduced_motion: u32,
    ) -> HashMap<String, OwnedValue> {
        let mut appearance = HashMap::new();
        appearance.insert("color-scheme".to_string(), OwnedValue::from(color_scheme));
        if let Ok(value) = OwnedValue::try_from(Value::from(accent)) {
            appearance.insert("accent-color".to_string(), value);
        }
        appearance.insert("contrast".to_string(), OwnedValue::from(contrast));
        appearance.insert(
            "reduced-motion".to_string(),
            OwnedValue::from(reduced_motion),
        );
        appearance
    }

    /// Check if a namespace pattern matches a full namespace name.
    ///
    /// Per the Settings spec, patterns are prefix-matched at dot boundaries:
    /// - `"org.freedesktop.appearance"` matches exactly
    /// - `"org.freedesktop"` matches `"org.freedesktop.appearance"` (prefix + dot)
    /// - `"org.freedesktop"` does NOT match `"org.freedesktopXYZ"` (no dot boundary)
    /// - Empty string matches everything
    /// - A trailing `*` globs: `"org.gnome.*"` matches `"org.gnome.desktop.wm.preferences"`
    ///
    /// GTK reads its settings with `ReadAll(["org.gnome.*", ...])`.
    fn namespace_matches(pattern: &str, full_ns: &str) -> bool {
        if pattern.is_empty() {
            return true;
        }
        if let Some(prefix) = pattern.strip_suffix('*') {
            return full_ns.starts_with(prefix);
        }
        if full_ns == pattern {
            return true;
        }
        // Prefix match: pattern must be followed by a dot in the full namespace
        full_ns.starts_with(pattern) && full_ns.as_bytes().get(pattern.len()) == Some(&b'.')
    }

    /// Update a setting value and return the old value if changed.
    ///
    /// The caller should emit `SettingChanged` after this returns `Some`.
    pub fn update_setting(
        &mut self,
        namespace: &str,
        key: &str,
        value: OwnedValue,
    ) -> Option<OwnedValue> {
        let ns = self.settings.entry(namespace.to_string()).or_default();
        ns.insert(key.to_string(), value)
    }

    /// Re-read the effective configuration, theme CSS, and environment
    /// overrides, and return any settings that changed.
    ///
    /// Returns a list of `(namespace, key, new_value)` tuples for each
    /// setting that differs from the currently cached value.
    pub fn refresh_from_env(&mut self) -> Vec<(String, String, OwnedValue)> {
        // Invalid edits keep the last valid appearance instead of the fallback.
        let document = match knave_config::ConfigDocument::at_default_path() {
            Ok(document) => document,
            Err(error) => {
                tracing::warn!(%error, "keeping the last valid portal appearance settings");
                return Vec::new();
            }
        };
        self.apply(Self::read_settings(Some(document.config())))
    }

    /// Cache fresh settings and return the values that changed.
    fn apply(
        &mut self,
        fresh: HashMap<String, HashMap<String, OwnedValue>>,
    ) -> Vec<(String, String, OwnedValue)> {
        let mut changes = Vec::new();
        for (namespace, fresh) in fresh {
            let current = self.settings.entry(namespace.clone()).or_default();
            for (key, new_val) in fresh {
                if current.get(&key) != Some(&new_val) {
                    changes.push((namespace.clone(), key.clone(), new_val.clone()));
                    current.insert(key, new_val);
                }
            }
        }

        changes
    }
}

#[interface(
    name = "org.freedesktop.impl.portal.Settings",
    introspection_docs = false
)]
impl SettingsInterface {
    /// Read a single setting value.
    ///
    /// Returns the value for the given namespace and key, or an error if
    /// the setting is not known.
    #[zbus(name = "Read")]
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "zbus interface requires async"
    )]
    async fn read(&self, namespace: &str, key: &str) -> zbus::fdo::Result<OwnedValue> {
        tracing::debug!(namespace = namespace, key = key, "Settings.Read called");

        let value = self
            .settings
            .get(namespace)
            .and_then(|ns| ns.get(key))
            .cloned()
            .ok_or_else(|| {
                zbus::fdo::Error::Failed(format!("Unknown setting: {namespace}/{key}"))
            })?;

        Ok(value)
    }

    /// Read all settings for the requested namespaces.
    ///
    /// Returns a map of namespace → key → value for all known settings
    /// in the requested namespaces. If the namespace list is empty,
    /// returns all known settings. Namespace patterns are matched at
    /// dot boundaries per the spec.
    #[zbus(name = "ReadAll")]
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "zbus interface requires async"
    )]
    async fn read_all(
        &self,
        namespaces: Vec<&str>,
    ) -> zbus::fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        tracing::debug!(
            namespaces = ?namespaces,
            "Settings.ReadAll called"
        );

        if namespaces.is_empty() {
            // Return everything
            return Ok(self.settings.clone());
        }

        let mut result = HashMap::new();
        for pattern in namespaces {
            for (full_ns, values) in &self.settings {
                if Self::namespace_matches(pattern, full_ns) {
                    result.insert(full_ns.clone(), values.clone());
                }
            }
        }

        Ok(result)
    }

    // === Signals ===

    /// Emitted when a setting value changes.
    #[zbus(signal, name = "SettingChanged")]
    pub async fn setting_changed(
        signal_emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: OwnedValue,
    ) -> zbus::Result<()>;

    // === Properties ===

    /// Interface version.
    #[zbus(property, name = "version")]
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "zbus interface requires async"
    )]
    async fn version(&self) -> u32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_interface_creation() {
        let iface = SettingsInterface::new();
        assert!(iface.settings.contains_key(NS_APPEARANCE));

        let appearance = &iface.settings[NS_APPEARANCE];
        assert!(appearance.contains_key("color-scheme"));
        assert!(appearance.contains_key("accent-color"));
        assert!(appearance.contains_key("contrast"));
        assert!(appearance.contains_key("reduced-motion"));
    }

    fn config(source: &str) -> Config {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, source).unwrap();
        knave_config::ConfigDocument::load(&path)
            .unwrap()
            .config()
            .clone()
    }

    fn rgb(value: &OwnedValue) -> Rgb {
        <(f64, f64, f64)>::try_from(value.try_clone().unwrap()).unwrap()
    }

    fn u32_setting(appearance: &HashMap<String, OwnedValue>, key: &str) -> u32 {
        u32::try_from(appearance[key].try_clone().unwrap()).unwrap()
    }

    fn assert_rgb_close(actual: Rgb, expected: Rgb) {
        for (a, e) in [
            (actual.0, expected.0),
            (actual.1, expected.1),
            (actual.2, expected.2),
        ] {
            assert!((a - e).abs() < 1e-9, "{actual:?} != {expected:?}");
        }
    }

    #[test]
    fn color_scheme_follows_effective_knave_theme() {
        let cases = [("dark", 1), ("light", 2), ("system", 1)];
        for (mode, expected) in cases {
            let config = config(&format!("[appearance.theme]\nmode = \"{mode}\"\n"));
            let appearance =
                SettingsInterface::appearance_from_config(&config, None, Overrides::default());
            assert_eq!(u32_setting(&appearance, "color-scheme"), expected, "{mode}");
        }
        // Defaults (no explicit mode) never report "no preference".
        let appearance = SettingsInterface::appearance_from_config(
            &Config::default(),
            None,
            Overrides::default(),
        );
        assert_eq!(u32_setting(&appearance, "color-scheme"), 1);
    }

    #[test]
    fn environment_overrides_win_over_configuration() {
        let config = config(
            "[appearance.theme]\nmode = \"light\"\ncontrast = \"high\"\n[portal]\nreduced_motion = true\n",
        );
        let overrides = Overrides {
            color_scheme: Some(0),
            accent: Some((0.1, 0.2, 0.3)),
            contrast: Some(0),
            reduced_motion: Some(0),
        };
        let appearance = SettingsInterface::appearance_from_config(&config, None, overrides);
        assert_eq!(u32_setting(&appearance, "color-scheme"), 0);
        assert_eq!(u32_setting(&appearance, "contrast"), 0);
        assert_eq!(u32_setting(&appearance, "reduced-motion"), 0);
        assert_rgb_close(rgb(&appearance["accent-color"]), (0.1, 0.2, 0.3));
    }

    #[test]
    fn contrast_and_reduced_motion_follow_configuration() {
        let config =
            config("[appearance.theme]\ncontrast = \"high\"\n[portal]\nreduced_motion = true\n");
        let appearance =
            SettingsInterface::appearance_from_config(&config, None, Overrides::default());
        assert_eq!(u32_setting(&appearance, "contrast"), 1);
        assert_eq!(u32_setting(&appearance, "reduced-motion"), 1);

        let appearance = SettingsInterface::appearance_from_config(
            &Config::default(),
            None,
            Overrides::default(),
        );
        assert_eq!(u32_setting(&appearance, "contrast"), 0);
        assert_eq!(u32_setting(&appearance, "reduced-motion"), 0);
    }

    #[test]
    fn removed_portal_appearance_fields_are_not_honored() {
        // Former [portal] overrides must not let the portal diverge from Knave.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "[appearance.theme]\nmode = \"light\"\n[portal]\ncolor_scheme = 1\naccent_color = \"1,0,0\"\nhigh_contrast = true\n",
        )
        .unwrap();
        let document = knave_config::ConfigDocument::load(&path).unwrap();
        let appearance = SettingsInterface::appearance_from_config(
            document.config(),
            None,
            Overrides::default(),
        );
        assert_eq!(u32_setting(&appearance, "color-scheme"), 2);
        assert_eq!(u32_setting(&appearance, "contrast"), 0);
        assert_rgb_close(rgb(&appearance["accent-color"]), LIGHT_ACCENT);
    }

    #[test]
    fn accent_defaults_to_bundled_knave_accent_by_mode() {
        let data = tempfile::tempdir().unwrap();
        let dark = config("[appearance.theme]\nmode = \"dark\"\n");
        let light = config("[appearance.theme]\nmode = \"light\"\n");
        let system = config("[appearance.theme]\nmode = \"system\"\n");
        assert_rgb_close(
            theme_accent(&dark.appearance, Some(data.path())),
            DARK_ACCENT,
        );
        assert_rgb_close(
            theme_accent(&light.appearance, Some(data.path())),
            LIGHT_ACCENT,
        );
        assert_rgb_close(theme_accent(&system.appearance, None), DARK_ACCENT);
        assert_rgb_close(DARK_ACCENT, (96.0 / 255.0, 203.0 / 255.0, 237.0 / 255.0));
        assert_rgb_close(LIGHT_ACCENT, (0.0, 122.0 / 255.0, 156.0 / 255.0));
    }

    #[test]
    fn accent_reads_active_custom_theme_css() {
        let data = tempfile::tempdir().unwrap();
        let theme = data.path().join("knave/themes/custom");
        std::fs::create_dir_all(&theme).unwrap();
        std::fs::write(
            theme.join("dark.css"),
            ":root {\n  /* --accent: #ffffff; */\n  --accent: var(--primary);\n  --primary: #123456;\n}\n",
        )
        .unwrap();
        std::fs::write(
            theme.join("light.css"),
            ":root { --accent: rgb(255, 0, 51); }",
        )
        .unwrap();

        let dark = config("[appearance.theme]\ntheme = \"custom\"\nmode = \"dark\"\n");
        assert_rgb_close(
            theme_accent(&dark.appearance, Some(data.path())),
            (18.0 / 255.0, 52.0 / 255.0, 86.0 / 255.0),
        );
        let light = config("[appearance.theme]\ntheme = \"custom\"\nmode = \"light\"\n");
        assert_rgb_close(
            theme_accent(&light.appearance, Some(data.path())),
            (1.0, 0.0, 51.0 / 255.0),
        );
        let paths = theme_watch_paths(&dark.appearance);
        assert!(
            paths
                .iter()
                .all(|path| path.ends_with("dark.css") || path.ends_with("light.css"))
        );
    }

    #[test]
    fn accent_falls_back_when_theme_css_is_missing_unresolvable_or_invalid() {
        let data = tempfile::tempdir().unwrap();
        let theme = data.path().join("knave/themes/custom");
        std::fs::create_dir_all(&theme).unwrap();
        let dark = config("[appearance.theme]\ntheme = \"custom\"\nmode = \"dark\"\n");
        let light = config("[appearance.theme]\ntheme = \"custom\"\nmode = \"light\"\n");

        // Missing CSS for the active mode.
        assert_rgb_close(
            theme_accent(&light.appearance, Some(data.path())),
            LIGHT_ACCENT,
        );
        // A declaration that does not resolve to a color.
        std::fs::write(
            theme.join("dark.css"),
            ":root { --accent: var(--missing); }",
        )
        .unwrap();
        assert_rgb_close(
            theme_accent(&dark.appearance, Some(data.path())),
            DARK_ACCENT,
        );
        // Invalid UTF-8.
        std::fs::write(theme.join("dark.css"), [0xff, 0xfe]).unwrap();
        assert_rgb_close(
            theme_accent(&dark.appearance, Some(data.path())),
            DARK_ACCENT,
        );
        // Oversized CSS.
        let mut large = String::from(":root { --accent: #ff0000; }");
        large.push_str(&" ".repeat(MAX_THEME_CSS_BYTES as usize));
        std::fs::write(theme.join("dark.css"), large).unwrap();
        assert_rgb_close(
            theme_accent(&dark.appearance, Some(data.path())),
            DARK_ACCENT,
        );
    }

    #[test]
    fn theme_css_path_rejects_unsafe_names() {
        let data = Path::new("/data");
        assert_eq!(
            theme_css_path(data, "custom_theme-2", Theme::System),
            Some(PathBuf::from("/data/knave/themes/custom_theme-2/dark.css"))
        );
        assert_eq!(
            theme_css_path(data, "knave", Theme::Light),
            Some(PathBuf::from("/data/knave/themes/knave/light.css"))
        );
        assert_eq!(theme_css_path(data, "../outside", Theme::Dark), None);
        assert_eq!(theme_css_path(data, "", Theme::Dark), None);
    }

    #[test]
    fn css_accent_parses_supported_declarations() {
        let close = |css: &str, expected: Rgb| assert_rgb_close(css_accent(css).unwrap(), expected);
        close(":root { --accent: #fff; }", (1.0, 1.0, 1.0));
        close(":root { --accent: #00ff0080; }", (0.0, 1.0, 0.0));
        close(":root { --primary: #0000FF; }", (0.0, 0.0, 1.0));
        close(
            ":root { --accent: rgba(0 51 255 / 50%) !important; }",
            (0.0, 0.2, 1.0),
        );
        close(":root { --accent: rgb(100%, 0%, 0%); }", (1.0, 0.0, 0.0));
        close(
            ":root { --accent: var(--missing, #000000); }",
            (0.0, 0.0, 0.0),
        );
        close(
            ":root { --accent: #111111; }\n:root { --accent: #222222; }",
            (34.0 / 255.0, 34.0 / 255.0, 34.0 / 255.0),
        );
        // --accent-hover and similar names must not be mistaken for --accent.
        close(
            ":root { --accent-hover: #ffffff; --accent: #000; }",
            (0.0, 0.0, 0.0),
        );
        assert_eq!(css_accent(":root { --accent: red; }"), None);
        assert_eq!(css_accent(":root { --accent: #12345; }"), None);
        assert_eq!(css_accent(""), None);
    }

    #[test]
    fn unconfigured_fallback_keeps_environment_and_gtk_detection() {
        let appearance = SettingsInterface::unconfigured_appearance(
            Overrides::default(),
            Some("Adwaita:dark".into()),
        );
        assert_eq!(u32_setting(&appearance, "color-scheme"), 1);
        let appearance = SettingsInterface::unconfigured_appearance(Overrides::default(), None);
        assert_eq!(u32_setting(&appearance, "color-scheme"), 0);
        assert_rgb_close(rgb(&appearance["accent-color"]), UNCONFIGURED_ACCENT);
        let overrides = Overrides {
            color_scheme: Some(2),
            ..Overrides::default()
        };
        let appearance =
            SettingsInterface::unconfigured_appearance(overrides, Some("Adwaita:dark".into()));
        assert_eq!(u32_setting(&appearance, "color-scheme"), 2);
    }

    #[test]
    fn accent_triplet_override_is_validated() {
        assert_eq!(parse_accent_triplet("0.1, 0.2,0.3"), Some((0.1, 0.2, 0.3)));
        assert_eq!(parse_accent_triplet("2,-1,0.5"), Some((1.0, 0.0, 0.5)));
        assert_eq!(parse_accent_triplet("0.1,0.2"), None);
        assert_eq!(parse_accent_triplet("0.1,0.2,nan"), None);
        assert_eq!(parse_accent_triplet("a,b,c"), None);
    }

    #[test]
    fn test_appearance_settings_complete() {
        let settings = SettingsInterface::read_settings(Some(&Config::default()));
        let appearance = &settings[NS_APPEARANCE];
        assert!(appearance.contains_key("color-scheme"));
        assert!(appearance.contains_key("accent-color"));
        assert!(appearance.contains_key("contrast"));
        assert!(appearance.contains_key("reduced-motion"));
    }

    #[test]
    fn test_namespace_matches_exact() {
        assert!(SettingsInterface::namespace_matches(
            "org.freedesktop.appearance",
            "org.freedesktop.appearance"
        ));
    }

    #[test]
    fn test_namespace_matches_prefix() {
        assert!(SettingsInterface::namespace_matches(
            "org.freedesktop",
            "org.freedesktop.appearance"
        ));
    }

    #[test]
    fn test_namespace_matches_no_false_prefix() {
        // "org.freedesktop" should NOT match "org.freedesktopXYZ"
        assert!(!SettingsInterface::namespace_matches(
            "org.freedesktop",
            "org.freedesktopXYZ"
        ));
    }

    #[test]
    fn test_namespace_matches_trailing_glob() {
        assert!(SettingsInterface::namespace_matches(
            "org.gnome.*",
            "org.gnome.desktop.wm.preferences"
        ));
        assert!(SettingsInterface::namespace_matches(
            "*",
            "org.freedesktop.appearance"
        ));
        assert!(!SettingsInterface::namespace_matches(
            "org.gnome.*",
            "org.freedesktop.appearance"
        ));
    }

    #[test]
    fn test_namespace_matches_empty_matches_all() {
        assert!(SettingsInterface::namespace_matches(
            "",
            "org.freedesktop.appearance"
        ));
    }

    #[test]
    fn test_update_setting() {
        let mut iface = SettingsInterface::new();
        let old = iface.update_setting(NS_APPEARANCE, "color-scheme", OwnedValue::from(1u32));
        assert!(old.is_some());

        // Verify the update took effect
        let val = iface.settings[NS_APPEARANCE].get("color-scheme").unwrap();
        let scheme: u32 = val.try_into().unwrap();
        assert_eq!(scheme, 1);
    }

    #[test]
    fn button_layout_follows_window_controls_and_titlebars() {
        use knave_config::{
            Config, GTK_BUTTON_LAYOUT_NONE, GTK_BUTTON_LAYOUT_STANDARD, WindowControlsPolicy,
        };
        for (titlebars, policy, expected) in [
            (true, WindowControlsPolicy::Auto, GTK_BUTTON_LAYOUT_STANDARD),
            (false, WindowControlsPolicy::Auto, GTK_BUTTON_LAYOUT_NONE),
            (
                false,
                WindowControlsPolicy::Standard,
                GTK_BUTTON_LAYOUT_STANDARD,
            ),
            (true, WindowControlsPolicy::None, GTK_BUTTON_LAYOUT_NONE),
        ] {
            let mut config = Config::default();
            config.compositor.titlebar.enabled = titlebars;
            config.session.window_controls = policy;
            let layout: String = SettingsInterface::wm_preferences(&config)["button-layout"]
                .clone()
                .try_into()
                .unwrap();
            assert_eq!(layout, expected);
        }
    }

    #[test]
    fn unreadable_configuration_leaves_button_layout_unset() {
        assert!(!SettingsInterface::read_settings(None).contains_key(NS_WM_PREFERENCES));
    }

    #[test]
    fn refresh_reports_only_changed_settings() {
        let mut iface = SettingsInterface {
            settings: HashMap::new(),
        };
        let layout = |value: &str| {
            HashMap::from([(
                NS_WM_PREFERENCES.to_string(),
                HashMap::from([(
                    "button-layout".to_string(),
                    OwnedValue::try_from(Value::from(value)).unwrap(),
                )]),
            )])
        };

        let changes = iface.apply(layout(knave_config::GTK_BUTTON_LAYOUT_STANDARD));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, NS_WM_PREFERENCES);
        assert_eq!(changes[0].1, "button-layout");
        let unchanged = iface.apply(layout(knave_config::GTK_BUTTON_LAYOUT_STANDARD));
        assert_eq!(unchanged.len(), 0);

        let changes = iface.apply(layout(knave_config::GTK_BUTTON_LAYOUT_NONE));
        let value: String = changes[0].2.clone().try_into().unwrap();
        assert_eq!(value, knave_config::GTK_BUTTON_LAYOUT_NONE);
    }

    #[test]
    fn test_update_setting_new_namespace() {
        let mut iface = SettingsInterface::new();
        let old = iface.update_setting("com.custom", "my-key", OwnedValue::from(42u32));
        assert!(old.is_none());

        assert!(iface.settings.contains_key("com.custom"));
    }
}
