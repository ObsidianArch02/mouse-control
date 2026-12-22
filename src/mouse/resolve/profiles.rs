//! Limit rule evaluation to plausible candidates when the configuration
//! is large. The index belongs to the exact list it indexes. Reloading
//! replaces both at once, and edits invalidate it before exposing &mut.
use super::{
    AppIdentity, DeviceKey, MouseProfile, has_app_filter, has_device_filter, matches,
    profile_specificity,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

// A few comparisons cost less than hashing names and merging matches.
const MIN_INDEXED: usize = 32;
type Selector = (Option<u32>, Option<u32>);

#[derive(Debug, Clone, Default)]
pub(super) struct Index {
    global: Vec<usize>,
    devices: HashMap<Selector, Vec<usize>>,
    bundles: HashMap<String, Vec<usize>>,
    names: HashMap<String, Vec<usize>>,
}

impl Index {
    fn build(items: &[MouseProfile]) -> Self {
        let mut index = Self::default();
        for (i, p) in items.iter().enumerate() {
            if !has_app_filter(p) && !has_device_filter(p) {
                index.global.push(i);
                continue;
            }
            if has_device_filter(p) {
                let key = (p.device.vendor_id, p.device.product_id);
                index.devices.entry(key).or_default().push(i);
            }
            if let Some(bundle) = &p.app_bundle_id {
                index.bundles.entry(bundle.clone()).or_default().push(i);
            }
            if let Some(name) = &p.app_name {
                index.names.entry(name.clone()).or_default().push(i);
            }
        }
        index
    }

    pub(super) fn app(&self, app: &AppIdentity) -> impl Iterator<Item = usize> {
        let bundle = app.bundle_id.as_ref().and_then(|id| self.bundles.get(id));
        let name = app
            .localized_name
            .as_ref()
            .and_then(|id| self.names.get(id));
        // Merge the two already ordered lists. A rule can match both
        // bundle ID and application name, but it must only be applied once.
        let mut bundles = bundle.into_iter().flatten().copied().peekable();
        let mut names = name.into_iter().flatten().copied().peekable();
        std::iter::from_fn(move || match (bundles.peek(), names.peek()) {
            (None, _) => names.next(),
            (_, None) => bundles.next(),
            (Some(b), Some(n)) if n < b => names.next(),
            (Some(b), Some(n)) => {
                if b == n {
                    names.next();
                }
                bundles.next()
            }
        })
    }

    pub(super) fn device(&self, (vid, pid): DeviceKey) -> impl Iterator<Item = usize> {
        [(Some(vid), None), (None, Some(pid)), (Some(vid), Some(pid))]
            .into_iter()
            .filter_map(|key| self.devices.get(&key))
            .flatten()
            .copied()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Profiles {
    rules: Vec<MouseProfile>,
    #[serde(skip)]
    indexed: OnceLock<Box<Index>>,
}

impl From<Vec<MouseProfile>> for Profiles {
    fn from(rules: Vec<MouseProfile>) -> Self {
        Self {
            rules,
            indexed: OnceLock::new(),
        }
    }
}

impl Deref for Profiles {
    type Target = Vec<MouseProfile>;
    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

impl DerefMut for Profiles {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.indexed.take();
        &mut self.rules
    }
}

impl Profiles {
    pub(super) fn index(&self) -> Option<&Index> {
        if self.len() < MIN_INDEXED {
            return None;
        }
        Some(self.indexed.get_or_init(|| Box::new(Index::build(self))))
    }

    pub(super) fn apply(
        &self,
        device: Option<DeviceKey>,
        app: Option<&AppIdentity>,
        mut visit: impl FnMut(&MouseProfile),
    ) {
        let Some(index) = self.index() else {
            for priority in 0..=2 {
                for p in self.iter() {
                    if profile_specificity(p) == priority && matches(p, device, app) {
                        visit(p);
                    }
                }
            }
            return;
        };
        for &i in &index.global {
            visit(&self[i]);
        }

        // An app can match either identifier, while a device and app on
        // the same rule must both match. Preserve file order within each
        // specificity level, applying each rule at most once.
        let by_app = app
            .into_iter()
            .flat_map(|a| index.app(a))
            .filter(|&i| super::device_matches(&self[i], device));
        if device.is_none() {
            // With no device filter every remaining match has priority one.
            for i in by_app {
                visit(&self[i]);
            }
            return;
        }
        let mut candidates = by_app.chain(
            device
                .into_iter()
                .flat_map(|d| index.device(d))
                .filter(|&i| !has_app_filter(&self[i])),
        );
        // A single matching profile needs neither a heap allocation nor a sort.
        let Some(first) = candidates.next() else {
            return;
        };
        let Some(second) = candidates.next() else {
            visit(&self[first]);
            return;
        };
        let mut found = vec![first, second];
        found.extend(candidates);
        found.sort_unstable_by_key(|&i| (profile_specificity(&self[i]), i));

        for i in found {
            visit(&self[i]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        affects_scroll, affects_window, any_matches_per_app_profile_in, app_matches,
        device_matches, device_matches_scroll_profile_in,
    };
    use super::*;
    use crate::config::{Config, DeviceMatcher};

    fn mixed_rules(count: usize) -> Profiles {
        (0..count)
            .map(|i| {
                let group = (i / 16) as u32 % 4;
                MouseProfile {
                    device: DeviceMatcher {
                        vendor_id: (i & 1 != 0).then_some(group),
                        product_id: (i & 2 != 0).then_some(42 + group),
                    },
                    app_bundle_id: (i & 4 != 0).then(|| format!("org.example.{group}")),
                    app_name: (i & 8 != 0).then(|| format!("App {group}")),
                    line_count: (i % 3 != 0).then_some(1 + (i % 20) as u32),
                    button_map: (i % 5 == 0).then(|| [("3".into(), "ctrl+left".into())].into()),
                    ..MouseProfile::default()
                }
            })
            .collect::<Vec<_>>()
            .into()
    }

    #[test]
    fn indexed_visits_match_the_exhaustive_order_including_partial_filters() {
        let mut cfg = Config::default();
        for n in [
            0,
            1,
            MIN_INDEXED - 1,
            MIN_INDEXED,
            MIN_INDEXED + 1,
            129,
            512,
        ] {
            cfg.mouse.profiles = mixed_rules(n);
            let rules = &cfg.mouse.profiles;
            for bundle in [None, Some(0), Some(1), Some(6)] {
                for name in [None, Some(0), Some(1), Some(6)] {
                    let id = AppIdentity {
                        bundle_id: bundle.map(|k| format!("org.example.{k}")),
                        localized_name: name.map(|k| format!("App {k}")),
                    };
                    let app = (bundle.is_some() || name.is_some()).then_some(&id);
                    let any = rules
                        .iter()
                        .any(|p| has_app_filter(p) && affects_window(p) && app_matches(p, app));
                    assert_eq!(any_matches_per_app_profile_in(&cfg, app.into_iter()), any);
                    for dev in [
                        None,
                        Some((0, 42)),
                        Some((1, 42)),
                        Some((2, 44)),
                        Some((77, 44)),
                        Some((3, 88)),
                        Some((99, 99)),
                    ] {
                        if let Some(key) = dev {
                            let any = rules.iter().any(|p| {
                                has_device_filter(p) && affects_scroll(p) && device_matches(p, dev)
                            });
                            assert_eq!(device_matches_scroll_profile_in(&cfg, key), any);
                        }
                        // Compare identities (not just final merged values),
                        // so reordering and duplicate applications are visible.
                        let mut expected: Vec<_> =
                            rules.iter().filter(|p| matches(p, dev, app)).collect();
                        expected.sort_by_key(|p| profile_specificity(p));
                        let expected: Vec<_> =
                            expected.into_iter().map(std::ptr::from_ref).collect();
                        let mut actual = Vec::new();
                        rules.apply(dev, app, |p| actual.push(std::ptr::from_ref(p)));
                        assert_eq!(actual, expected, "rules={n} app={app:?} device={dev:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_index_is_never_serialized_and_edits_drop_it() {
        let mut cfg = Config::default();
        cfg.mouse.profiles = mixed_rules(64);
        let rules = &mut cfg.mouse.profiles;
        let before = toml::to_string(rules.first().unwrap()).unwrap();
        assert!(rules.index().is_some());
        let mut other = rules.clone();
        other[1].device.vendor_id = Some(9876);
        assert_eq!(
            other.index().unwrap().device((9876, 0)).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(rules.index().unwrap().device((9876, 0)).count(), 0);
        assert_eq!(toml::to_string(rules.first().unwrap()).unwrap(), before);
        let encoded = toml::to_string(&cfg).unwrap();
        assert!(!encoded.contains("indexed"));
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.mouse.profiles.len(), 64);
        assert!(decoded.mouse.profiles.indexed.get().is_none());
        assert_eq!(toml::to_string(&decoded).unwrap(), encoded);
        cfg.mouse.profiles.clear();
        assert!(cfg.mouse.profiles.index().is_none());
    }
}
