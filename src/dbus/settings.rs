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
//! Appearance comes from the canonical Knave configuration
//! (built-in, system, and user layers). `[appearance.theme].mode` is the desktop
//! preference: `dark`/`light` force `color-scheme` 1/2, while `system` reports
//! no preference and still honors `[portal] color_scheme`. The
//! portal watches the file and re-publishes `SettingChanged` when it is saved.
//!
//! `org.gnome.desktop.wm.preferences` `button-layout` follows
//! `[session] window_controls` (and titlebars while it is `auto`). GTK reads
//! this key through the portal, so GTK4 and sandboxed apps follow changes live.
//!
//! Environment variables override the configuration with sensible defaults:
//!
//! - `XDP_KNAVE_COLOR_SCHEME` — `0` (default), `1` (dark), `2` (light)
//! - `XDP_KNAVE_ACCENT_COLOR` — `r,g,b` as floats (e.g., `0.21,0.52,0.89`)
//! - `XDP_KNAVE_CONTRAST` — `0` (default), `1` (high)
//! - `XDP_KNAVE_REDUCED_MOTION` — `0` (normal), `1` (reduced)
//! - Falls back to detecting dark mode from `GTK_THEME` (if it contains "dark")

use std::collections::HashMap;

use zbus::{
    interface,
    object_server::SignalEmitter,
    zvariant::{OwnedValue, Value},
};

/// The freedesktop appearance namespace.
const NS_APPEARANCE: &str = "org.freedesktop.appearance";

