use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::{fs, io};

use crate::i18n::{self, tf};

static CONFIG_PATH_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub logging: LoggingSection,
    pub i18n: I18nSection,
    pub mouse: MouseSection,
}

pub(crate) const MAX_LINE_COUNT: u32 = 20;

pub(crate) const MAX_LINE_HEIGHT: u32 = 100;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingSection {
    pub level: String,

    pub file_path: String,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            file_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct I18nSection {
    pub locale: String,
}

impl Default for I18nSection {
    fn default() -> Self {
        Self {
            locale: "auto".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceMatcher {
    #[serde(rename = "device_vendor_id", skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<u32>,
    #[serde(rename = "device_product_id", skip_serializing_if = "Option::is_none")]
    pub product_id: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PartialPointerSection {
    pub disable_acceleration: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MouseProfile {
    #[serde(flatten)]
    pub device: DeviceMatcher,

    #[serde(
        rename = "app_bundle_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub app_bundle_id: Option<String>,
    #[serde(rename = "app_name", default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,

    pub reverse_scroll: Option<bool>,
    pub scroll_mode: Option<String>,

    pub line_count: Option<u32>,

    pub line_height: Option<u32>,
    pub pointer: Option<PartialPointerSection>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button_map: Option<BTreeMap<String, String>>,
}

impl MouseProfile {
    fn default_profile() -> Self {
        Self {
            reverse_scroll: Some(true),
            scroll_mode: Some("line".into()),
            line_count: Some(3),
            button_map: Some(BTreeMap::from([
                ("3".to_string(), "ctrl+left".to_string()),
                ("4".to_string(), "ctrl+right".to_string()),
            ])),
            pointer: Some(PartialPointerSection {
                disable_acceleration: Some(true),
            }),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MouseSection {
    pub enabled: bool,
    /// Optional compatibility wait for applications that require a modifier lead-in.
    pub modifier_delay_ms: u32,
    pub max_scroll_age_ms: u32,

    pub profiles: crate::mouse::resolve::Profiles,
}

impl Default for MouseSection {
    fn default() -> Self {
        Self {
            enabled: true,
            modifier_delay_ms: 0,
            max_scroll_age_ms: 25,
            profiles: vec![MouseProfile::default_profile()].into(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();

        if !["auto", "en", "zh-Hans", "zh-Hant"].contains(&self.i18n.locale.as_str()) {
            errs.push(tf(
                "errors.i18n_locale_invalid",
                &[("value", &self.i18n.locale)],
            ));
        }

        if !["debug", "info"].contains(&self.logging.level.as_str()) {
            errs.push(tf(
                "errors.logging_level_invalid",
                &[("value", &self.logging.level)],
            ));
        }

        if self.mouse.modifier_delay_ms > 100 {
            errs.push("mouse.modifier_delay_ms must be in 0..=100".into());
        }

        if self.mouse.max_scroll_age_ms >= 10_000 {
            errs.push("mouse.max_scroll_age_ms must be in 0..=9999".into());
        }
        for (i, p) in self.mouse.profiles.iter().enumerate() {
            let prefix = format!("mouse.profiles[{i}]");
            if let Some(ref mode) = p.scroll_mode
                && !["default", "line", "pixel", "discrete", "continuous"].contains(&mode.as_str())
            {
                errs.push(tf("errors.mouse_scroll_mode_invalid", &[("value", mode)]));

                if let Some(last) = errs.last_mut() {
                    *last = format!("{prefix}.scroll_mode: {last}");
                }
            }
            if let Some(lc) = p.line_count
                && !(1..=MAX_LINE_COUNT).contains(&lc)
            {
                let msg = tf(
                    "errors.mouse_line_count_invalid",
                    &[("value", &lc.to_string())],
                );
                errs.push(format!("{prefix}.line_count: {msg}"));
            }

            if let Some(lh) = p.line_height
                && !(1..=MAX_LINE_HEIGHT).contains(&lh)
            {
                errs.push(format!(
                    "{prefix}.line_height: {} must be 1..={MAX_LINE_HEIGHT}",
                    lh
                ));
            }

            if let Some(ref map) = p.button_map {
                for (btn, action) in map {
                    if btn != "3" && btn != "4" {
                        errs.push(format!(
                            "{prefix}.button_map.{btn}: only buttons 3 and 4 are supported"
                        ));
                        continue;
                    }
                    if crate::mouse::buttons::parse_action(action).is_none() {
                        let msg = tf("errors.mouse_button_map_invalid", &[("value", action)]);
                        errs.push(format!("{prefix}.button_map.{btn}: {msg}"));
                    }
                }
            }
        }

        errs
    }
}

pub fn set_config_path_override(path: PathBuf) {
    let _ = CONFIG_PATH_OVERRIDE.set(path);
}

fn resolve_config_path_from(
    override_path: Option<&PathBuf>,
    xdg_config_home: Option<&str>,
    home: &str,
) -> PathBuf {
    if let Some(path) = override_path {
        return path.clone();
    }
    if let Some(xdg) = xdg_config_home.filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("mouse-control").join("config.toml");
    }
    PathBuf::from(home)
        .join(".config")
        .join("mouse-control")
        .join("config.toml")
}

pub fn resolved_config_path() -> PathBuf {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    resolve_config_path_from(CONFIG_PATH_OVERRIDE.get(), xdg.as_deref(), &home)
}

struct Parsed {
    config: Config,
    enabled_span: Option<std::ops::Range<usize>>,
}

/// Serde also accepts positional arrays for defaultable structs. Configuration
/// sections must be tables so a malformed section can never silently enable
/// mouse control or be indexed as a table by the toggle writer.
fn decode(content: &str) -> Result<Parsed, Vec<String>> {
    let doc = toml_edit::ImDocument::parse(content).map_err(|e| vec![e.to_string()])?;
    if doc.as_table().is_empty() {
        return Err(vec!["empty configuration".into()]);
    }
    for (name, item) in doc.iter() {
        if !item.is_table_like() {
            return Err(vec![format!("{name} must be a table")]);
        }
    }
    let mouse = doc.as_table().get("mouse");
    if let Some(profiles) = mouse.and_then(|m| m.get("profiles")) {
        if !profiles.is_array() && !profiles.is_array_of_tables() {
            return Err(vec!["mouse.profiles must be an array of tables".into()]);
        }
        let mut i = 0usize;
        while let Some(profile) = profiles.get(i) {
            if !profile.is_table_like() {
                return Err(vec![format!("mouse.profiles[{i}] must be a table")]);
            }
            if let Some(pointer) = profile.get("pointer")
                && !pointer.is_table_like()
            {
                return Err(vec![format!("mouse.profiles[{i}].pointer must be a table")]);
            }
            i += 1;
        }
    }
    let enabled_span = mouse
        .and_then(|s| s.get("enabled"))
        .and_then(toml_edit::Item::span);
    let config = Config::deserialize(toml_edit::de::Deserializer::from(doc))
        .map_err(|e| vec![e.to_string()])?;
    let errors = config.validate();
    if errors.is_empty() {
        Ok(Parsed {
            config,
            enabled_span,
        })
    } else {
        Err(errors)
    }
}

#[cfg(test)]
fn parse_config(content: &str) -> Result<Config, Vec<String>> {
    decode(content).map(|parsed| parsed.config)
}

fn parse_at(path: &Path, text: &str) -> Result<Parsed, Vec<String>> {
    use std::os::unix::fs::MetadataExt;
    let parsed = decode(text)?;
    let log = parsed.config.logging.file_path.as_str();
    if !matches!(log, "" | "stdout" | "-")
        && let (Ok(cfg), Ok(out)) = (path.metadata(), fs::metadata(log))
        && (cfg.dev(), cfg.ino()) == (out.dev(), out.ino())
    {
        return Err(vec![
            "logging.file_path points to the configuration file".into(),
        ]);
    }
    Ok(parsed)
}

fn read_error(path: &Path, e: std::io::Error) -> Vec<String> {
    vec![tf(
        "errors.config_read_failed",
        &[("error", &format!("{}: {e}", path.display()))],
    )]
}

fn read_text(path: &Path) -> io::Result<String> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a configuration file",
        ));
    }
    fs::read_to_string(path)
}

pub(crate) fn read_config(path: &Path) -> Result<Config, Vec<String>> {
    let text = read_text(path).map_err(|e| read_error(path, e))?;
    parse_at(path, &text).map(|parsed| parsed.config)
}

fn update_enabled(
    content: &str,
    enabled: bool,
    span: Option<std::ops::Range<usize>>,
) -> Result<String, Vec<String>> {
    if let Some(range) = span {
        let mut updated = content.to_owned();
        updated.replace_range(range, if enabled { "true" } else { "false" });
        return Ok(updated);
    }
    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| vec![e.to_string()])?;
    if !doc.contains_key("mouse") {
        doc["mouse"] = toml_edit::table();
    }
    doc["mouse"]["enabled"] = toml_edit::value(enabled);
    Ok(doc.to_string())
}

/// Preserve the first pre-toggle version alongside the resolved target.
/// Never replace an existing backup, including a user's own file.
fn backup_original(path: &Path) -> io::Result<()> {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    name.push(".mouse-control.bak");
    match fs::hard_link(path, path.with_file_name(name)) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Stage writes on the destination volume. On first launch a hard link
/// publishes the completed file only if another writer has not created it.
fn atomic_save(path: &Path, content: &str, original: Option<&str>) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let (tmp, mut file) = loop {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".mouse-control.{}.{id}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        file.write_all(content.as_bytes())?;
        if let Some(previous) = original {
            let meta = fs::metadata(path)?;
            if !meta.is_file() || meta.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "configuration is not a writable file",
                ));
            }
            file.set_permissions(meta.permissions())?;
            file.sync_all()?;
            // Avoid replacing a newer edit made while we were writing.
            if read_text(path)? != previous {
                return Err(io::Error::other("configuration changed during save"));
            }
            if let Err(e) = backup_original(path) {
                crate::log_info!("Could not back up {} before saving: {e}", path.display());
            }
            fs::rename(&tmp, path)?;
        } else {
            file.sync_all()?;
            fs::hard_link(&tmp, path)?;
        }
        Ok(())
    })();
    if result.is_err() || original.is_none() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn initialize(path: &Path) -> Result<Config, Vec<String>> {
    match read_text(path) {
        Ok(text) => parse_at(path, &text).map(|parsed| parsed.config),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let cfg = Config::default();
            let text = toml::to_string_pretty(&cfg).map_err(|e| vec![e.to_string()])?;
            match atomic_save(path, &text, None) {
                Ok(()) => Ok(cfg),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_config(path),
                Err(e) => Err(vec![format!("create {}: {e}", path.display())]),
            }
        }
        Err(e) => Err(read_error(path, e)),
    }
}

fn persist_enabled(path: &Path, enabled: bool) -> Result<MouseSection, Vec<String>> {
    // Preserve a symlink used by a dotfile manager. A broken or missing
    // target is an error on a toggle, not a request for a new configuration.
    let target = fs::canonicalize(path).map_err(|e| read_error(path, e))?;
    let before = read_text(&target).map_err(|e| read_error(path, e))?;
    let parsed = parse_at(&target, &before)?;
    let after = update_enabled(&before, enabled, parsed.enabled_span)?;
    if after != before {
        atomic_save(&target, &after, Some(&before))
            .map_err(|e| vec![format!("write {}: {e}", path.display())])?;
    }
    Ok(MouseSection {
        enabled,
        ..parsed.config.mouse
    })
}

static STARTUP_ERRORS: OnceLock<Vec<String>> = OnceLock::new();

pub static CONFIG: std::sync::LazyLock<RwLock<Config>> = std::sync::LazyLock::new(|| {
    let cfg = initialize(&resolved_config_path()).unwrap_or_else(|errors| {
        // On first launch there is no known-good configuration to keep.
        let _ = STARTUP_ERRORS.set(errors);
        let mut disabled = Config::default();
        disabled.mouse.enabled = false;
        disabled
    });
    i18n::apply_config_locale(&cfg.i18n.locale);
    RwLock::new(cfg)
});

pub(crate) fn startup_errors() -> &'static [String] {
    STARTUP_ERRORS.get().map(Vec::as_slice).unwrap_or_default()
}

