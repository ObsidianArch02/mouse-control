mod profiles;
pub(crate) use profiles::Profiles;

use crate::app::AppIdentity;
use crate::config::{CONFIG, Config, MouseProfile};
use crate::mouse::buttons::{self, PressedKey};
use crate::mouse::device::DeviceKey;
use crate::mouse::scrolling::ScrollMode;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedScroll {
    pub reverse_scroll: bool,
    pub scroll_mode: ScrollMode,
    pub line_count: u32,
    pub line_height: Option<u32>,
}

impl Default for ResolvedScroll {
    fn default() -> Self {
        Self {
            reverse_scroll: true,
            scroll_mode: ScrollMode::Line,
            line_count: 3,
            line_height: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedMouse {
    pub reverse_scroll: bool,
    pub scroll_mode: ScrollMode,
    pub line_count: u32,

    pub line_height: Option<u32>,
    #[allow(dead_code)]
    pub disable_acceleration: bool,

    pub button_map: BTreeMap<u32, PressedKey>,
    pub modifier_delay_ms: u32,
}

impl ResolvedMouse {
    pub(crate) fn scroll(&self) -> ResolvedScroll {
        ResolvedScroll {
            reverse_scroll: self.reverse_scroll,
            scroll_mode: self.scroll_mode,
            line_count: self.line_count,
            line_height: self.line_height,
        }
    }
}

impl Default for ResolvedMouse {
    fn default() -> Self {
        Self {
            reverse_scroll: true,
            scroll_mode: ScrollMode::Line,
            line_count: 3,
            line_height: None,
            disable_acceleration: true,

            button_map: BTreeMap::new(),
            modifier_delay_ms: 0,
        }
    }
}

type ResolveCacheKey = (Option<DeviceKey>, Option<AppIdentity>);
const CACHE_LIMIT: usize = 256;

#[derive(Default)]
struct ResolveCache {
    // Share the key so the eviction queue never copies application strings.
    entries: HashMap<Arc<ResolveCacheKey>, Arc<ResolvedMouse>>,
    order: VecDeque<Arc<ResolveCacheKey>>,
}

impl ResolveCache {
    fn insert(&mut self, key: ResolveCacheKey, value: Arc<ResolvedMouse>) -> Arc<ResolvedMouse> {
        use std::collections::hash_map::Entry;

        match self.entries.entry(Arc::new(key)) {
            Entry::Occupied(hit) => return Arc::clone(hit.get()),
            Entry::Vacant(slot) => {
                self.order.push_back(Arc::clone(slot.key()));
                slot.insert(Arc::clone(&value));
            }
        }
        if self.order.len() > CACHE_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        value
    }
}

static CACHE: LazyLock<Mutex<ResolveCache>> = LazyLock::new(|| Mutex::new(ResolveCache::default()));
static CONFIG_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Default, Clone, Copy)]
pub(crate) struct ProfileInfo {
    pub enabled: bool,
    pub per_app: bool,
    pub per_device: bool,
    pub device_scroll: bool,
    pub max_scroll_age_ns: u64,
}

impl ProfileInfo {
    fn from_config(cfg: &Config) -> Self {
        let mut info = Self {
            enabled: cfg.mouse.enabled,
            max_scroll_age_ns: u64::from(cfg.mouse.max_scroll_age_ms) * 1_000_000,
            ..Self::default()
        };
        for p in cfg.mouse.profiles.iter() {
            info.per_app |= has_app_filter(p) && affects_window(p);
            if has_device_filter(p) {
                info.per_device = true;
                info.device_scroll |= affects_scroll(p);
            }
        }
        info
    }
}

// Thread-local, fixed-size cache for interleaved pointing devices. Cache
// negative matches as well. The owner supplies the revision for its data.
const DEVICE_SLOTS: usize = 4;
type DeviceEntry<T> = Cell<Option<(Option<DeviceKey>, T)>>;

pub(crate) struct DeviceCache<T: Copy> {
    revision: Cell<u64>,
    next: Cell<usize>,
    entries: [DeviceEntry<T>; DEVICE_SLOTS],
}

impl<T: Copy> DeviceCache<T> {
    pub(crate) const fn new() -> Self {
        Self {
            revision: Cell::new(0),
            next: Cell::new(0),
            entries: [const { Cell::new(None) }; DEVICE_SLOTS],
        }
    }

