use crate::{collaboration_view, conversation_view::ThreadView, ui::documentation_aside_side};
use agent_settings::{
    AgentProfile, AgentProfileId, AgentSettings, AvailableProfiles, builtin_profiles,
};
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    Action, AnyElement, App, BackgroundExecutor, Context, DismissEvent, Empty, Entity, FocusHandle,
    Focusable, ForegroundExecutor, Hsla, SharedString, Stateful, Subscription, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use settings::{Settings as _, SettingsStore};
use std::{
    sync::atomic::Ordering,
    sync::{Arc, atomic::AtomicBool},
};
use ui::{
    ButtonLike, DocumentationAside, HighlightedLabel, LabelSize, ListItem, ListItemSpacing,
    PopoverMenu, PopoverMenuHandle, TintColor, Tooltip, prelude::*,
};
use workspace::ToggleWorktreeSecurity;

/// Trait for types that can provide and manage agent profiles
pub trait ProfileProvider {
    /// Get the current profile ID
    fn profile_id(&self, cx: &App) -> AgentProfileId;

    /// Set the profile ID
    fn set_profile(&self, profile_id: AgentProfileId, cx: &mut App);

    /// Check if profiles are supported in the current context (e.g. if the model that is selected has tool support)
    fn profiles_supported(&self, cx: &App) -> bool;

    /// Check if there is a model selected in the current context.
    fn model_selected(&self, cx: &App) -> bool;

    /// Set the profile the user picked and save it as the default for new
    /// threads. A thread-only pick makes the thread thread-only, which saves
    /// nothing.
    fn pick_profile(&self, profile_id: AgentProfileId, thread_only: bool, cx: &mut App);

    /// Whether the current workspace is restricted (has untrusted worktrees).
    ///
    /// In a restricted workspace, profiles that enable tools forbidden in
    /// restricted mode are flagged, and the active built-in `write`/`plan`
    /// profiles are downgraded to `minimal`.
    fn is_restricted(&self, _cx: &App) -> bool {
        false
    }

    /// Whether the active profile has been downgraded to `minimal` because the
    /// workspace is restricted (i.e. the user selected `write`/`plan`, but those
    /// profiles aren't honored while restricted).
    fn profile_downgraded(&self, _cx: &App) -> bool {
        false
    }
}

const TEAM_MODE: &str = "native-team";

pub(crate) fn mode_icon(mode: &str) -> IconName {
    match mode {
        "write" | "agent" => IconName::AgentMode,
        "plan" => IconName::PlanMode,
        "debug" => IconName::Debug,
        "multitask" | TEAM_MODE => IconName::MultitaskMode,
        _ => IconName::UserRoundPen,
    }
}

fn emphasized_text_color(color: Hsla, cx: &App) -> Hsla {
    color.blend(cx.theme().colors().text.opacity(1.0))
}

/// A mode picker row, shared so other agents' modes look like the native profiles.
pub(crate) fn mode_picker_row(
    id: impl Into<ElementId>,
    mode: &str,
    label: HighlightedLabel,
    selected: bool,
    end_slot: impl IntoElement,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(id)
        .mx_1()
        .rounded(rems_from_px(4.))
        .overflow_hidden()
        .when(selected, |this| {
            this.bg(cx.theme().colors().ghost_element_hover)
        })
        .child(
            ListItem::new(SharedString::from(mode.to_string()))
                .selectable(false)
                .spacing(ListItemSpacing::Dense)
                .height(rems_from_px(32.))
                .toggle_state(selected)
                .start_slot(
                    Icon::new(mode_icon(mode))
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    label
                        .size(LabelSize::Custom(rems_from_px(15.)))
                        .color(Color::Custom(emphasized_text_color(
                            Color::Muted.color(cx),
                            cx,
                        ))),
                )
                .end_slot(end_slot),
        )
}