fn reload_candidate(path: &Path, was_enabled: bool) -> Result<Config, Vec<String>> {
    let text = read_text(path).map_err(|e| read_error(path, e))?;
    let parsed = parse_at(path, &text)?;
    let mut next = parsed.config;
    // A partial file can be valid TOML. Only an explicit opt-in may restart interception.
    if !was_enabled && parsed.enabled_span.is_none() {
        next.mouse.enabled = false;
    }
    Ok(next)
}

pub(crate) fn reload_config() -> Result<(), Vec<String>> {
    let was_enabled = CONFIG.read().unwrap().mouse.enabled;
    let next = reload_candidate(&resolved_config_path(), was_enabled)?;
    let level = if next.logging.level == "debug" {
        crate::logger::LogLevel::Debug
    } else {
        crate::logger::LogLevel::Info
    };
    crate::logger::reconfigure(level, &next.logging.file_path).map_err(|e| vec![e])?;
    i18n::apply_config_locale(&next.i18n.locale);
    *CONFIG.write().unwrap() = next;
    Ok(())
}

pub(crate) fn set_enabled_and_persist(enabled: bool) -> Result<(), Vec<String>> {
    match persist_enabled(&resolved_config_path(), enabled) {
        Ok(mouse) => {
            CONFIG.write().unwrap().mouse = mouse;
            Ok(())
        }
        Err(errors) => {
            // A broken file must never prevent a user from disabling interception.
            if !enabled {
                CONFIG.write().unwrap().mouse.enabled = false;
            }
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_roundtrip_preserves_button_map() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            button_map: Some(BTreeMap::from([
                ("3".to_string(), "ctrl+left".to_string()),
                ("4".to_string(), "cmd+[".to_string()),
            ])),
            ..Default::default()
        });
        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        let map = parsed.mouse.profiles[0].button_map.as_ref().unwrap();
        assert_eq!(map.get("3").map(String::as_str), Some("ctrl+left"));
        assert_eq!(map.get("4").map(String::as_str), Some("cmd+["));
    }

    #[test]
    fn toml_parse_hand_written_button_map() {
        let raw = r#"
[mouse]
enabled = false

[[mouse.profiles]]
reverse_scroll = false
button_map = { "3" = "ctrl+left", "4" = "cmd+[" }

[[mouse.profiles]]
device_vendor_id = 1133
device_product_id = 50475
button_map = { "4" = "cmd+]" }
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.mouse.profiles.len(), 2);
        let map0 = cfg.mouse.profiles[0].button_map.as_ref().unwrap();
        assert_eq!(map0.get("3").map(String::as_str), Some("ctrl+left"));
        let map1 = cfg.mouse.profiles[1].button_map.as_ref().unwrap();
        assert_eq!(map1.get("4").map(String::as_str), Some("cmd+]"));
    }

    #[test]
    fn toml_parse_and_roundtrip_preserves_app_fields() {
        let raw = r#"
[mouse]
enabled = false

[[mouse.profiles]]
reverse_scroll = true

[[mouse.profiles]]
app_bundle_id = "com.apple.Safari"
reverse_scroll = false

[[mouse.profiles]]
app_name = "Google Chrome"
device_vendor_id = 1133
device_product_id = 50475
line_count = 5
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.mouse.profiles.len(), 3);
        assert_eq!(
            cfg.mouse.profiles[1].app_bundle_id.as_deref(),
            Some("com.apple.Safari")
        );
        assert_eq!(
            cfg.mouse.profiles[2].app_name.as_deref(),
            Some("Google Chrome")
        );

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.mouse.profiles.len(), 3);
        assert_eq!(
            parsed.mouse.profiles[1].app_bundle_id.as_deref(),
            Some("com.apple.Safari")
        );
        assert_eq!(
            parsed.mouse.profiles[2].app_name.as_deref(),
            Some("Google Chrome")
        );
    }

    #[test]
    fn line_count_15_is_valid() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.ScreenContinuity".into()),
            line_count: Some(15),
            ..Default::default()
        });

        let errs = cfg.validate();
        assert!(errs.is_empty());

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.mouse.profiles[0].line_count, Some(15));
    }

    #[test]
    fn line_height_valid_range_and_toml_roundtrip() {
        let raw = r#"
[mouse]
enabled = false

[[mouse.profiles]]
line_count = 2
line_height = 24

[[mouse.profiles]]
app_bundle_id = "com.apple.Notes"
line_count = 2
line_height = 24
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert!(cfg.validate().is_empty());
        assert_eq!(cfg.mouse.profiles[0].line_height, Some(24));

        let mut cfg_bounds = Config::default();
        cfg_bounds.mouse.profiles.clear();
        cfg_bounds.mouse.profiles.push(MouseProfile {
            line_height: Some(1),
            ..Default::default()
        });
        cfg_bounds.mouse.profiles.push(MouseProfile {
            line_height: Some(crate::config::MAX_LINE_HEIGHT),
            ..Default::default()
        });
        assert!(cfg_bounds.validate().is_empty());

        let mut cfg_absent = Config::default();
        cfg_absent.mouse.profiles.clear();
        cfg_absent.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            ..Default::default()
        });
        let toml_str = toml::to_string_pretty(&cfg_absent).unwrap();
        assert!(!toml_str.contains("line_height"));
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.mouse.profiles[0].line_height, None);
    }

    #[test]
    fn line_height_out_of_range_rejects_entire_update() {
        let raw = r#"
[mouse]
enabled = false

[[mouse.profiles]]
reverse_scroll = true
line_count = 2
line_height = 101
"#;
        let loaded: Config = toml::from_str(raw).unwrap();
        let errs = loaded.validate();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("mouse.profiles[0].line_height"));

        assert!(parse_config(raw).is_err());
    }

    #[test]
    fn continuous_scroll_mode_is_valid_and_roundtrips() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.ScreenContinuity".into()),
            scroll_mode: Some("continuous".into()),
            ..Default::default()
        });

        let errs = cfg.validate();
        assert!(errs.is_empty());

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            parsed.mouse.profiles[0].scroll_mode.as_deref(),
            Some("continuous")
        );
    }

    #[test]
    fn invalid_scroll_mode_still_reports_error() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            scroll_mode: Some("smooth".into()),
            ..Default::default()
        });

        let errs = cfg.validate();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("mouse.profiles[0].scroll_mode"));
    }

    #[test]
    fn invalid_button_map_reports_bad_actions_and_unsupported_buttons() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            line_count: Some(7),
            button_map: Some(BTreeMap::from([
                ("3".to_string(), "ctrl+left".to_string()),
                ("4".to_string(), "not a key".to_string()),
                ("9".to_string(), "whatever".to_string()),
            ])),
            ..Default::default()
        });
        let errs = cfg.validate();

        assert_eq!(errs.len(), 2);
        assert!(errs[0].starts_with("mouse.profiles[0].button_map.4"));
        assert!(errs[1].starts_with("mouse.profiles[0].button_map.9"));
        let raw = toml::to_string_pretty(&cfg).unwrap();
        assert!(parse_config(&raw).is_err());
        assert_eq!(cfg.mouse.profiles[0].line_count, Some(7));
    }

    #[test]
    fn default_profile_has_win_style_settings() {
        let cfg = Config::default();
        assert!(cfg.mouse.enabled);
        assert_eq!(cfg.mouse.profiles.len(), 1);
        let p = &cfg.mouse.profiles[0];
        assert_eq!(p.reverse_scroll, Some(true));
        assert_eq!(p.scroll_mode.as_deref(), Some("line"));
        assert_eq!(p.line_count, Some(3));
        assert_eq!(
            p.pointer.as_ref().and_then(|pt| pt.disable_acceleration),
            Some(true)
        );
        let map = p.button_map.as_ref().unwrap();
        assert_eq!(map.get("3").map(String::as_str), Some("ctrl+left"));
        assert_eq!(map.get("4").map(String::as_str), Some("ctrl+right"));
    }

    #[test]
    fn parse_config_rejects_malformed_toml_without_silent_default() {
        let broken = "[mouse]\nenabled = true\n[[mouse.profiles\nline_count = ???\n";
        assert!(parse_config(broken).is_err());
    }

    #[test]
    fn parse_config_preserves_per_app_line_count_profiles() {
        let raw = r#"
[logging]
level = "debug"
file_path = ""

[i18n]
locale = "auto"

[mouse]
enabled = true

[[mouse.profiles]]
reverse_scroll = true
scroll_mode = "line"
line_count = 3

[mouse.profiles.pointer]
disable_acceleration = true

[mouse.profiles.button_map]
3 = "ctrl+right"
4 = "ctrl+left"

[[mouse.profiles]]
app_bundle_id = "com.apple.ScreenContinuity"
scroll_mode = "continuous"

[[mouse.profiles]]
app_bundle_id = "net.kovidgoyal.kitty"
scroll_mode = "line"
line_count = 1

[[mouse.profiles]]
app_bundle_id = "com.mitchellh.ghostty"
scroll_mode = "line"
line_count = 1

[[mouse.profiles]]
app_bundle_id = "com.apple.Notes"
line_count = 2
line_height = 24
"#;
        let cfg = parse_config(raw).unwrap();
        assert_eq!(cfg.mouse.profiles.len(), 5);
        assert_eq!(cfg.mouse.profiles[2].line_count, Some(1));
        assert_eq!(cfg.mouse.profiles[3].line_count, Some(1));
        assert_eq!(cfg.mouse.profiles[4].line_count, Some(2));
        assert_eq!(cfg.mouse.profiles[4].line_height, Some(24));
    }

    #[test]
    fn pixel_and_discrete_scroll_modes_are_valid_and_roundtrip() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            scroll_mode: Some("pixel".into()),
            line_count: Some(3),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.figma.Desktop".into()),
            scroll_mode: Some("discrete".into()),
            line_count: Some(1),
            ..Default::default()
        });

        let errs = cfg.validate();
        assert!(errs.is_empty());

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            parsed.mouse.profiles[0].scroll_mode.as_deref(),
            Some("pixel")
        );
        assert_eq!(
            parsed.mouse.profiles[1].scroll_mode.as_deref(),
            Some("discrete")
        );
    }

    #[test]
    fn config_path_prefers_cli_override_then_xdg_then_home() {
        let cli = PathBuf::from("/custom/mouse.toml");
        assert_eq!(
            resolve_config_path_from(Some(&cli), Some("/xdg"), "/Users/alice"),
            PathBuf::from("/custom/mouse.toml")
        );
        assert_eq!(
            resolve_config_path_from(None, Some("/Users/alice/.xdg"), "/Users/alice"),
            PathBuf::from("/Users/alice/.xdg/mouse-control/config.toml")
        );
        assert_eq!(
            resolve_config_path_from(None, Some(""), "/Users/alice"),
            PathBuf::from("/Users/alice/.config/mouse-control/config.toml")
        );
        assert_eq!(
            resolve_config_path_from(None, None, "/Users/alice"),
            PathBuf::from("/Users/alice/.config/mouse-control/config.toml")
        );
    }

    use crate::test_support::TestDir;

    #[test]
    fn bad_input_survives_startup_reload_and_toggle_byte_for_byte() {
        let dir = TestDir::new();
        let path = dir.0.join("input.toml");
        let cases: &[&[u8]] = &[
            b"mouse=[]",
            b"i18n=[]",
            b"logging=[]",
            b"mouse.profiles=[[]]",
            b"mouse.profiles=[{pointer=[]}]",
            b"mouse.profiles={}",
            b"mouse.max_scroll_age_ms=10000",
            b"\xff\xfe\xfc123",
            b"",
            b" \n # only a comment",
            b"[mouse",
            b"[mouse]\nenabled = 'false'",
            b"[mouse]\nenabeld = false",
            b"[mouse]\nmodifier_delay_ms = 101",
            b"[moues]\nenabled = false",
            b"[[mouse.profiles]]\nline_cout = 1",
            b"[[mouse.profiles]]\ndevice_product = 1",
            b"[[mouse.profiles]]\nline_count=21 # keep\nbutton_map={3='cmd+p'}",
            b"[[mouse.profiles]]\nbutton_map = { 5='ctrl+x' }",
        ];
        for &bytes in cases {
            fs::write(&path, bytes).unwrap();
            assert!(initialize(&path).is_err(), "accepted {bytes:?}");
            assert!(read_config(&path).is_err());
            assert!(persist_enabled(&path, true).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        assert!(initialize(&dir.0).is_err());
        assert!(persist_enabled(&dir.0, false).is_err());
    }

    #[test]
    fn only_first_launch_creates_defaults_and_never_clobbers_another_writer() {
        let dir = TestDir::new();
        let path = dir.0.join("nested/config.toml");
        assert!(read_config(&path).is_err());
        assert!(persist_enabled(&path, true).is_err());
        assert!(!path.exists());
        assert!(initialize(&path).unwrap().mouse.enabled);
        assert!(read_config(&path).unwrap().mouse.enabled);
        let valid = "[mouse]\nenabled = false";
        fs::write(&path, valid).unwrap();
        assert!(atomic_save(&path, "overwrite", None).is_err());
        assert!(atomic_save(&path, "overwrite", Some("old")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), valid);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn toggle_changes_only_the_value_and_preserves_links_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        let link = dir.0.join("linked.toml");
        symlink(&path, &link).unwrap();
        assert!(initialize(&link).is_err());
        assert!(link.is_symlink());
        assert!(!path.exists());
        let text = "# true\r\n[mouse] # enabled\r\nenabled  = false   # test\r\n[[mouse.profiles]]\r\nline_count = 9\r\n";
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let enabled = persist_enabled(&link, true).unwrap();
        assert!(enabled.enabled);
        assert_eq!(enabled.profiles[0].line_count, Some(9));
        let backup = dir.0.join(".config.toml.mouse-control.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), text);
        assert!(link.is_symlink());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("false", "true")
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(persist_enabled(&link, false).is_err());
        assert!(read_config(&link).unwrap().mouse.enabled);
    }

    #[test]
    fn toggle_never_replaces_an_existing_backup() {
        let dir = TestDir::new();
        let path = dir.0.join("test.toml");
        let backup = dir.0.join(".test.toml.mouse-control.bak");
        let input = "[mouse]\nenabled = false";
        fs::write(&path, input).unwrap();
        persist_enabled(&path, false).unwrap();
        assert!(!backup.exists());
        fs::write(&backup, "user data").unwrap();
        persist_enabled(&path, true).unwrap();
        persist_enabled(&path, false).unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), "user data");
        assert_eq!(fs::read_to_string(&path).unwrap(), input);
    }

    #[test]
    fn toggle_supports_inline_dotted_and_missing_keys() {
        for text in [
            "mouse.profiles=[{device_vendor_id=42,pointer={disable_acceleration=true}}] # hello",
            "mouse = { enabled = true } # hello",
            "mouse.enabled = true # hello",
            "mouse = { modifier_delay_ms = 1 } # hello",
            "[logging] # hello\nlevel='info'",
            "[[mouse.profiles]] # hello\nline_count=7",
        ] {
            let updated = update_enabled(text, false, decode(text).unwrap().enabled_span).unwrap();
            assert!(updated.contains("# hello"));
            assert!(!parse_config(&updated).unwrap().mouse.enabled, "{updated}");
        }
    }

    #[test]
    fn reload_requires_explicit_opt_in_when_disabled() {
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        for text in ["[logging]", "[mouse]", "mouse.profiles = []"] {
            fs::write(&path, text).unwrap();
            assert!(!reload_candidate(&path, false).unwrap().mouse.enabled);
        }
        fs::write(&path, "mouse.enabled=true").unwrap();
        assert!(reload_candidate(&path, false).unwrap().mouse.enabled);
    }

    #[test]
    fn bundled_example_loads() {
        assert!(parse_config(include_str!("../config.toml")).is_ok());
    }

    #[test]
    fn log_file_must_not_alias_configuration() {
        let dir = TestDir::new();
        let file = dir.0.join("config.toml");
        let alias = dir.0.join("log");
        let text = format!(
            "[logging]\nfile_path='{}'\n[mouse]\nenabled=false",
            alias.display()
        );
        fs::write(&file, &text).unwrap();
        fs::hard_link(&file, &alias).unwrap();
        assert!(initialize(&file).is_err());
        assert!(read_config(&file).is_err());
        assert!(persist_enabled(&file, true).is_err());
        assert!(reload_candidate(&file, false).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }
}
