use collections::{HashMap, HashSet};
use gpui::{AnyWindowHandle, App, EntityId, Global};

use crate::agent_panel::TerminalId;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum BadgeSource {
    Thread(EntityId),
    Terminal(TerminalId),
}

/// Agent threads that finished or are waiting on the user but haven't been
/// seen yet, grouped by window. Each window's taskbar badge shows its count.
#[derive(Default)]
pub(crate) struct AgentBadge {
    sources: HashMap<AnyWindowHandle, HashSet<BadgeSource>>,
}

impl Global for AgentBadge {}

impl AgentBadge {
    pub(crate) fn add(window: AnyWindowHandle, source: BadgeSource, cx: &mut App) {
        if cx
            .default_global::<Self>()
            .sources
            .entry(window)
            .or_default()
            .insert(source)
        {
            Self::sync(window, cx);
        }
    }

    pub(crate) fn remove(source: BadgeSource, cx: &mut App) {
        let mut changed_windows = Vec::new();
        cx.default_global::<Self>()
            .sources
            .retain(|window, sources| {
                if sources.remove(&source) {
                    changed_windows.push(*window);
                }
                !sources.is_empty()
            });
        for window in changed_windows {
            Self::sync(window, cx);
        }
    }

    pub(crate) fn contains(source: BadgeSource, cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|badge| {
            badge
                .sources
                .values()
                .any(|sources| sources.contains(&source))
        })
    }

    /// Number of badged threads across all windows.
    #[cfg(test)]
    pub(crate) fn total(cx: &App) -> usize {
        cx.try_global::<Self>()
            .map_or(0, |badge| badge.sources.values().map(HashSet::len).sum())
    }

    /// Deferred because callers are often inside an update of `window` itself.
    fn sync(window: AnyWindowHandle, cx: &mut App) {
        cx.defer(move |cx| {
            let count = cx
                .try_global::<Self>()
                .and_then(|badge| badge.sources.get(&window))
                .map_or(0, HashSet::len);
            window
                .update(cx, |_, window, _| window.set_badge_count(count))
                .ok();
        });
    }
}