pub(crate) fn mode_trigger(
    id: impl Into<ElementId>,
    label: SharedString,
    mode: &str,
    is_open: bool,
    show_warning: bool,
    cx: &App,
) -> ButtonLike {
    let (color, background) = match mode {
        "plan" => (Color::Warning, cx.theme().status().warning.opacity(0.18)),
        TEAM_MODE => (Color::Accent, cx.theme().colors().text_accent.opacity(0.12)),
        "write" | "agent" => (Color::Muted, cx.theme().colors().text_muted.opacity(0.12)),
        _ => (Color::Muted, cx.theme().colors().element_background),
    };
    let hover_text_color = emphasized_text_color(color.color(cx), cx);
    let is_agent = matches!(mode, "write" | "agent");
    let is_standard_mode = is_agent || mode == TEAM_MODE;
    let icon_color = if is_agent {
        Color::Custom(cx.theme().colors().text_muted.opacity(0.7))
    } else {
        color
    };

    ButtonLike::new(id)
        .aria_label(label.clone())
        .aria_expanded(is_open)
        .size(ButtonSize::None)
        .auto_height()
        .style(ButtonStyle::Transparent)
        .child(
            h_flex()
                .gap_1()
                .px_2()
                .rounded_full()
                .bg(background)
                .when(is_standard_mode, |this| {
                    this.min_w(rems_from_px(88.))
                        .min_h(rems_from_px(21.))
                        .justify_center()
                })
                .child(
                    Icon::new(mode_icon(mode))
                        .size(if is_agent {
                            IconSize::Small
                        } else if mode == "plan" {
                            IconSize::XSmall
                        } else {
                            IconSize::Indicator
                        })
                        .color(icon_color),
                )
                .child(
                    div()
                        .id("mode-trigger-label")
                        .min_w_0()
                        .flex_shrink_1()
                        .overflow_x_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(rems_from_px(15.))
                        .text_color(color.color(cx))
                        .group_hover("", |style| style.text_color(hover_text_color))
                        .child(label),
                )
                .when(show_warning, |this| {
                    this.child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::XSmall)
                            .color(Color::Warning),
                    )
                })
                .child(
                    Icon::new(if is_open {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .size(IconSize::XSmall)
                    .color(color),
                ),
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NativeMode {
    Profile(AgentProfileId),
    Team,
}

impl NativeMode {
    fn as_str(&self) -> &str {
        match self {
            Self::Profile(id) => id.as_str(),
            Self::Team => TEAM_MODE,
        }
    }
}

#[derive(Clone)]
struct ProfileSource {
    provider: Arc<dyn ProfileProvider>,
    owner: Option<WeakEntity<ThreadView>>,
}

impl ProfileSource {
    fn owner(&self) -> Option<Entity<ThreadView>> {
        self.owner.as_ref()?.upgrade()
    }

    fn mode(&self, cx: &App) -> NativeMode {
        if !self.provider.profile_downgraded(cx)
            && self.owner().is_some_and(|owner| owner.read(cx).team_selected(cx))
        {
            NativeMode::Team
        } else {
            NativeMode::Profile(self.provider.profile_id(cx))
        }
    }

    fn mode_switch_blocker(&self, cx: &App) -> Option<&'static str> {
        self.owner()?.read(cx).mode_switch_blocker(cx)
    }
}

pub struct ProfileSelector {
    profiles: AvailableProfiles,
    pending_refresh: bool,
    source: ProfileSource,
    picker: Option<Entity<Picker<ProfilePickerDelegate>>>,
    picker_handle: PopoverMenuHandle<Picker<ProfilePickerDelegate>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ProfileSelector {
    pub fn new(
        provider: Arc<dyn ProfileProvider>,
        owner: Option<WeakEntity<ThreadView>>,
        focus_handle: FocusHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings_subscription = cx.observe_global::<SettingsStore>(move |this, cx| {
            this.pending_refresh = true;
            cx.notify();
        });

        Self {
            profiles: AgentProfile::available_profiles(cx),
            pending_refresh: false,
            source: ProfileSource { provider, owner },
            picker: None,
            picker_handle: PopoverMenuHandle::default(),
            focus_handle,
            _subscriptions: vec![settings_subscription],
        }
    }

    pub fn menu_handle(&self) -> PopoverMenuHandle<Picker<ProfilePickerDelegate>> {
        self.picker_handle.clone()
    }

    pub fn cycle_profile(&mut self, cx: &mut Context<Self>) {
        if !self.source.provider.profiles_supported(cx) {
            return;
        }
        let current = self.source.provider.profile_id(cx);
        let profiles = AgentProfile::available_profiles(cx);
        let available: Vec<_> = PROFILE_ORDER
            .into_iter()
            .map(|id| AgentProfileId(id.into()))
            .filter(|id| profiles.contains_key(id))
            .collect();
        let next = available.iter().position(|id| id == &current)
            .and_then(|index| available.get(index + 1))
            .or_else(|| available.first());
        if let Some(id) = next {
            self.source.provider.set_profile(id.clone(), cx);
            cx.notify();
        }
    }

    fn ensure_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Picker<ProfilePickerDelegate>> {
        let picker = if let Some(picker) = self.picker.clone() {
            picker
        } else {
            let delegate = ProfilePickerDelegate::new(
                self.source.clone(),
                self.profiles.clone(),
                cx.foreground_executor().clone(),
                cx.background_executor().clone(),
                cx,
            );

            let picker = cx.new(|cx| {
                Picker::nonsearchable_uniform_list(delegate, window, cx)
                    .show_scrollbar(true)
                    .initial_width(rems(12.))
                    .popover()
            });

            self._subscriptions
                .push(cx.observe(&picker, |_, _, cx| cx.notify()));
            self.picker = Some(picker.clone());
            picker
        };

        if self.pending_refresh {
            let profiles = AgentProfile::available_profiles(cx);
            self.profiles = profiles.clone();
            picker.update(cx, |picker, cx| {
                let query = picker.query(cx);
                picker
                    .delegate
                    .refresh_profiles(profiles.clone(), query, cx);
            });
            self.pending_refresh = false;
        }

        // The thread's profile can change without a pick, and the highlighted
        // row is what Enter picks when the picker opens, so it has to be in view.
        if !self.picker_handle.is_deployed() {
            let mode = self.source.mode(cx);
            picker.update(cx, |picker, cx| {
                let index = picker.delegate.index_of_mode(&mode).unwrap_or(0);
                if index != picker.delegate.selected_index {
                    picker.set_selected_index(index, None, true, window, cx);
                }
            });
        }

        picker
    }
}

impl Focusable for ProfileSelector {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(picker) = &self.picker {
            picker.focus_handle(cx)
        } else {
            self.focus_handle.clone()
        }
    }
}

impl Render for ProfileSelector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.source.mode(cx);
        if mode != NativeMode::Team && !self.source.provider.model_selected(cx) {
            return Empty.into_any_element();
        }

        if mode != NativeMode::Team && !self.source.provider.profiles_supported(cx) {
            return Button::new("tools-not-supported-button", "工具不支持")
                .disabled(true)
                .label_size(LabelSize::Small)
                .color(Color::Muted)
                .tooltip(Tooltip::text("此模型不支持工具。"))
                .into_any_element();
        }

        let picker = self.ensure_picker(window, cx);

        let settings = AgentSettings::get_global(cx);
        let profile_id = self.source.provider.profile_id(cx);
        let selected_profile = match &mode {
            NativeMode::Team => "Team".into(),
            NativeMode::Profile(id) if id.as_str() == builtin_profiles::MINIMAL => {
                if self.source.provider.profile_downgraded(cx) {
                    "受限模式".into()
                } else if agent_settings::AgentProfileSettings::is_unmodified_default(id, cx) {
                    "无工具".into()
                } else {
                    settings.profiles.get(id).map(|p| p.name.clone()).unwrap_or_else(|| "旧配置".into())
                }
            }
            NativeMode::Profile(id) => settings.profiles.get(id)
                .map(|profile| profile.name.clone()).unwrap_or_else(|| "未知".into()),
        };

        // Warn when the active profile is affected by a restricted workspace:
        // either it was downgraded to `minimal`, or it still enables tools that
        // are forbidden while restricted.
        let show_warning = self.source.provider.is_restricted(cx)
            && (self.source.provider.profile_downgraded(cx)
                || !ProfilePickerDelegate::restricted_forbidden_tools(&profile_id, cx).is_empty());

        let trigger_button = mode_trigger(
            "profile-selector",
            selected_profile,
            mode.as_str(),
            self.picker_handle.is_deployed(),
            show_warning,
            cx,
        );

        if let Some(reason) = self.source.mode_switch_blocker(cx) {
            return trigger_button.disabled(true)
                .tooltip(Tooltip::text(reason))
                .into_any_element();
        }

        let owner = self.source.owner.clone();
        PopoverMenu::new("popover-menu")
            .trigger_on_mouse_down(trigger_button)
            .anchor(gpui::Anchor::BottomLeft)
            .with_handle(self.picker_handle.clone())
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            })
            .menu(move |window, cx| {
                if let Some(owner) = owner.clone() {
                    // The keyboard action opens this menu inside a ThreadView update.
                    window.defer(cx, move |_, cx| {
                        if let Some(owner) = owner.upgrade() {
                            owner.update(cx, |view, cx| collaboration_view::refresh(view, false, cx));
                        }
                    });
                }
                Some(picker.clone())
            })
            .into_any_element()
    }
}