    #[inline]
    pub(crate) fn lookup(
        &self,
        revision: u64,
        device: Option<DeviceKey>,
        get: impl FnOnce() -> T,
    ) -> T {
        if self.revision.get() != revision {
            for entry in &self.entries {
                entry.set(None);
            }
            self.next.set(0);
            self.revision.set(revision);
        }
        for entry in &self.entries {
            if let Some((key, value)) = entry.get()
                && key == device
            {
                return value;
            }
        }
        let value = get();
        let index = self.next.get();
        self.entries[index].set(Some((device, value)));
        self.next.set((index + 1) % DEVICE_SLOTS);
        value
    }
}

thread_local! {
    static PROFILES: Cell<Option<(u64,ProfileInfo)>> = const { Cell::new(None) };
    static DEVICE_MATCHES: DeviceCache<bool> = const { DeviceCache::new() };
}

pub(crate) fn config_generation() -> u64 {
    CONFIG_GENERATION.load(Ordering::Acquire)
}

pub(crate) fn profile_info() -> ProfileInfo {
    let generation = config_generation();
    PROFILES.with(|cell| {
        if let Some((cached, info)) = cell.get()
            && cached == generation
        {
            return info;
        }
        let info = ProfileInfo::from_config(&CONFIG.read().unwrap());
        cell.set(Some((generation, info)));
        info
    })
}

pub(crate) fn resolve_scroll_for_app(app: Option<&AppIdentity>) -> ResolvedScroll {
    let cfg = CONFIG.read().unwrap();
    resolve_scroll_from(&cfg, None, app)
}

pub(crate) fn invalidate_cache() {
    // Publish the generation under the same lock that guards insertion.
    // Free the old map without making the event tap wait for string drops.
    let previous = {
        let mut cache = CACHE.lock().unwrap();
        CONFIG_GENERATION.fetch_add(1, Ordering::Release);
        std::mem::take(&mut *cache)
    };
    crate::app::refresh_scroll_cache();
    drop(previous);
}

fn has_device_filter(profile: &MouseProfile) -> bool {
    profile.device.vendor_id.is_some() || profile.device.product_id.is_some()
}

fn has_app_filter(profile: &MouseProfile) -> bool {
    profile.app_bundle_id.is_some() || profile.app_name.is_some()
}

fn affects_scroll(profile: &MouseProfile) -> bool {
    profile.reverse_scroll.is_some()
        || profile.scroll_mode.is_some()
        || profile.line_count.is_some()
        || profile.line_height.is_some()
}

fn affects_window(profile: &MouseProfile) -> bool {
    affects_scroll(profile)
        || profile
            .button_map
            .as_ref()
            .is_some_and(|map| !map.is_empty())
}

fn any_matches_per_app_profile_in<'a>(
    cfg: &Config,
    mut apps: impl Iterator<Item = &'a AppIdentity>,
) -> bool {
    let rules = &cfg.mouse.profiles;
    if let Some(index) = rules.index() {
        return cfg.mouse.enabled
            && apps.any(|app| index.app(app).any(|i| affects_window(&rules[i])));
    }
    cfg.mouse.enabled
        && apps.any(|app| {
            cfg.mouse
                .profiles
                .iter()
                .any(|p| has_app_filter(p) && affects_window(p) && app_matches(p, Some(app)))
        })
}

pub(crate) fn any_matches_per_app_profile<'a>(apps: impl Iterator<Item = &'a AppIdentity>) -> bool {
    let info = profile_info();
    if !info.enabled || !info.per_app {
        return false;
    }
    any_matches_per_app_profile_in(&CONFIG.read().unwrap(), apps)
}

fn device_matches_scroll_profile_in(cfg: &Config, device: DeviceKey) -> bool {
    let rules = &cfg.mouse.profiles;
    if let Some(index) = rules.index() {
        return index.device(device).any(|i| affects_scroll(&rules[i]));
    }
    cfg.mouse
        .profiles
        .iter()
        .any(|p| has_device_filter(p) && affects_scroll(p) && device_matches(p, Some(device)))
}