/// The GNOME window-manager namespace GTK reads its titlebar button layout from.
const NS_WM_PREFERENCES: &str = "org.gnome.desktop.wm.preferences";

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
    /// Create a new Settings interface with values read from the environment.
    pub fn new() -> Self {
        let document = knave_config::ConfigDocument::at_default_path()
            .inspect_err(
                |error| tracing::warn!(%error, "could not read the Knave GTK button layout"),
            )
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
        settings.insert(NS_APPEARANCE.to_string(), Self::read_appearance_settings());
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

    /// Read appearance settings from environment variables and defaults.
    fn read_appearance_settings() -> HashMap<String, OwnedValue> {
        let canonical = knave_config::ConfigDocument::at_default_path();
        let mut appearance = HashMap::new();
        if let Ok(document) = &canonical {
            if document.path().exists() || !document.effective_source().trim().is_empty() {
                let config = document.config();
                let portal = &config.portal;
                let scheme =
                    Self::resolve_color_scheme(config.appearance.theme, portal.color_scheme);
                appearance.insert("color-scheme".into(), OwnedValue::from(scheme));
                let accent =
                    crate::env::var("ACCENT_COLOR").unwrap_or_else(|_| portal.accent_color.clone());
                let parts: Vec<f64> = accent
                    .split(',')
                    .filter_map(|s| s.trim().parse().ok())
                    .collect();
                if parts.len() == 3 {
                    if let Ok(value) =
                        OwnedValue::try_from(Value::from((parts[0], parts[1], parts[2])))
                    {
                        appearance.insert("accent-color".into(), value);
                    }
                }
                appearance.insert(
                    "contrast".into(),
                    OwnedValue::from(if crate::env::var("CONTRAST").is_ok() {
                        Self::detect_contrast()
                    } else {
                        u32::from(portal.high_contrast)
                    }),
                );
                appearance.insert(
                    "reduced-motion".into(),
                    OwnedValue::from(if crate::env::var("REDUCED_MOTION").is_ok() {
                        Self::detect_reduced_motion()
                    } else {
                        u32::from(portal.reduced_motion)
                    }),
                );
                return appearance;
            }
        } else if let Err(error) = &canonical {
            tracing::warn!(%error, "could not read canonical portal appearance");
        }

        // color-scheme: 0=default, 1=dark, 2=light
        let color_scheme = Self::detect_color_scheme();
        appearance.insert("color-scheme".to_string(), OwnedValue::from(color_scheme));

        // accent-color: (r, g, b) as doubles
        let (r, g, b) = Self::detect_accent_color();
        if let Ok(val) = OwnedValue::try_from(Value::from((r, g, b))) {
            appearance.insert("accent-color".to_string(), val);
        }

        // contrast: 0=default, 1=high
        let contrast = Self::detect_contrast();
        appearance.insert("contrast".to_string(), OwnedValue::from(contrast));

        // reduced-motion: 0=normal, 1=reduced
        let reduced_motion = Self::detect_reduced_motion();
        appearance.insert(
            "reduced-motion".to_string(),
            OwnedValue::from(reduced_motion),
        );

        appearance
    }

    /// Resolve the `color-scheme` served to applications.
    ///
    /// Priority:
    /// 1. `XDP_KNAVE_COLOR_SCHEME` environment override;
    /// 2. the explicit `[appearance.theme].mode` (`dark`/`light`); and
    /// 3. while the mode is `system`, the `[portal] color_scheme`
    ///    value, falling back to `GTK_THEME` detection.
    fn resolve_color_scheme(theme: knave_config::Theme, portal_color_scheme: u8) -> u32 {
        if crate::env::var("COLOR_SCHEME").is_ok() {
            return Self::detect_color_scheme();
        }
        match theme {
            knave_config::Theme::System => {
                if portal_color_scheme == 0 {
                    Self::detect_color_scheme()
                } else {
                    u32::from(portal_color_scheme)
                }
            }
            theme => u32::from(theme.color_scheme()),
        }
    }

    /// Detect color scheme preference.
    ///
    /// Priority:
    /// 1. `XDP_KNAVE_COLOR_SCHEME` environment variable
    /// 2. `GTK_THEME` containing "dark" (case-insensitive)
    /// 3. Default (0 = no preference)
    fn detect_color_scheme() -> u32 {
        // Explicit override
        if let Ok(val) = crate::env::var("COLOR_SCHEME") {
            if let Ok(n) = val.parse::<u32>() {
                if n <= 2 {
                    return n;
                }
            }
        }

        // Detect from GTK_THEME
        if let Ok(theme) = std::env::var("GTK_THEME") {
            if theme.to_lowercase().contains("dark") {
                return 1; // prefer dark
            }
        }

        0 // no preference
    }

    /// Detect accent color.
    ///
    /// Reads from `XDP_KNAVE_ACCENT_COLOR` as "r,g,b" floats, defaults
    /// to a neutral blue (GNOME/COSMIC default).
    fn detect_accent_color() -> (f64, f64, f64) {
        if let Ok(val) = crate::env::var("ACCENT_COLOR") {
            let parts: Vec<&str> = val.split(',').collect();
            if parts.len() == 3 {
                if let (Ok(r), Ok(g), Ok(b)) = (
                    parts[0].trim().parse::<f64>(),
                    parts[1].trim().parse::<f64>(),
                    parts[2].trim().parse::<f64>(),
                ) {
                    return (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
                }
            }
        }

        // Default: GNOME blue accent
        (0.21, 0.52, 0.89)
    }

    /// Detect contrast preference.
    fn detect_contrast() -> u32 {
        if let Ok(val) = crate::env::var("CONTRAST") {
            if let Ok(n) = val.parse::<u32>() {
                if n <= 1 {
                    return n;
                }
            }
        }
        0 // default contrast
    }

    /// Detect reduced-motion preference.
    ///
    /// Returns 0 (normal animations) or 1 (prefer reduced motion).
    fn detect_reduced_motion() -> u32 {
        if let Ok(val) = crate::env::var("REDUCED_MOTION") {
            if let Ok(n) = val.parse::<u32>() {
                if n <= 1 {
                    return n;
                }
            }
        }
        0 // normal animations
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

    /// Re-read settings from environment and return any that changed.
    ///
    /// Returns a list of `(namespace, key, new_value)` tuples for each
    /// setting that differs from the currently cached value.
    pub fn refresh_from_env(&mut self) -> Vec<(String, String, OwnedValue)> {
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

    #[test]
    fn test_detect_color_scheme_default() {
        // Without any env vars set, should return 0 (no preference)
        // Note: this test may be affected by the test runner's environment
        let scheme = SettingsInterface::detect_color_scheme();
        assert!(scheme <= 2);
    }

    #[test]
    fn theme_resolves_to_portal_color_scheme() {
        // Note: an XDP_KNAVE_COLOR_SCHEME override would take precedence here.
        assert_eq!(
            SettingsInterface::resolve_color_scheme(knave_config::Theme::Dark, 0),
            1
        );
        assert_eq!(
            SettingsInterface::resolve_color_scheme(knave_config::Theme::Light, 0),
            2
        );
        // An explicit theme wins over the legacy [portal] color_scheme value.
        assert_eq!(
            SettingsInterface::resolve_color_scheme(knave_config::Theme::Light, 1),
            2
        );
    }

    #[test]
    fn system_theme_honors_legacy_color_scheme() {
        assert_eq!(
            SettingsInterface::resolve_color_scheme(knave_config::Theme::System, 2),
            2
        );
        // 0 falls through to GTK_THEME detection, which defaults to 0.
        assert!(SettingsInterface::resolve_color_scheme(knave_config::Theme::System, 0) <= 2);
    }

    #[test]
    fn test_detect_accent_color_default() {
        let (r, g, b) = SettingsInterface::detect_accent_color();
        // Should be in valid range
        assert!((0.0..=1.0).contains(&r));
        assert!((0.0..=1.0).contains(&g));
        assert!((0.0..=1.0).contains(&b));
    }

    #[test]
    fn test_detect_contrast_default() {
        let contrast = SettingsInterface::detect_contrast();
        assert!(contrast <= 1);
    }

    #[test]
    fn test_detect_reduced_motion_default() {
        let motion = SettingsInterface::detect_reduced_motion();
        assert!(motion <= 1);
    }

    #[test]
    fn test_appearance_settings_complete() {
        let appearance = SettingsInterface::read_appearance_settings();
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