const PROFILE_ORDER: [&str; 2] = [builtin_profiles::WRITE, builtin_profiles::PLAN];

#[derive(Clone)]
struct ProfileCandidate {
    mode: NativeMode,
    name: SharedString,
}

#[derive(Clone)]
struct ProfileMatchEntry {
    candidate_index: usize,
    positions: Vec<usize>,
}

pub struct ProfilePickerDelegate {
    source: ProfileSource,
    foreground: ForegroundExecutor,
    background: BackgroundExecutor,
    candidates: Vec<ProfileCandidate>,
    string_candidates: Arc<Vec<StringMatchCandidate>>,
    filtered_entries: Vec<ProfileMatchEntry>,
    selected_index: usize,
    hovered_index: Option<usize>,
    query: String,
    cancel: Option<Arc<AtomicBool>>,
}

impl ProfilePickerDelegate {
    fn new(
        source: ProfileSource,
        profiles: AvailableProfiles,
        foreground: ForegroundExecutor,
        background: BackgroundExecutor,
        cx: &mut Context<ProfileSelector>,
    ) -> Self {
        let candidates = Self::candidates_from(profiles, source.owner.is_some());
        let string_candidates = Arc::new(Self::string_candidates(&candidates));
        let filtered_entries = Self::entries_from_candidates(&candidates);

        let mut this = Self {
            source,
            foreground,
            background,
            candidates,
            string_candidates,
            filtered_entries,
            selected_index: 0,
            hovered_index: None,
            query: String::new(),
            cancel: None,
        };

        this.selected_index = this
            .index_of_mode(&this.source.mode(cx))
            .unwrap_or(0);

        this
    }