pub(crate) fn device_matches_scroll_profile(device: DeviceKey) -> bool {
    DEVICE_MATCHES.with(|cache| {
        cache.lookup(config_generation(), Some(device), || {
            device_matches_scroll_profile_in(&CONFIG.read().unwrap(), device)
        })
    })
}

fn device_matches(profile: &MouseProfile, device: Option<DeviceKey>) -> bool {
    let Some((vid, pid)) = device else {
        return profile.device.vendor_id.is_none() && profile.device.product_id.is_none();
    };
    let vid_ok = profile.device.vendor_id.map(|v| v == vid).unwrap_or(true);
    let pid_ok = profile.device.product_id.map(|p| p == pid).unwrap_or(true);
    vid_ok && pid_ok
}

fn app_matches(profile: &MouseProfile, app: Option<&AppIdentity>) -> bool {
    let has_app_filter = profile.app_bundle_id.is_some() || profile.app_name.is_some();
    if !has_app_filter {
        return true;
    }

    let Some(active) = app else {
        return false;
    };

    let bundle_matches = profile
        .app_bundle_id
        .as_ref()
        .map(|expected| active.bundle_id.as_ref() == Some(expected))
        .unwrap_or(false);
    let name_matches = profile
        .app_name
        .as_ref()
        .map(|expected| active.localized_name.as_ref() == Some(expected))
        .unwrap_or(false);

    match (profile.app_bundle_id.is_some(), profile.app_name.is_some()) {
        (true, true) => bundle_matches || name_matches,
        (true, false) => bundle_matches,
        (false, true) => name_matches,
        (false, false) => true,
    }
}

fn matches(profile: &MouseProfile, device: Option<DeviceKey>, app: Option<&AppIdentity>) -> bool {
    device_matches(profile, device) && app_matches(profile, app)
}

fn profile_specificity(profile: &MouseProfile) -> u8 {
    let has_device = profile.device.vendor_id.is_some() || profile.device.product_id.is_some();
    let has_app = profile.app_bundle_id.is_some() || profile.app_name.is_some();
    (has_device as u8) + (has_app as u8)
}

pub(crate) fn resolve(device: Option<DeviceKey>, app: Option<AppIdentity>) -> Arc<ResolvedMouse> {
    let key = (device, app);
    loop {
        let generation = {
            let cache = CACHE.lock().unwrap();
            if let Some(hit) = cache.entries.get(&key) {
                return Arc::clone(hit);
            }
            config_generation()
        };
        let resolved = {
            let cfg = CONFIG.read().unwrap();
            Arc::new(resolve_from(&cfg, key.0, key.1.as_ref()))
        };
        let mut cache = CACHE.lock().unwrap();
        if config_generation() == generation {
            return cache.insert(key, resolved);
        }
        // A reload completed while the lock was released for rule evaluation.
    }
}

pub(crate) fn supports_button(button: u32) -> bool {
    matches!(button, 3 | 4)
}

fn apply_scroll_fields(scroll: &mut ResolvedScroll, p: &MouseProfile) {
    if let Some(rs) = p.reverse_scroll {
        scroll.reverse_scroll = rs;
    }
    if let Some(ref mode) = p.scroll_mode {
        scroll.scroll_mode = ScrollMode::from_str(mode);
    }
    if let Some(lc) = p.line_count {
        scroll.line_count = lc.clamp(1, crate::config::MAX_LINE_COUNT);
    }
    if let Some(lh) = p.line_height {
        scroll.line_height = Some(lh.clamp(1, crate::config::MAX_LINE_HEIGHT));
    }
}

fn resolve_scroll_from(
    cfg: &Config,
    device: Option<DeviceKey>,
    app: Option<&AppIdentity>,
) -> ResolvedScroll {
    let mut scroll = ResolvedScroll::default();
    cfg.mouse
        .profiles
        .apply(device, app, |p| apply_scroll_fields(&mut scroll, p));
    scroll
}

