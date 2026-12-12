use std::any::TypeId;
use std::sync::Arc;

use fs::Fs;
use gpui::{App, BorrowAppContext, Subscription};
use settings::{Settings, SettingsStore, update_settings_file};

use crate::{FeatureFlag, FeatureFlagValue, FeatureFlagsSettings};

pub struct FeatureFlagDescriptor {
    pub name: &'static str,
    pub variants: fn() -> Vec<FeatureFlagVariant>,
    pub on_variant_key: fn() -> &'static str,
    pub default_variant_key: fn() -> &'static str,
    pub enabled_for_all: fn() -> bool,
    pub type_id: fn() -> TypeId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeatureFlagVariant {
    pub override_key: &'static str,
    pub label: &'static str,
}

inventory::collect!(FeatureFlagDescriptor);

#[doc(hidden)]
pub mod __private {
    pub use inventory;
}

#[macro_export]
macro_rules! register_feature_flag {
    ($flag:ty) => {
        $crate::__private::inventory::submit! {
            $crate::FeatureFlagDescriptor {
                name: <$flag as $crate::FeatureFlag>::NAME,
                variants: || <<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::all_variants()
                    .iter().map(|v| $crate::FeatureFlagVariant {
                        override_key: <<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::override_key(v),
                        label: <<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::label(v),
                    }).collect(),
                on_variant_key: || <<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::override_key(
                    &<<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::on_variant()),
                default_variant_key: || <<$flag as $crate::FeatureFlag>::Value as $crate::FeatureFlagValue>::override_key(
                    &<<$flag as $crate::FeatureFlag>::Value as ::std::default::Default>::default()),
                enabled_for_all: <$flag as $crate::FeatureFlag>::enabled_for_all,
                type_id: || std::any::TypeId::of::<$flag>(),
            }
        }
    };
}

#[derive(Default)]
pub struct FeatureFlagStore {
    _settings_subscription: Option<Subscription>,
}

impl FeatureFlagStore {
    pub fn init(cx: &mut App) {
        let subscription = cx.observe_global::<SettingsStore>(|cx| {
            cx.update_default_global::<FeatureFlagStore, _>(|_, _| {});
        });
        cx.update_default_global::<FeatureFlagStore, _>(|store, _| {
            store._settings_subscription = Some(subscription);
        });
    }

    pub fn known_flags() -> impl Iterator<Item = &'static FeatureFlagDescriptor> {
        let mut seen = collections::HashSet::default();
        inventory::iter::<FeatureFlagDescriptor>().filter(move |d| seen.insert((d.type_id)()))
    }

    pub fn overrides_enabled(&self) -> bool {
        cfg!(debug_assertions)
    }

    pub fn override_for<'a>(flag_name: &str, cx: &'a App) -> Option<&'a str> {
        FeatureFlagsSettings::get_global(cx).overrides.get(flag_name).map(String::as_str)
    }

    pub fn set_override(flag_name: &str, override_key: String, fs: Arc<dyn Fs>, cx: &App) {
        let flag_name = flag_name.to_owned();
        update_settings_file(fs, cx, move |content, _| {
            content.feature_flags.get_or_insert_default().insert(flag_name, override_key);
        });
    }

    pub fn clear_override(flag_name: &str, fs: Arc<dyn Fs>, cx: &App) {
        let flag_name = flag_name.to_owned();
        update_settings_file(fs, cx, move |content, _| {
            if let Some(map) = content.feature_flags.as_mut() { map.remove(&flag_name); }
        });
    }

    pub fn try_flag_value<T: FeatureFlag>(&self, cx: &App) -> Option<T::Value> {
        if T::enabled_for_all() { return Some(T::Value::on_variant()); }
        if self.overrides_enabled() {
            if let Some(key) = FeatureFlagsSettings::get_global(cx).overrides.get(T::NAME) {
                return variant_from_key::<T::Value>(key);
            }
        }
        None
    }

    pub fn has_flag<T: FeatureFlag>(&self, cx: &App) -> bool {
        self.try_flag_value::<T>(cx).is_some_and(|v| v == T::Value::on_variant())
    }

    pub fn resolved_key(&self, descriptor: &FeatureFlagDescriptor, cx: &App) -> &'static str {
        if (descriptor.enabled_for_all)() { return (descriptor.on_variant_key)(); }
        if self.overrides_enabled() {
            if let Some(requested) = FeatureFlagsSettings::get_global(cx).overrides.get(descriptor.name) {
                if let Some(variant) = (descriptor.variants)().into_iter().find(|v| v.override_key == requested.as_str()) {
                    return variant.override_key;
                }
            }
        }
        (descriptor.default_variant_key)()
    }

    pub fn is_forced_on(descriptor: &FeatureFlagDescriptor) -> bool { (descriptor.enabled_for_all)() }

    pub fn has_flag_default<T: FeatureFlag>() -> bool {
        T::enabled_for_all()
    }
}

fn variant_from_key<V: FeatureFlagValue>(key: &str) -> Option<V> {
    V::all_variants().iter().find(|v| v.override_key() == key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EnumFeatureFlag, FeatureFlag, PresenceFlag};
    use gpui::UpdateGlobal;
    use settings::SettingsStore;

    struct DemoFlag;
    impl FeatureFlag for DemoFlag {
        const NAME: &'static str = "demo";
        type Value = PresenceFlag;
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug, EnumFeatureFlag)]
    enum Intensity { #[default] Low, High }
    struct IntensityFlag;
    impl FeatureFlag for IntensityFlag {
        const NAME: &'static str = "intensity";
        type Value = Intensity;
        fn enabled_for_all() -> bool { true }
    }

    fn init_settings_store(cx: &mut App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        SettingsStore::update_global(cx, |store, _| store.register_setting::<FeatureFlagsSettings>());
    }

    fn set_override(name: &str, value: &str, cx: &mut App) {
        SettingsStore::update_global(cx, |store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |content| {
                content.feature_flags.get_or_insert_default().insert(name.to_string(), value.to_string());
            });
        });
    }

    #[gpui::test]
    fn enabled_for_all_wins_over_override(cx: &mut App) {
        init_settings_store(cx);
        set_override("intensity", "high", cx);
        assert!(FeatureFlagStore::default().has_flag::<IntensityFlag>(cx));
    }

    #[gpui::test]
    fn override_selects_variant(cx: &mut App) {
        init_settings_store(cx);
        set_override("demo", "on", cx);
        let mut store = FeatureFlagStore::default();
        assert!(store.has_flag::<DemoFlag>(cx));
    }
}