    fn refresh_profiles(
        &mut self,
        profiles: AvailableProfiles,
        query: String,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.candidates = Self::candidates_from(profiles, self.source.owner.is_some());
        self.string_candidates = Arc::new(Self::string_candidates(&self.candidates));
        self.query = query;

        if self.query.is_empty() {
            self.filtered_entries = Self::entries_from_candidates(&self.candidates);
        } else {
            let matches = self.search_blocking(&self.query);
            self.filtered_entries = self.entries_from_matches(matches);
        }

        self.selected_index = self
            .index_of_mode(&self.source.mode(cx))
            .unwrap_or(0);
        cx.notify();
    }

    fn candidates_from(profiles: AvailableProfiles, include_team: bool) -> Vec<ProfileCandidate> {
        let mut candidates = Vec::new();
        for profile in PROFILE_ORDER {
            let id = AgentProfileId(profile.into());
            if let Some(name) = profiles.get(&id) {
                candidates.push(ProfileCandidate { mode: NativeMode::Profile(id), name: name.clone() });
            }
        }
        if include_team && profiles.contains_key(&AgentProfileId(builtin_profiles::WRITE.into())) {
            candidates.push(ProfileCandidate { mode: NativeMode::Team, name: "Team".into() });
        }
        candidates
    }

    fn string_candidates(candidates: &[ProfileCandidate]) -> Vec<StringMatchCandidate> {
        candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| StringMatchCandidate::new(index, candidate.name.as_ref()))
            .collect()
    }

    /// Tools enabled by a profile that are forbidden while the workspace is
    /// restricted. Returns an empty list for profiles that are safe to use.
    fn restricted_forbidden_tools(profile_id: &AgentProfileId, cx: &App) -> Vec<SharedString> {
        let Some(profile) = AgentSettings::get_global(cx).profiles.get(profile_id) else {
            return Vec::new();
        };
        profile
            .tools
            .iter()
            .filter(|(name, enabled)| {
                **enabled && !agent::tool_allowed_in_restricted_mode(name.as_ref())
            })
            .map(|(name, _)| SharedString::from(name.to_string()))
            .collect()
    }

    fn unavailable(&self, candidate: &ProfileCandidate, cx: &App) -> Option<String> {
        if candidate.mode != NativeMode::Team { return None; }
        self.source.owner()?.read(cx).team_unavailable_reason(cx)
    }

    fn forbidden_tools(&self, candidate: &ProfileCandidate, cx: &App) -> Vec<SharedString> {
        match &candidate.mode {
            NativeMode::Profile(id) if self.source.provider.is_restricted(cx) => {
                Self::restricted_forbidden_tools(id, cx)
            }
            _ => Vec::new(),
        }
    }

    fn documentation(candidate: &ProfileCandidate) -> Option<&'static str> {
        match candidate.mode.as_str() {
            builtin_profiles::WRITE => Some("回答问题、分析代码并自主完成任务。"),
            TEAM_MODE => Some("多个智能体共享进度、分工编辑并交付一份结果。"),
            builtin_profiles::PLAN => Some("先调研并制定实施计划。"),
            _ => None,
        }
    }

    fn entries_from_candidates(candidates: &[ProfileCandidate]) -> Vec<ProfileMatchEntry> {
        (0..candidates.len())
            .map(|candidate_index| ProfileMatchEntry {
                candidate_index,
                positions: Vec::new(),
            })
            .collect()
    }

    fn entries_from_matches(&self, matches: Vec<StringMatch>) -> Vec<ProfileMatchEntry> {
        matches
            .into_iter()
            .filter(|mat| self.candidates.get(mat.candidate_id).is_some())
            .map(|mat| ProfileMatchEntry {
                candidate_index: mat.candidate_id,
                positions: mat.positions,
            })
            .collect()
    }

    fn index_of_mode(&self, mode: &NativeMode) -> Option<usize> {
        self.filtered_entries.iter().position(|entry| {
            self.candidates
                .get(entry.candidate_index)
                .is_some_and(|candidate| &candidate.mode == mode)
        })
    }

    fn search_blocking(&self, query: &str) -> Vec<StringMatch> {
        if query.is_empty() {
            return self
                .string_candidates
                .iter()
                .map(|candidate| StringMatch {
                    candidate_id: candidate.id,
                    score: 0.0,
                    positions: Vec::new(),
                    string: candidate.string.clone(),
                })
                .collect();
        }

        let cancel_flag = AtomicBool::new(false);

        self.foreground.block_on(match_strings(
            self.string_candidates.as_ref(),
            query,
            false,
            true,
            100,
            &cancel_flag,
            self.background.clone(),
        ))
    }
}