fn resolve_from(
    cfg: &Config,
    device: Option<DeviceKey>,
    app: Option<&AppIdentity>,
) -> ResolvedMouse {
    let mut r = ResolvedMouse {
        modifier_delay_ms: cfg.mouse.modifier_delay_ms,
        ..Default::default()
    };
    let mut scroll = r.scroll();

    cfg.mouse.profiles.apply(device, app, |p| {
        apply_scroll_fields(&mut scroll, p);
        if let Some(ref ptr) = p.pointer
            && let Some(da) = ptr.disable_acceleration
        {
            r.disable_acceleration = da;
        }

        if let Some(ref map) = p.button_map {
            for (btn, action) in map {
                let Ok(button) = btn.parse::<u32>() else {
                    continue;
                };
                if !supports_button(button) {
                    continue;
                }
                if let Some(key) = buttons::parse_action(action) {
                    r.button_map.insert(button, key);
                }
            }
        }
    });

    r.reverse_scroll = scroll.reverse_scroll;
    r.scroll_mode = scroll.scroll_mode;
    r.line_count = scroll.line_count;
    r.line_height = scroll.line_height;
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PartialPointerSection;

    #[test]
    fn interleaved_devices_cache_hits_and_misses_until_the_revision_changes() {
        let cache = DeviceCache::new();
        let keys = [None, Some((1, 1)), Some((1, 2)), Some((2, 1))];
        for (i, key) in keys.iter().copied().enumerate() {
            assert_eq!(cache.lookup(1, key, || i), i);
        }
        for (i, key) in keys.iter().copied().enumerate() {
            assert_eq!(cache.lookup(1, key, || panic!("unexpected miss")), i);
        }
        assert_eq!(cache.lookup(1, Some((3, 1)), || 4), 4);
        assert_eq!(cache.lookup(1, None, || 5), 5);
        for key in keys {
            assert_eq!(cache.lookup(2, key, || 6), 6);
        }
    }

    #[test]
    fn wildcard_only_falls_back_to_defaults() {
        let mut cfg = Config::default();

        let r = resolve_from(&cfg, None, None);
        assert!(r.reverse_scroll);
        assert_eq!(r.scroll_mode, ScrollMode::Line);
        assert_eq!(r.line_count, 3);
        assert!(r.disable_acceleration);
        assert_eq!(r.button_map.len(), 2);
        let r2 = resolve_from(&cfg, Some((1133, 17492)), None);
        assert!(r2.reverse_scroll);
        let _ = &mut cfg;
    }

    #[test]
    fn per_device_overrides_wildcard() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();

        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            ..Default::default()
        });

        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(17492),
            },
            reverse_scroll: Some(false),
            ..Default::default()
        });

        let r = resolve_from(&cfg, Some((1133, 17492)), None);
        assert!(!r.reverse_scroll);

        let r2 = resolve_from(&cfg, Some((1, 2)), None);
        assert!(r2.reverse_scroll);

        let r3 = resolve_from(&cfg, None, None);
        assert!(r3.reverse_scroll);
    }

    #[test]
    fn later_match_wins_on_merge() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();

        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            line_count: Some(5),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(false),
            ..Default::default()
        });
        let r = resolve_from(&cfg, None, None);
        assert!(!r.reverse_scroll);
        assert_eq!(r.line_count, 5);
        let _ = &mut cfg;
    }

    #[test]
    fn toml_roundtrip_preserves_profiles() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            scroll_mode: Some("line".into()),
            line_count: Some(7),
            pointer: Some(PartialPointerSection {
                disable_acceleration: Some(true),
            }),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(0xC548),
                product_id: Some(0x4444),
            },
            reverse_scroll: Some(false),
            ..Default::default()
        });
        let toml_str = toml::to_string_pretty(&cfg).unwrap();

        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.mouse.profiles.len(), 2);
        assert!(parsed.mouse.profiles[0].device.vendor_id.is_none());
        assert_eq!(parsed.mouse.profiles[1].device.vendor_id, Some(0xC548));
        assert_eq!(parsed.mouse.profiles[1].reverse_scroll, Some(false));

        let r = resolve_from(&parsed, Some((0xC548, 0x4444)), None);
        assert!(!r.reverse_scroll);
        assert_eq!(r.line_count, 7);
        assert!(r.disable_acceleration);
    }

    #[test]
    fn button_map_merges_and_later_wins() {
        use crate::mouse::buttons::KeyAction;
        use crate::mouse::ffi::{K_CG_EVENT_FLAG_MASK_COMMAND, K_VK_ANSI_LEFT_BRACKET};

        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();

        cfg.mouse.profiles.push(MouseProfile {
            button_map: Some(BTreeMap::from([("3".to_string(), "ctrl+left".to_string())])),
            ..Default::default()
        });

        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            button_map: Some(BTreeMap::from([
                ("3".to_string(), "cmd+left".to_string()),
                ("4".to_string(), "cmd+[".to_string()),
            ])),
            ..Default::default()
        });

        let r = resolve_from(&cfg, Some((1133, 50475)), None);
        assert_eq!(r.button_map.len(), 2);
        assert_eq!(r.button_map[&3].modifiers, K_CG_EVENT_FLAG_MASK_COMMAND);
        assert_eq!(
            r.button_map[&4].action,
            KeyAction::Keyboard {
                keycode: K_VK_ANSI_LEFT_BRACKET
            }
        );

        let r2 = resolve_from(&cfg, Some((1, 2)), None);
        assert_eq!(r2.button_map.len(), 1);
        assert!(r2.button_map.contains_key(&3));
        assert!(!r2.button_map.contains_key(&4));
    }

    #[test]
    fn line_height_merges_by_specificity_and_order() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();

        let r0 = resolve_from(&cfg, None, None);
        assert_eq!(r0.line_height, None);

        cfg.mouse.profiles.push(MouseProfile {
            line_count: Some(2),
            line_height: Some(24),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Notes".into()),
            line_count: Some(3),
            line_height: Some(16),
            ..Default::default()
        });

        let notes = AppIdentity {
            bundle_id: Some("com.apple.Notes".into()),
            localized_name: Some("Notes".into()),
        };

        let r = resolve_from(&cfg, Some((1, 2)), Some(&notes));
        assert_eq!(r.line_height, Some(16));
        assert_eq!(r.line_count, 3);

        let other = AppIdentity {
            bundle_id: Some("com.google.Chrome".into()),
            localized_name: Some("Google Chrome".into()),
        };

        let r2 = resolve_from(&cfg, Some((1, 2)), Some(&other));
        assert_eq!(r2.line_height, Some(24));
        assert_eq!(r2.line_count, 2);
    }

    #[test]
    fn line_height_is_clamped_at_resolve() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            line_height: Some(500),
            ..Default::default()
        });
        let r = resolve_from(&cfg, None, None);
        assert_eq!(r.line_height, Some(crate::config::MAX_LINE_HEIGHT));
    }

    #[test]
    fn button_map_skips_invalid_and_non_3_4() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            button_map: Some(BTreeMap::from([
                ("3".to_string(), "ctrl+left".to_string()),
                ("5".to_string(), "cmd+x".to_string()),
                ("4".to_string(), "not-a-key".to_string()),
            ])),
            ..Default::default()
        });
        let r = resolve_from(&cfg, None, None);

        assert_eq!(r.button_map.len(), 1);
        assert!(r.button_map.contains_key(&3));
    }

    fn safari_identity() -> AppIdentity {
        AppIdentity {
            bundle_id: Some("com.apple.Safari".into()),
            localized_name: Some("Safari".into()),
        }
    }

    #[test]
    fn app_profile_overrides_wildcard() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            line_count: Some(3),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(false),
            line_count: Some(7),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1, 2)), Some(&safari));
        assert!(!r.reverse_scroll);
        assert_eq!(r.line_count, 7);

        let chrome = AppIdentity {
            bundle_id: Some("com.google.Chrome".into()),
            localized_name: Some("Google Chrome".into()),
        };
        let r2 = resolve_from(&cfg, Some((1, 2)), Some(&chrome));
        assert!(r2.reverse_scroll);
        assert_eq!(r2.line_count, 3);
    }

    #[test]
    fn app_profile_can_select_continuous_mode() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            scroll_mode: Some("line".into()),
            line_count: Some(3),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.ScreenContinuity".into()),
            scroll_mode: Some("continuous".into()),
            ..Default::default()
        });

        let mirroring = AppIdentity {
            bundle_id: Some("com.apple.ScreenContinuity".into()),
            localized_name: Some("iPhone Mirroring".into()),
        };
        let r = resolve_from(&cfg, Some((1, 2)), Some(&mirroring));
        assert_eq!(r.scroll_mode, ScrollMode::Continuous);

        assert_eq!(r.line_count, 3);

        let safari = safari_identity();
        let r2 = resolve_from(&cfg, Some((1, 2)), Some(&safari));
        assert_eq!(r2.scroll_mode, ScrollMode::Line);
    }

    #[test]
    fn device_app_and_combined_profiles_merge_in_order() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            line_count: Some(3),
            pointer: Some(PartialPointerSection {
                disable_acceleration: Some(true),
            }),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            scroll_mode: Some("default".into()),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            line_count: Some(6),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            app_name: Some("Safari".into()),
            reverse_scroll: Some(false),
            line_count: Some(9),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1133, 50475)), Some(&safari));
        assert!(!r.reverse_scroll);
        assert_eq!(r.scroll_mode, ScrollMode::Default);
        assert_eq!(r.line_count, 9);
        assert!(r.disable_acceleration);

        let chrome = AppIdentity {
            bundle_id: Some("com.google.Chrome".into()),
            localized_name: Some("Google Chrome".into()),
        };
        let r2 = resolve_from(&cfg, Some((1133, 50475)), Some(&chrome));
        assert!(r2.reverse_scroll);
        assert_eq!(r2.scroll_mode, ScrollMode::Default);
        assert_eq!(r2.line_count, 3);

        let r3 = resolve_from(&cfg, Some((1, 2)), Some(&safari));
        assert!(r3.reverse_scroll);
        assert_eq!(r3.line_count, 6);
    }

    #[test]
    fn app_bundle_id_and_name_either_match_when_both_present() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.other.App".into()),
            app_name: Some("Safari".into()),
            reverse_scroll: Some(false),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1, 2)), Some(&safari));
        assert!(!r.reverse_scroll);

        let no_app = resolve_from(&cfg, Some((1, 2)), None);
        assert!(no_app.reverse_scroll);
    }

    #[test]
    fn unknown_app_only_matches_profiles_without_app_filter() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(false),
            ..Default::default()
        });

        let r = resolve_from(&cfg, Some((1, 2)), None);
        assert!(r.reverse_scroll);
    }

    #[test]
    fn combined_profile_wins_regardless_of_file_order() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            line_count: Some(3),
            ..Default::default()
        });

        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(false),
            line_count: Some(9),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(true),
            line_count: Some(6),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1133, 50475)), Some(&safari));
        assert!(!r.reverse_scroll);
        assert_eq!(r.line_count, 9);
    }

    #[test]
    fn same_specificity_keeps_file_order() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(false),
            line_count: Some(6),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(true),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1, 2)), Some(&safari));

        assert!(r.reverse_scroll);
        assert_eq!(r.line_count, 6);
    }

    #[test]
    fn device_only_and_app_only_share_same_tier() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            reverse_scroll: Some(false),
            line_count: Some(7),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(true),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1133, 50475)), Some(&safari));

        assert!(r.reverse_scroll);
        assert_eq!(r.line_count, 7);
    }

    #[test]
    fn specificity_levels_merge_all_layers() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            scroll_mode: Some("line".into()),
            line_count: Some(3),
            pointer: Some(PartialPointerSection {
                disable_acceleration: Some(true),
            }),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            scroll_mode: Some("default".into()),
            line_count: Some(4),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.Safari".into()),
            line_count: Some(6),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(1133),
                product_id: Some(50475),
            },
            app_bundle_id: Some("com.apple.Safari".into()),
            reverse_scroll: Some(false),
            ..Default::default()
        });

        let safari = safari_identity();
        let r = resolve_from(&cfg, Some((1133, 50475)), Some(&safari));

        assert!(r.disable_acceleration);
        assert_eq!(r.scroll_mode, ScrollMode::Default);
        assert_eq!(r.line_count, 6);
        assert!(!r.reverse_scroll);
    }

    #[test]
    fn any_matches_per_app_profile_tracks_running_apps() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            scroll_mode: Some("pixel".into()),
            line_count: Some(4),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            app_bundle_id: Some("com.apple.ScreenContinuity".into()),
            scroll_mode: Some("continuous".into()),
            ..Default::default()
        });

        let safari = safari_identity();
        let continuity = AppIdentity {
            bundle_id: Some("com.apple.ScreenContinuity".into()),
            localized_name: Some("iPhone Mirroring".into()),
        };

        assert!(!any_matches_per_app_profile_in(
            &cfg,
            std::iter::once(&safari)
        ));
        assert!(any_matches_per_app_profile_in(
            &cfg,
            [&safari, &continuity].into_iter()
        ));
    }

    #[test]
    fn device_matches_scroll_profile_ignores_button_only_and_unmatched_devices() {
        let mut cfg = Config::default();
        cfg.mouse.profiles.clear();
        cfg.mouse.profiles.push(MouseProfile {
            reverse_scroll: Some(true),
            scroll_mode: Some("pixel".into()),
            line_count: Some(4),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(0x046d),
                product_id: Some(0xc548),
            },
            button_map: Some(BTreeMap::from([("3".to_string(), "cmd+[".to_string())])),
            ..Default::default()
        });
        cfg.mouse.profiles.push(MouseProfile {
            device: crate::config::DeviceMatcher {
                vendor_id: Some(0x05ac),
                product_id: None,
            },
            reverse_scroll: Some(false),
            ..Default::default()
        });

        assert!(!device_matches_scroll_profile_in(&cfg, (0x046d, 0xc548)));
        assert!(!device_matches_scroll_profile_in(&cfg, (0x1532, 0x0084)));
        assert!(device_matches_scroll_profile_in(&cfg, (0x05ac, 0x0304)));

        let safari = safari_identity();
        assert_eq!(
            resolve_scroll_from(&cfg, None, Some(&safari)),
            resolve_from(&cfg, Some((0x046d, 0xc548)), Some(&safari)).scroll()
        );
        assert_eq!(
            resolve_scroll_from(&cfg, None, Some(&safari)),
            resolve_from(&cfg, Some((0x1532, 0x0084)), Some(&safari)).scroll()
        );
    }

    #[test]
    fn bounded_cache_evicts_oldest_entries_even_with_duplicate_inserts() {
        let mut cache = ResolveCache::default();
        for i in 0..CACHE_LIMIT * 3 {
            let key = (Some((i as u32, 2)), None);
            let original = cache.insert(key.clone(), Arc::default());
            let duplicate = cache.insert(key, Arc::default());
            assert!(Arc::ptr_eq(&original, &duplicate));
            assert!(cache.entries.len() <= CACHE_LIMIT);
            assert_eq!(cache.entries.len(), cache.order.len());
        }
        assert!(!cache.entries.contains_key(&(Some((0, 2)), None)));
        assert_eq!(cache.entries.len(), CACHE_LIMIT);
    }

    #[test]
    fn button_only_profiles_need_windows_only_while_enabled() {
        let mut cfg = Config::default();
        cfg.mouse.profiles[0] = MouseProfile {
            app_name: Some("Safari".to_string()),
            button_map: Some(BTreeMap::from([("3".into(), "cmd+left".into())])),
            ..Default::default()
        };
        assert!(ProfileInfo::from_config(&cfg).per_app);
        let safari = safari_identity();
        assert!(any_matches_per_app_profile_in(
            &cfg,
            std::iter::once(&safari)
        ));
        cfg.mouse.enabled = false;
        assert!(!any_matches_per_app_profile_in(
            &cfg,
            std::iter::once(&safari)
        ));
    }
}