impl PickerDelegate for ProfilePickerDelegate {
    type ListItem = AnyElement;

    fn container_background(&self, cx: &App) -> Option<gpui::Hsla> {
        Some(crate::conversation_view::ThreadView::chat_surface_bg(cx))
    }

    fn container_corner_radius(&self) -> Option<gpui::Rems> {
        Some(rems_from_px(6.))
    }

    fn container_border_color(&self, cx: &App) -> Option<gpui::Hsla> {
        Some(cx.theme().colors().border.opacity(0.75))
    }

    fn name() -> &'static str {
        "模式选择器"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "搜索配置…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        let text = if self.candidates.is_empty() {
            "无配置。".into()
        } else {
            "No profiles match your search.".into()
        };
        Some(text)
    }

    fn match_count(&self) -> usize {
        self.filtered_entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_entries.len().saturating_sub(1));
        cx.notify();
    }

    fn can_select(&self, ix: usize, _window: &mut Window, cx: &mut Context<Picker<Self>>) -> bool {
        self.filtered_entries.get(ix)
            .and_then(|entry| self.candidates.get(entry.candidate_index))
            .is_some_and(|candidate| self.source.mode_switch_blocker(cx).is_none() && self.unavailable(candidate, cx).is_none())
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if query.is_empty() {
            self.query.clear();
            self.filtered_entries = Self::entries_from_candidates(&self.candidates);
            self.selected_index = self
                .index_of_mode(&self.source.mode(cx))
                .unwrap_or(0);
            cx.notify();
            return Task::ready(());
        }

        if let Some(prev) = &self.cancel {
            prev.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());

        let string_candidates = self.string_candidates.clone();
        let background = self.background.clone();
        let source = self.source.clone();
        self.query = query.clone();

        let cancel_for_future = cancel;

        cx.spawn_in(window, async move |this, cx| {
            let matches = match_strings(
                string_candidates.as_ref(),
                &query,
                false,
                true,
                100,
                cancel_for_future.as_ref(),
                background,
            )
            .await;

            this.update_in(cx, |this, _, cx| {
                if this.delegate.query != query {
                    return;
                }

                this.delegate.filtered_entries = this.delegate.entries_from_matches(matches);
                this.delegate.selected_index = this
                    .delegate
                    .index_of_mode(&source.mode(cx))
                    .unwrap_or(0);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if !self.can_select(self.selected_index, window, cx) {
            return;
        }
        let Some(candidate) = self.filtered_entries.get(self.selected_index)
            .and_then(|entry| self.candidates.get(entry.candidate_index)) else { return };
        let mode = candidate.mode.clone();
        cx.emit(DismissEvent);
        if let Some(owner) = &self.source.owner {
            if let Some(owner) = owner.upgrade() {
                owner.update(cx, |view, cx| view.pick_native_mode(mode, secondary, window, cx));
            }
        } else if let NativeMode::Profile(id) = mode {
            self.source.provider.pick_profile(id, secondary, cx);
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.defer_in(window, |picker, window, cx| {
            picker.set_query("", window, cx);
        });
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.filtered_entries.get(ix)?;
        let candidate = self.candidates.get(entry.candidate_index)?;
        let is_active = self.source.mode(cx) == candidate.mode;
        let has_documentation = Self::documentation(candidate).is_some();
        let unavailable = self.unavailable(candidate, cx);
        let has_warning = !self.forbidden_tools(candidate, cx).is_empty();
        // The warning details are merged into the documentation aside,
        // so hovering either the row or the icon shows a single popup.
        let track_hover = has_documentation || has_warning;

        Some(
            mode_picker_row(
                ("profile-picker-item", ix),
                candidate.mode.as_str(),
                HighlightedLabel::new(candidate.name.clone(), entry.positions.clone()),
                selected,
                h_flex()
                    .gap_1()
                    .pr_1()
                    .when(has_warning, |this| {
                        this.child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                    })
                    .when(is_active, |this| {
                        this.child(
                            Icon::new(IconName::Check)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    }),
                cx,
            )
            .aria_label(candidate.name.clone())
            .aria_selected(is_active)
            .when_some(unavailable, |row, reason| row.opacity(0.5).aria_description(reason))
            .when(track_hover, |this| {
                this.on_hover(cx.listener(move |picker, hovered, _, cx| {
                    if *hovered {
                        picker.delegate.hovered_index = Some(ix);
                    } else if picker.delegate.hovered_index == Some(ix) {
                        picker.delegate.hovered_index = None;
                    }
                    cx.notify();
                }))
            })
            .into_any_element(),
        )
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<DocumentationAside> {
        use std::rc::Rc;

        let hovered_index = self.hovered_index?;
        let entry = self.filtered_entries.get(hovered_index)?;
        let candidate = self.candidates.get(entry.candidate_index)?;
        let description = self.unavailable(candidate, cx)
            .or_else(|| Self::documentation(candidate).map(str::to_owned));
        let forbidden_tools = self.forbidden_tools(candidate, cx);

        // Nothing to show: no description and no restricted-tool warning.
        if description.is_none() && forbidden_tools.is_empty() {
            return None;
        }

        let side = documentation_aside_side(cx);

        Some(DocumentationAside {
            side,
            render: Rc::new(move |cx| {
                v_flex()
                    .gap_1p5()
                    .when_some(description.clone(), |this, description| {
                        this.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .line_height_style(LineHeightStyle::UiLabel),
                        )
                    })
                    .when(!forbidden_tools.is_empty(), |this| {
                        this.when(description.is_some(), |this| {
                            this.child(
                                div()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant),
                            )
                        })
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Icon::new(IconName::Warning)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                        .child(
                                            Label::new("受限模式下已禁用")
                                                .size(LabelSize::Small),
                                        ),
                                )
                                .children(forbidden_tools.iter().map(|tool| {
                                    Label::new(format!("• {tool}"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                })),
                        )
                    })
                    .into_any_element()
            }),
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.hovered_index
    }

    fn render_footer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<gpui::AnyElement> {
        if !self.source.provider.is_restricted(cx) {
            return None;
        }

        Some(
            h_flex()
                .w_full()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .p_1p5()
                .child(
                    Button::new("restricted-mode", "受限模式")
                        .full_width()
                        .style(ButtonStyle::Tinted(TintColor::Warning))
                        .color(Color::Warning)
                        .start_icon(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .tooltip(Tooltip::text("部分工具已禁用。点击查看信任设置。"))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(ToggleWorktreeSecurity.boxed_clone(), cx);
                        }),
                )
                .into_any(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn fuzzy_filter_returns_no_results(cx: &mut TestAppContext) {
        let candidates = vec![ProfileCandidate {
            mode: NativeMode::Profile(AgentProfileId("write".into())),
            name: SharedString::from("Write"),
        }];

        cx.update(|cx| {
            let delegate = ProfilePickerDelegate {
                source: ProfileSource {
                    provider: Arc::new(TestProfileProvider::new(AgentProfileId("write".into()))),
                    owner: None,
                },
                foreground: cx.foreground_executor().clone(),
                background: cx.background_executor().clone(),
                candidates,
                string_candidates: Arc::new(Vec::new()),
                filtered_entries: Vec::new(),
                selected_index: 0,
                hovered_index: None,
                query: String::new(),
                cancel: None,
            };

            let matches = Vec::new(); // No matches
            let _entries = delegate.entries_from_matches(matches);
        });
    }

    #[gpui::test]
    fn active_profile_selection_logic_works(cx: &mut TestAppContext) {
        let candidates = vec![
            ProfileCandidate {
                mode: NativeMode::Profile(AgentProfileId("write".into())),
                name: SharedString::from("Agent"),
            },
            ProfileCandidate {
                mode: NativeMode::Profile(AgentProfileId("plan".into())),
                name: SharedString::from("Plan"),
            },
        ];

        cx.update(|cx| {
            let delegate = ProfilePickerDelegate {
                source: ProfileSource {
                    provider: Arc::new(TestProfileProvider::new(AgentProfileId("write".into()))),
                    owner: None,
                },
                foreground: cx.foreground_executor().clone(),
                background: cx.background_executor().clone(),
                candidates,
                string_candidates: Arc::new(Vec::new()),
                hovered_index: None,
                filtered_entries: vec![
                    ProfileMatchEntry {
                        candidate_index: 0,
                        positions: Vec::new(),
                    },
                    ProfileMatchEntry {
                        candidate_index: 1,
                        positions: Vec::new(),
                    },
                ],
                selected_index: 0,
                query: String::new(),
                cancel: None,
            };

            // Active profile should be found at index 0
            let active_index = delegate.index_of_mode(&NativeMode::Profile(AgentProfileId("write".into())));
            assert_eq!(active_index, Some(0));
        });
    }

    #[gpui::test]
    fn highlighted_row_tracks_profile_changes_outside_the_picker(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let provider = Arc::new(TestProfileProvider::new(AgentProfileId("write".into())));
        let window_handle = cx.add_window({
            let provider = provider.clone();
            move |_window, cx| ProfileSelector::new(provider, None, cx.focus_handle(), cx)
        });
        let mut cx = gpui::VisualTestContext::from_window(window_handle.into(), cx);
        let open_and_close = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                window_handle
                    .update(cx, |selector, window, cx| {
                        selector.menu_handle().toggle(window, cx);
                    })
                    .unwrap();
                cx.run_until_parked();
            }
        };
        let highlighted_profile_and_scroll_top = |cx: &mut gpui::VisualTestContext| {
            window_handle
                .update(cx, |selector, _window, cx| {
                    let picker = selector.picker.as_ref().unwrap().read(cx);
                    let delegate = &picker.delegate;
                    let mode = delegate.filtered_entries.get(delegate.selected_index)
                        .and_then(|entry| delegate.candidates.get(entry.candidate_index))
                        .map(|candidate| candidate.mode.clone());
                    (mode, picker.logical_scroll_top_index())
                })
                .unwrap()
        };

        open_and_close(&mut cx);
        assert_eq!(
            highlighted_profile_and_scroll_top(&mut cx),
            (Some(NativeMode::Profile(AgentProfileId("write".into()))), 0)
        );

        let last_profile_id = AgentProfileId("plan".into());
        *provider.profile_id.lock() = last_profile_id.clone();
        window_handle
            .update(&mut cx, |_selector, _window, cx| cx.notify())
            .unwrap();
        cx.run_until_parked();

        open_and_close(&mut cx);
        let (mode, _) = highlighted_profile_and_scroll_top(&mut cx);
        assert_eq!(mode, Some(NativeMode::Profile(last_profile_id)));
    }

    struct TestProfileProvider {
        profile_id: parking_lot::Mutex<AgentProfileId>,
        has_model: bool,
    }

    impl TestProfileProvider {
        fn new(profile_id: AgentProfileId) -> Self {
            Self {
                profile_id: parking_lot::Mutex::new(profile_id),
                has_model: true,
            }
        }
    }

    impl ProfileProvider for TestProfileProvider {
        fn profile_id(&self, _cx: &App) -> AgentProfileId {
            self.profile_id.lock().clone()
        }

        fn set_profile(&self, _profile_id: AgentProfileId, _cx: &mut App) {}

        fn profiles_supported(&self, _cx: &App) -> bool {
            true
        }

        fn model_selected(&self, _cx: &App) -> bool {
            self.has_model
        }

        fn pick_profile(&self, _profile_id: AgentProfileId, _thread_only: bool, _cx: &mut App) {}
    }
}
