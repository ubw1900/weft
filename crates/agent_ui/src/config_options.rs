use std::{cell::RefCell, rc::Rc, sync::Arc};

use acp_thread::{AcpThread, AgentSessionConfigOptions};
use agent_client_protocol::v2::schema as acp;
use agent_servers::{AgentServer, AntigravityConfigOptions, AntigravityModelCatalog};
use anyhow::{Context as _, Result, anyhow};

use collections::{HashMap, HashSet};
use fs::Fs;
use fuzzy_nucleo::StringMatchCandidate;
use gpui::{
    App, BackgroundExecutor, Context, DismissEvent, Entity, FocusHandle, Focusable as _, Hsla,
    Subscription, Task, WeakEntity, Window, prelude::*,
};
use language_model::LanguageModelEffortLevel;
use language_model_selector::effort_slider;
use menu::SelectParent;
use picker::popover_menu::PickerPopoverMenu;
use picker::{Picker, PickerDelegate};
use settings::{AgentConfigOptionValue, SettingsStore};
use ui::{
    ContextMenu, ContextMenuEntry, ElevationIndex, HighlightedLabel, IconButton, KeyBinding,
    LabelLike, ListItem, ListItemSpacing, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};
use unicode_segmentation::UnicodeSegmentation;
use util::ResultExt as _;
use workspace::Workspace;
use zed_actions::agent::ToggleModelSelector;

use crate::{
    model_search,
    model_selector_popover::model_trigger,
    profile_selector::{mode_picker_row, mode_trigger},
};
use crate::ui::{
    description_tooltip, documentation_aside_side, fast_mode_button, thinking_effort_trigger,
};
use crate::{
    CycleFavoriteModels, CycleModeSelector, CycleThinkingEffort, ToggleFastMode,
    ToggleProfileSelector, ToggleThinkingEffortMenu,
};

const PICKER_THRESHOLD: usize = 5;

fn toolbar_category(
    option: &acp::SessionConfigOption,
) -> Option<&acp::SessionConfigOptionCategory> {
    use acp::SessionConfigOptionCategory::*;

    let category = option.category.as_ref()?;
    match (&option.kind, category) {
        (acp::SessionConfigKind::Select(_), Model | ThoughtLevel | Mode | Speed)
            if count_config_options(option) > 0 =>
        {
            Some(category)
        }
        (acp::SessionConfigKind::Boolean(_), Speed) => Some(category),
        _ => None,
    }
}

fn primary_toolbar_option(
    options: &[acp::SessionConfigOption],
    category: &acp::SessionConfigOptionCategory,
) -> Option<usize> {
    options
        .iter()
        .enumerate()
        .filter(|(_, option)| toolbar_category(option) == Some(category))
        .min_by_key(|(_, option)| {
            *category == acp::SessionConfigOptionCategory::Speed
                && !matches!(&option.kind, acp::SessionConfigKind::Boolean(_))
        })
        .map(|(index, _)| index)
}

fn split_config_options(
    options: Vec<acp::SessionConfigOption>,
    read_only: bool,
) -> (Vec<acp::SessionConfigOption>, Vec<acp::SessionConfigOption>) {
    use acp::SessionConfigOptionCategory::*;

    let mut options: Vec<_> = options
        .into_iter()
        .filter(|option| match &option.kind {
            acp::SessionConfigKind::Select(_) => read_only || count_config_options(option) > 0,
            acp::SessionConfigKind::Boolean(_) => true,
            _ => false,
        })
        .collect();
    if read_only {
        options.reverse();
        return (options, Vec::new());
    }

    let toolbar = [Speed, ThoughtLevel, Mode, Model]
        .iter()
        .filter_map(|category| {
            let index = primary_toolbar_option(&options, category)?;
            Some(options.remove(index))
        })
        .collect();
    (toolbar, options)
}

/// Zed's native modes, offered instead of the agent's own when it has a `yolo` mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentMode {
    Agent,
    Plan,
}

impl AgentMode {
    const ALL: [Self; 2] = [Self::Agent, Self::Plan];

    /// Matches the native profile ids, so icons and colors match too.
    fn id(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Plan => "plan",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Plan => "Plan",
        }
    }
}

/// Both modes run the agent in `yolo`; Plan also adds plan-mode instructions to each prompt.
#[derive(Clone)]
struct AgentModes {
    thread: WeakEntity<AcpThread>,
    yolo: acp::SessionConfigValueId,
}

impl AgentModes {
    /// `None` while the agent runs in one of its other modes.
    fn current(&self, current_value: &acp::SessionConfigValueId, cx: &App) -> Option<AgentMode> {
        if current_value != &self.yolo {
            return None;
        }
        let plan_mode = self
            .thread
            .upgrade()
            .is_some_and(|thread| thread.read(cx).plan_mode());
        Some(if plan_mode {
            AgentMode::Plan
        } else {
            AgentMode::Agent
        })
    }

    fn pick(
        &self,
        mode: AgentMode,
        config_options: Rc<dyn AgentSessionConfigOptions>,
        agent_server: Rc<dyn AgentServer>,
        config_id: acp::SessionConfigId,
        fs: Arc<dyn Fs>,
        window: &Window,
        cx: &mut App,
    ) {
        if let Some(thread) = self.thread.upgrade() {
            thread.update(cx, |thread, cx| {
                thread.set_plan_mode(mode == AgentMode::Plan, cx)
            });
        }
        if get_current_select_value(&config_options, &config_id).as_ref() != Some(&self.yolo) {
            set_config_option_and_default(
                config_options,
                agent_server,
                config_id,
                acp::SessionConfigOptionValue::id(self.yolo.clone()),
                fs,
                window,
                cx,
            )
            .detach_and_log_err(cx);
        }
    }
}

fn yolo_mode_value(option: &acp::SessionConfigOption) -> Option<acp::SessionConfigValueId> {
    if !matches!(option.category, Some(acp::SessionConfigOptionCategory::Mode)) {
        return None;
    }
    let acp::SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let options: Vec<&acp::SessionConfigSelectOption> = match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(options) => options.iter().collect(),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .collect(),
        _ => Vec::new(),
    };
    options
        .into_iter()
        .find(|option| option.value.0.eq_ignore_ascii_case("yolo"))
        .map(|option| option.value.clone())
}

#[derive(Clone)]
pub(crate) struct DraftConfigChoice {
    pub config_id: acp::SessionConfigId,
    pub value: AgentConfigOptionValue,
    pub selected_explicitly: bool,
    name: String,
}

struct DraftConfigOptions {
    catalog: RefCell<AntigravityConfigOptions>,
    visible_options: RefCell<Vec<acp::SessionConfigOption>>,
    agent: Rc<dyn AgentServer>,
    choices: RefCell<HashMap<String, AgentConfigOptionValue>>,
    updates: RefCell<watch::Sender<()>>,
}

impl DraftConfigOptions {
    fn options(&self, cx: &App) -> Vec<acp::SessionConfigOption> {
        let catalog = self.catalog.borrow();
        let choices = self.choices.borrow();
        let apply_choice = |option: &mut acp::SessionConfigOption| {
            if let Some(value) = choices.get(option.config_id.0.as_ref())
                && set_draft_config_value(option, value)
            {
                return;
            }
            if let Some(value) = self.agent.default_config_option(option.config_id.0.as_ref(), cx)
                && set_draft_config_value(option, &value)
            {
                return;
            }
            if option.config_id.0.as_ref() == "mode"
                && let Some(yolo) = yolo_mode_value(option)
                && let acp::SessionConfigKind::Select(select) = &mut option.kind
            {
                select.current_value = yolo;
            }
        };
        let model = catalog.model_option().cloned().and_then(|mut option| {
            apply_choice(&mut option);
            setting_value_for_config_option(&option)
        });
        let mut options =
            catalog.options_for_model(model.as_ref().and_then(AgentConfigOptionValue::as_value_id));
        for option in &mut options {
            apply_choice(option);
        }
        options
    }
}

fn set_draft_config_value(
    option: &mut acp::SessionConfigOption,
    value: &AgentConfigOptionValue,
) -> bool {
    match (&mut option.kind, value) {
        (acp::SessionConfigKind::Select(select), AgentConfigOptionValue::ValueId(value)) => {
            let value = acp::SessionConfigValueId::new(value.clone());
            if find_option_name(&select.options, &value).is_none() {
                return false;
            }
            select.current_value = value;
            true
        }
        (acp::SessionConfigKind::Boolean(boolean), AgentConfigOptionValue::Boolean(value)) => {
            boolean.current_value = *value;
            true
        }
        _ => false,
    }
}

impl AgentSessionConfigOptions for DraftConfigOptions {
    fn config_options(&self) -> Vec<acp::SessionConfigOption> {
        self.visible_options.borrow().clone()
    }

    fn is_local_draft(&self) -> bool {
        true
    }

    fn set_config_option(
        &self,
        config_id: acp::SessionConfigId,
        value: acp::SessionConfigOptionValue,
        cx: &mut App,
    ) -> Task<Result<Vec<acp::SessionConfigOption>>> {
        let value = match value {
            acp::SessionConfigOptionValue::Id { value, .. } => {
                AgentConfigOptionValue::ValueId(value.0.to_string())
            }
            acp::SessionConfigOptionValue::Boolean { value, .. } => {
                AgentConfigOptionValue::Boolean(value)
            }
            _ => return Task::ready(Err(anyhow!("Antigravity 不支持此选项类型"))),
        };
        if !self.visible_options.borrow().iter().any(|option| {
            option.config_id == config_id && set_draft_config_value(&mut option.clone(), &value)
        }) {
            return Task::ready(Err(anyhow!("所选 Antigravity 配置已不可用")));
        }
        self.choices.borrow_mut().insert(config_id.0.to_string(), value);
        let options = self.options(cx);
        *self.visible_options.borrow_mut() = options.clone();
        self.updates.borrow_mut().send(()).log_err();
        Task::ready(Ok(options))
    }

    fn watch(&self, _cx: &mut App) -> Option<watch::Receiver<()>> {
        Some(self.updates.borrow().receiver())
    }
}

pub struct ConfigOptionsView {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    draft_config: Option<Rc<DraftConfigOptions>>,
    selectors: Vec<Entity<ConfigOptionSelector>>,
    composer_layout: bool,
    has_overflow: bool,
    overflow_menu: PopoverMenuHandle<ContextMenu>,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    thread: Option<WeakEntity<AcpThread>>,
    _refresh_task: Task<()>,
}

impl ConfigOptionsView {
    /// `thread` enables Zed's Agent and Plan modes for agents that offer a `yolo` mode.
    pub fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        thread: Option<WeakEntity<AcpThread>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (selectors, has_overflow) = Self::build_selectors(
            &config_options,
            &agent_server,
            &fs,
            thread.as_ref(),
            window,
            cx,
        );

        let rx = config_options.watch(cx);
        let refresh_task = cx.spawn_in(window, async move |this, cx| {
            if let Some(mut rx) = rx {
                while let Ok(()) = rx.recv().await {
                    this.update_in(cx, |this, window, cx| {
                        this.rebuild_selectors(window, cx);
                    })
                    .log_err();
                }
            }
        });

        Self {
            config_options,
            draft_config: None,
            selectors,
            composer_layout: false,
            has_overflow,
            overflow_menu: PopoverMenuHandle::default(),
            agent_server,
            fs,
            thread,
            _refresh_task: refresh_task,
        }
    }

    pub(crate) fn new_antigravity_draft(
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        thread: WeakEntity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let catalog = AntigravityModelCatalog::global(cx);
        let options = Rc::new(DraftConfigOptions {
            catalog: RefCell::new(catalog.read(cx).config().clone()),
            visible_options: RefCell::new(Vec::new()),
            agent: agent_server.clone(),
            choices: RefCell::new(HashMap::default()),
            updates: RefCell::new(watch::channel(()).0),
        });
        *options.visible_options.borrow_mut() = options.options(cx);
        let mut view = Self::new(options.clone(), agent_server, fs, Some(thread), window, cx);
        view.draft_config = Some(options.clone());
        cx.observe_in(&catalog, window, move |view, catalog, window, cx| {
            let config = catalog.read(cx).config();
            if *options.catalog.borrow() != *config {
                *options.catalog.borrow_mut() = config.clone();
                *options.visible_options.borrow_mut() = options.options(cx);
                view.rebuild_selectors(window, cx);
            }
        })
        .detach();
        view
    }

    pub(crate) fn draft_config_choices(&self) -> Vec<DraftConfigChoice> {
        let Some(draft) = &self.draft_config else {
            return Vec::new();
        };
        let selected = draft.choices.borrow();
        use acp::SessionConfigOptionCategory::{Mode, Model, ThoughtLevel};
        let mut choices: Vec<_> = draft
            .visible_options
            .borrow()
            .iter()
            .filter_map(|option| {
                let value = setting_value_for_config_option(option)?;
                let selected_explicitly = selected.get(option.config_id.0.as_ref()) == Some(&value);
                let order = match option.category.as_ref() {
                    Some(Mode) => 0,
                    Some(Model) => 1,
                    Some(ThoughtLevel) => 3,
                    _ if selected_explicitly => 2,
                    _ => return None,
                };
                Some((
                    order,
                    DraftConfigChoice {
                        config_id: option.config_id.clone(),
                        value,
                        selected_explicitly,
                        name: option.name.clone(),
                    },
                ))
            })
            .collect();
        choices.sort_by_key(|(order, _)| *order);
        choices.into_iter().map(|(_, choice)| choice).collect()
    }

    pub(crate) fn apply_draft_config(
        thread: &Entity<AcpThread>,
        choices: Vec<DraftConfigChoice>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let thread = thread.read(cx);
        let Some(options) = thread
            .connection()
            .session_config_options(thread.session_id(), cx)
        else {
            return Task::ready(Err(anyhow!("Antigravity ACP 未提供会话配置")));
        };
        cx.spawn(async move |cx| {
            let matches_choice = |options: &[acp::SessionConfigOption], choice: &DraftConfigChoice| {
                options
                    .iter()
                    .find(|option| option.config_id == choice.config_id)
                    .and_then(setting_value_for_config_option)
                    .as_ref()
                    == Some(&choice.value)
            };
            let mut current = options.config_options();
            for choice in &choices {
                if matches_choice(&current, choice) {
                    continue;
                }
                let value = match &choice.value {
                    AgentConfigOptionValue::ValueId(value) => {
                        acp::SessionConfigOptionValue::id(value.clone())
                    }
                    AgentConfigOptionValue::Boolean(value) => {
                        acp::SessionConfigOptionValue::boolean(*value)
                    }
                };
                current = cx
                    .update(|cx| options.set_config_option(choice.config_id.clone(), value, cx))
                    .await
                    .with_context(|| format!("Antigravity ACP 无法设置 {}", choice.name))?;
            }
            for choice in &choices {
                anyhow::ensure!(
                    matches_choice(&current, choice),
                    "Antigravity ACP 未应用 {}，请重新选择后发送。",
                    choice.name,
                );
            }
            Ok(())
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.config_options.is_read_only()
    }

    /// The native profile id of the Agent or Plan mode the agent runs in, if any.
    pub(crate) fn agent_mode_id(&self, cx: &App) -> Option<&'static str> {
        self.selectors
            .iter()
            .find_map(|selector| {
                let selector = selector.read(cx);
                let current = get_current_select_value(&self.config_options, &selector.config_id)?;
                selector.agent_modes.as_ref()?.current(&current, cx)
            })
            .map(AgentMode::id)
    }

    pub(crate) fn current_toolbar_choice(
        &self,
        category: acp::SessionConfigOptionCategory,
        cx: &App,
    ) -> Option<acp::SessionConfigValueId> {
        let selector = self.selectors.iter().find(|selector| {
            selector.read(cx).toolbar_category.as_ref() == Some(&category)
        })?;
        get_current_select_value(&self.config_options, selector.read(cx).config_id())
    }

    pub(crate) fn with_composer_layout(mut self) -> Self {
        self.composer_layout = true;
        self
    }

    pub(crate) fn composer_selector(
        &self,
        category: acp::SessionConfigOptionCategory,
        cx: &App,
    ) -> Option<AnyElement> {
        if self.is_read_only() {
            return None;
        }
        self.selectors.iter().find_map(|selector| {
            (selector.read(cx).toolbar_category.as_ref() == Some(&category))
                .then(|| selector.clone().into_any_element())
        })
    }

    pub(crate) fn dismiss_model_picker(&self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = self.selectors.iter().find_map(|selector| {
            let selector = selector.read(cx);
            if selector.toolbar_category == Some(acp::SessionConfigOptionCategory::Model)
                && selector.picker_handle.as_ref()?.is_deployed()
            {
                selector.picker.clone()
            } else {
                None
            }
        });
        if let Some(picker) = picker {
            picker.update(cx, |picker, cx| picker.cancel(&menu::Cancel, window, cx));
        }
    }

    pub fn toggle_category_picker(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(config_id) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                toolbar_category(option) == Some(&category)
                    && matches!(&option.kind, acp::SessionConfigKind::Select(_))
            })
            .map(|option| option.config_id)
        else {
            return false;
        };

        let Some(selector) = self.selector_for_config_id(&config_id, cx).or_else(|| {
            self.selectors
                .iter()
                .find(|selector| {
                    selector.read(cx).picker.as_ref().is_some_and(|picker| {
                        picker.read(cx).delegate.effort.as_ref() == Some(&config_id)
                    })
                })
                .cloned()
        }) else {
            return false;
        };

        selector.update(cx, |selector, cx| selector.toggle_picker(window, cx))
    }

    pub fn toggle_fast_mode(&self, window: &Window, cx: &mut App) {
        let Some(option) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                toolbar_category(option) == Some(&acp::SessionConfigOptionCategory::Speed)
                    && matches!(&option.kind, acp::SessionConfigKind::Boolean(_))
            })
        else {
            return;
        };

        toggle_boolean_config_option(
            self.config_options.clone(),
            self.agent_server.clone(),
            option.config_id,
            self.fs.clone(),
            window,
            cx,
        );
    }

    pub fn cycle_category_option(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        favorites_only: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.config_options.is_read_only() {
            return false;
        }
        if category == acp::SessionConfigOptionCategory::Mode
            && let Some((agent_modes, config_id)) = self.selectors.iter().find_map(|selector| {
                let selector = selector.read(cx);
                Some((selector.agent_modes.clone()?, selector.config_id.clone()))
            })
        {
            let current = get_current_select_value(&self.config_options, &config_id)
                .and_then(|value| agent_modes.current(&value, cx));
            let next = if current == Some(AgentMode::Agent) {
                AgentMode::Plan
            } else {
                AgentMode::Agent
            };
            agent_modes.pick(
                next,
                self.config_options.clone(),
                self.agent_server.clone(),
                config_id,
                self.fs.clone(),
                window,
                cx,
            );
            cx.notify();
            return true;
        }
        let options = self.config_options.config_options();
        let Some(option) = primary_toolbar_option(&options, &category)
            .and_then(|index| options.get(index))
            .or_else(|| {
                if favorites_only {
                    return None;
                }
                options.iter().find(|option| {
                    option.category.as_ref() == Some(&category)
                        && matches!(&option.kind, acp::SessionConfigKind::Boolean(_))
                })
            })
        else {
            return false;
        };
        let config_id = option.config_id.clone();

        let Some(next_value) = self.next_value_for_config(&config_id, favorites_only, cx) else {
            return false;
        };
        set_config_option_and_default(
            self.config_options.clone(),
            self.agent_server.clone(),
            config_id,
            next_value,
            self.fs.clone(),
            window,
            cx,
        )
        .detach_and_log_err(cx);

        true
    }

    fn selector_for_config_id(
        &self,
        config_id: &acp::SessionConfigId,
        cx: &App,
    ) -> Option<Entity<ConfigOptionSelector>> {
        self.selectors
            .iter()
            .find(|selector| selector.read(cx).config_id() == config_id)
            .cloned()
    }

    fn next_value_for_config(
        &self,
        config_id: &acp::SessionConfigId,
        favorites_only: bool,
        cx: &mut Context<Self>,
    ) -> Option<acp::SessionConfigOptionValue> {
        let option = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| &option.config_id == config_id)?;

        match &option.kind {
            acp::SessionConfigKind::Select(_) => {
                let mut options = extract_options(&self.config_options, config_id);
                if options.is_empty() {
                    return None;
                }

                if favorites_only {
                    let favorites = self
                        .agent_server
                        .favorite_config_option_value_ids(config_id, cx);
                    options.retain(|option| favorites.contains(&option.value));
                    if options.is_empty() {
                        return None;
                    }
                }

                let current_value = get_current_select_value(&self.config_options, config_id);
                let current_index = current_value
                    .as_ref()
                    .and_then(|current| options.iter().position(|option| &option.value == current))
                    .unwrap_or(usize::MAX);

                let next_index = if current_index == usize::MAX {
                    0
                } else {
                    (current_index + 1) % options.len()
                };

                Some(acp::SessionConfigOptionValue::id(
                    options[next_index].value.clone(),
                ))
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                if favorites_only {
                    None
                } else {
                    Some(acp::SessionConfigOptionValue::boolean(
                        !boolean.current_value,
                    ))
                }
            }
            _ => None,
        }
    }

    fn rebuild_selectors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Config option updates can mutate option values for existing IDs (for example,
        // reasoning levels after a model switch). Rebuild to refresh cached picker entries.
        self.overflow_menu.hide(cx);
        for selector in &self.selectors {
            if let Some(handle) = &selector.read(cx).picker_handle {
                handle.clone().hide(cx);
            }
        }
        (self.selectors, self.has_overflow) = Self::build_selectors(
            &self.config_options,
            &self.agent_server,
            &self.fs,
            self.thread.as_ref(),
            window,
            cx,
        );
        cx.notify();
    }

    fn build_selectors(
        config_options: &Rc<dyn AgentSessionConfigOptions>,
        agent_server: &Rc<dyn AgentServer>,
        fs: &Arc<dyn Fs>,
        thread: Option<&WeakEntity<AcpThread>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<Entity<ConfigOptionSelector>>, bool) {
        let (toolbar, overflow) = split_config_options(
            config_options.config_options(),
            config_options.is_read_only(),
        );
        use acp::SessionConfigOptionCategory::{Model, Speed, ThoughtLevel};
        let has_model = !config_options.is_read_only()
            && toolbar.iter().any(|option| toolbar_category(option) == Some(&Model));
        let effort_config_id = toolbar
            .iter()
            .find(|option| has_model && toolbar_category(option) == Some(&ThoughtLevel))
            .map(|option| option.config_id.clone());
        let selectors = toolbar
            .into_iter()
            .filter(|option| {
                !has_model || !matches!(toolbar_category(option), Some(Speed | ThoughtLevel))
            })
            .map(|option| {
                let model_effort = if toolbar_category(&option) == Some(&Model) {
                    effort_config_id.clone()
                } else {
                    None
                };
                cx.new(|cx| {
                    ConfigOptionSelector::new(
                        config_options.clone(),
                        option,
                        model_effort,
                        agent_server.clone(),
                        fs.clone(),
                        thread,
                        window,
                        cx,
                    )
                })
            })
            .collect();
        (selectors, !overflow.is_empty())
    }

    fn build_overflow_menu(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let (_, overflow) =
            split_config_options(self.config_options.config_options(), self.is_read_only());
        if overflow.is_empty() {
            return None;
        }

        let format = self.config_options.description_format();
        Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
            menu = menu.header("Agent Options");
            for option in overflow {
                let config_options = self.config_options.clone();
                let agent_server = self.agent_server.clone();
                let fs = self.fs.clone();
                let config_id = option.config_id.clone();

                match &option.kind {
                    acp::SessionConfigKind::Boolean(boolean) => {
                        let entry = ContextMenuEntry::new(option.name)
                            .toggleable(IconPosition::End, boolean.current_value)
                            .handler(move |window, cx| {
                                toggle_boolean_config_option(
                                    config_options.clone(),
                                    agent_server.clone(),
                                    config_id.clone(),
                                    fs.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .when_some(option.description, |entry, description| {
                                entry.documentation_aside(documentation_aside_side(cx), move |_| {
                                    crate::ui::description(&description, format)
                                })
                            });
                        menu = menu.item(entry);
                    }
                    acp::SessionConfigKind::Select(select) => {
                        let label = find_option_name(&select.options, &select.current_value)
                            .map_or_else(
                                || option.name.clone(),
                                |value| format!("{}: {}", option.name, truncate_value_name(&value)),
                            );
                        menu = menu.submenu(label, move |menu, window, cx| {
                            let Some(option) =
                                config_options.config_options().into_iter().find(|option| {
                                    option.config_id == config_id
                                        && count_config_options(option) > 0
                                })
                            else {
                                return menu;
                            };
                            let picker = build_config_option_picker(
                                config_options.clone(),
                                &option,
                                agent_server.clone(),
                                fs.clone(),
                                true,
                                None,
                                window,
                                cx,
                            );
                            cx.subscribe_in(
                                &picker,
                                window,
                                |menu, _, _: &DismissEvent, window, cx| {
                                    menu.select_submenu_parent(&SelectParent, window, cx);
                                },
                            )
                            .detach();
                            let focus_handle = picker.focus_handle(cx);
                            menu.embedded_view(picker).focus_content(focus_handle)
                        });
                    }
                    _ => {}
                }
            }
            menu
        }))
    }

    fn render_overflow_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options", IconName::Filter)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .aria_label("Agent Options"),
                Tooltip::text("Agent Options"),
            )
            .anchor(gpui::Anchor::BottomRight)
            .offset(gpui::point(px(0.), px(-2.)))
            .with_handle(self.overflow_menu.clone())
            .menu(move |window, cx| {
                view.upgrade()?
                    .update(cx, |view, cx| view.build_overflow_menu(window, cx))
            })
    }
}

impl Render for ConfigOptionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .when(self.draft_config.is_some() && self.selectors.is_empty(), |this| {
                this.child(
                    Button::new("open-antigravity-model-settings", "在模型配置中加载模型")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::Small)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(zed_actions::OpenSettingsPage {
                                    page: "模型配置".to_string(),
                                    target: Some(zed_actions::OpenSettingsAtTarget::User),
                                }),
                                cx,
                            );
                        }),
                )
            })
            .when(self.has_overflow, |this| {
                this.child(self.render_overflow_menu(cx))
            })
            .when(!self.composer_layout || self.is_read_only(), |this| {
                this.children(
                    self.selectors
                        .iter()
                        .filter(|selector| {
                            !matches!(
                                selector.read(cx).toolbar_category.as_ref(),
                                Some(acp::SessionConfigOptionCategory::Speed | acp::SessionConfigOptionCategory::ThoughtLevel)
                            )
                        })
                        .cloned(),
                )
            })
    }
}

struct ConfigOptionSelector {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    toolbar_category: Option<acp::SessionConfigOptionCategory>,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    picker_handle: Option<PopoverMenuHandle<Picker<ConfigOptionPickerDelegate>>>,
    picker: Option<Entity<Picker<ConfigOptionPickerDelegate>>>,
    agent_modes: Option<AgentModes>,
}

impl ConfigOptionSelector {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        option: acp::SessionConfigOption,
        effort_config_id: Option<acp::SessionConfigId>,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        thread: Option<&WeakEntity<AcpThread>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let read_only = config_options.is_read_only();
        let agent_modes = if read_only {
            None
        } else {
            thread
                .zip(yolo_mode_value(&option))
                .map(|(thread, yolo)| AgentModes {
                    thread: thread.clone(),
                    yolo,
                })
        };
        let toolbar_category = if read_only { None } else { toolbar_category(&option).cloned() };
        let (picker_handle, picker) =
            if !read_only && matches!(&option.kind, acp::SessionConfigKind::Select(_)) {
                let picker = build_config_option_picker(
                    config_options.clone(),
                    &option,
                    agent_server.clone(),
                    fs.clone(),
                    false,
                    agent_modes.clone(),
                    window,
                    cx,
                );
                if toolbar_category == Some(acp::SessionConfigOptionCategory::Model) {
                    picker.update(cx, |picker, cx| {
                        let focus_handle = cx.focus_handle();
                        cx.on_focus_out(&focus_handle, window, |picker, _, window, cx| {
                            if window.is_window_active()
                                && !picker.focus_handle(cx).contains_focused(window, cx)
                            {
                                picker.delegate.dismissed(window, cx);
                                cx.emit(DismissEvent);
                            }
                        })
                        .detach();
                        picker.delegate.model_settings_focus = Some(focus_handle);
                        picker.delegate.effort = effort_config_id;
                    });
                }
                (Some(PopoverMenuHandle::default()), Some(picker))
            } else {
                (None, None)
            };

        Self {
            config_options,
            config_id: option.config_id,
            toolbar_category,
            agent_server,
            fs,
            picker_handle,
            picker,
            agent_modes,
        }
    }

    fn current_option(&self) -> Option<acp::SessionConfigOption> {
        self.config_options
            .config_options()
            .into_iter()
            .find(|opt| opt.config_id == self.config_id)
    }

    fn config_id(&self) -> &acp::SessionConfigId {
        &self.config_id
    }

    fn toggle_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.config_options.is_read_only()
            || !self
                .current_option()
                .is_some_and(|option| count_config_options(&option) > 0)
        {
            return false;
        }

        if let Some(picker_handle) = &self.picker_handle {
            picker_handle.toggle(window, cx);
            true
        } else {
            false
        }
    }
}

impl Render for ConfigOptionSelector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(option) = self.current_option() else {
            return div().into_any_element();
        };

        let format = self.config_options.description_format();
        if self.config_options.is_read_only() {
            let value = match &option.kind {
                acp::SessionConfigKind::Select(select) => {
                    find_option_name(&select.options, &select.current_value)
                        .unwrap_or_else(|| "Unknown".to_string())
                }
                acp::SessionConfigKind::Boolean(boolean) => {
                    format!(
                        "{}: {}",
                        option.name,
                        if boolean.current_value { "On" } else { "Off" }
                    )
                }
                _ => return div().into_any_element(),
            };
            return div()
                .id(ElementId::Name(
                    format!("config-option-{}", option.config_id.0).into(),
                ))
                .px_1()
                .child(Label::new(value).size(LabelSize::Small).color(Color::Muted))
                .map(|this| match option.description {
                    Some(text) => this.tooltip(description_tooltip(text.into(), format)),
                    None => this.tooltip(Tooltip::text(option.name)),
                })
                .into_any_element();
        }

        match &option.kind {
            acp::SessionConfigKind::Select(select) => {
                let (Some(picker), Some(picker_handle)) =
                    (self.picker.clone(), self.picker_handle.clone())
                else {
                    return div().into_any_element();
                };

                let id = ElementId::Name(format!("config-option-{}", option.config_id.0).into());
                let value_name = find_option_name(&select.options, &select.current_value);
                let value_name = value_name.as_deref().unwrap_or(&option.name);
                let aria_label = format!("{}: {value_name}", option.name);
                let label = truncate_value_name(value_name);
                let menu_open = picker_handle.is_deployed();

                let option_category = option.category.clone();
                let option_name = option.name;
                let option_description = option.description;

                let tooltip = Tooltip::element(move |_window, cx| {
                    let mut content = v_flex().gap_1().child(Label::new(option_name.clone()));
                    if let Some(desc) = option_description.as_ref() {
                        content = content.child(
                            LabelLike::new()
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .child(crate::ui::description(desc, format)),
                        );
                    }

                    let action_tooltip_container = |label: &str, keybinding: KeyBinding| {
                        h_flex()
                            .pt_1()
                            .gap_2()
                            .justify_between()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(Label::new(label))
                            .child(keybinding)
                    };

                    if let Some(category) = &option_category {
                        match category {
                            acp::SessionConfigOptionCategory::Mode => {
                                content = content
                                    .child(action_tooltip_container(
                                        "切换模式",
                                        KeyBinding::for_action(&ToggleProfileSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        "循环切换模式",
                                        KeyBinding::for_action(&CycleModeSelector, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::Model => {
                                content = content
                                    .child(action_tooltip_container(
                                        "更改模型",
                                        KeyBinding::for_action(&ToggleModelSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        "循环切换收藏模型",
                                        KeyBinding::for_action(&CycleFavoriteModels, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::ThoughtLevel => {
                                content = content
                                    .child(action_tooltip_container(
                                        "切换思考强度",
                                        KeyBinding::for_action(&ToggleThinkingEffortMenu, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        "循环切换思考强度",
                                        KeyBinding::for_action(&CycleThinkingEffort, cx),
                                    ));
                            }
                            _ => {}
                        }
                    }
                    content.into_any()
                });

                if option.category == Some(acp::SessionConfigOptionCategory::ThoughtLevel) {
                    return PickerPopoverMenu::new(
                        picker,
                        thinking_effort_trigger(id, label, menu_open, true).aria_label(aria_label),
                        tooltip,
                        gpui::Anchor::BottomLeft,
                        cx,
                    )
                    .with_handle(picker_handle)
                    .render(window, cx)
                    .into_any_element();
                }

                if matches!(option.category, Some(acp::SessionConfigOptionCategory::Model)) {
                    let effort_label = picker
                        .read(cx)
                        .delegate
                        .effort
                        .as_ref()
                        .and_then(|config_id| {
                            let current = get_current_select_value(&self.config_options, config_id)?;
                            extract_options(&self.config_options, config_id)
                                .into_iter()
                                .find(|option| option.value == current)
                                .map(|option| truncate_value_name(&option.name).into())
                        });
                    return PickerPopoverMenu::new(
                        picker,
                        model_trigger(
                            id,
                            label.into(),
                            effort_label,
                            menu_open,
                            Color::Default,
                            h_flex(),
                        ),
                        tooltip,
                        gpui::Anchor::BottomLeft,
                        cx,
                    )
                    .with_handle(picker_handle)
                    .animated()
                    .render_on_mouse_down()
                    .into_any_element();
                }

                if matches!(option.category, Some(acp::SessionConfigOptionCategory::Mode)) {
                    let agent_mode = self
                        .agent_modes
                        .as_ref()
                        .and_then(|agent_modes| agent_modes.current(&select.current_value, cx));
                    let (label, mode) = match agent_mode {
                        Some(agent_mode) => (agent_mode.name().to_string(), agent_mode.id()),
                        None => (label, select.current_value.0.as_ref()),
                    };
                    return PickerPopoverMenu::new(
                        picker,
                        mode_trigger(
                            id,
                            label.into(),
                            mode,
                            menu_open,
                            false,
                            cx,
                        )
                        .aria_label(aria_label),
                        tooltip,
                        gpui::Anchor::BottomLeft,
                        cx,
                    )
                    .with_handle(picker_handle)
                    .render_on_mouse_down()
                    .into_any_element();
                }

                let (chevron, color) = if menu_open {
                    (IconName::ChevronUp, Color::Accent)
                } else {
                    (IconName::ChevronDown, Color::Muted)
                };
                let trigger_button = Button::new(id, label)
                    .label_size(LabelSize::Small)
                    .aria_label(aria_label)
                    .color(color)
                    .end_icon(Icon::new(chevron).size(IconSize::XSmall).color(color))
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent));
                PickerPopoverMenu::new(
                    picker,
                    trigger_button,
                    tooltip,
                    gpui::Anchor::BottomRight,
                    cx,
                )
                .with_handle(picker_handle)
                .render_on_mouse_down()
                .into_any_element()
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                let (action, state) = if boolean.current_value {
                    ("Disable", "On")
                } else {
                    ("Enable", "Off")
                };
                let label = format!("{}: {state}", option.name);
                let tooltip_label = format!("{action} {}", option.name);
                let option_description = option.description;

                fast_mode_button(
                    ElementId::Name(format!("config-option-{}", option.config_id.0).into()),
                    boolean.current_value,
                    cx,
                )
                .aria_label(label)
                .tooltip(Tooltip::element(move |_window, cx| {
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(Label::new(tooltip_label.clone()))
                                .child(KeyBinding::for_action(&ToggleFastMode, cx)),
                        )
                        .when_some(option_description.as_ref(), |this, description| {
                            this.child(
                                LabelLike::new()
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .child(crate::ui::description(description, format)),
                            )
                        })
                        .into_any()
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    toggle_boolean_config_option(
                        this.config_options.clone(),
                        this.agent_server.clone(),
                        this.config_id.clone(),
                        this.fs.clone(),
                        window,
                        cx,
                    );
                }))
                .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }
}

fn truncate_value_name(value_name: &str) -> String {
    let mut graphemes = value_name.graphemes(true);
    let mut truncated = graphemes.by_ref().take(32).collect::<String>();
    if graphemes.next().is_some() {
        truncated.push('…');
    }
    truncated
}

fn build_config_option_picker(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    option: &acp::SessionConfigOption,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    embedded: bool,
    agent_modes: Option<AgentModes>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Picker<ConfigOptionPickerDelegate>> {
    let has_agent_modes = agent_modes.is_some();
    let searchable = !has_agent_modes && count_config_options(option) >= PICKER_THRESHOLD;
    cx.new(|cx| {
        let mut delegate = ConfigOptionPickerDelegate::new(
            config_options,
            option.config_id.clone(),
            agent_server,
            fs,
            window,
            cx,
        );
        // Overflow pickers have no toolbar trigger to show the option's description.
        if embedded {
            delegate.option_description = option.description.clone().map(Into::into);
        }
        if let Some(agent_modes) = agent_modes {
            delegate.agent_modes = Some(agent_modes);
            delegate.reset_agent_mode_entries(cx);
        }
        let picker = if searchable {
            Picker::list(delegate, window, cx)
        } else {
            Picker::nonsearchable_list(delegate, window, cx)
        }
        .show_scrollbar(true)
        .initial_width(if has_agent_modes { rems(12.) } else { rems(20.) });
        if embedded {
            picker.embedded().reopenable(false, cx)
        } else {
            picker
        }
    })
}

#[derive(Clone)]
enum ConfigOptionPickerEntry {
    Separator(SharedString),
    Option(ConfigOptionValue),
    AgentMode(AgentMode),
}

#[derive(Clone)]
struct ConfigOptionValue {
    value: acp::SessionConfigValueId,
    name: String,
    description: Option<String>,
    group: Option<String>,
}

struct ConfigOptionPickerDelegate {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    filtered_entries: Vec<ConfigOptionPickerEntry>,
    all_options: Vec<ConfigOptionValue>,
    effort: Option<acp::SessionConfigId>,
    model_settings_focus: Option<FocusHandle>,
    option_description: Option<SharedString>,
    selected_index: usize,
    selected_description: Option<(usize, SharedString)>,
    favorites: HashSet<acp::SessionConfigValueId>,
    /// Replaces the agent's own choices with Zed's Agent and Plan modes.
    agent_modes: Option<AgentModes>,
    _settings_subscription: Subscription,
}

impl ConfigOptionPickerDelegate {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        config_id: acp::SessionConfigId,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Self {
        let favorites = agent_server.favorite_config_option_value_ids(&config_id, cx);

        let all_options = extract_options(&config_options, &config_id);
        let filtered_entries = options_to_picker_entries(&all_options, &favorites);

        let current_value = get_current_select_value(&config_options, &config_id);
        let selected_index = current_value
            .and_then(|current| {
                filtered_entries.iter().position(|entry| {
                    matches!(entry, ConfigOptionPickerEntry::Option(opt) if opt.value == current)
                })
            })
            .unwrap_or(0);

        let agent_server_for_subscription = agent_server.clone();
        let config_id_for_subscription = config_id.clone();
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                let new_favorites = agent_server_for_subscription
                    .favorite_config_option_value_ids(&config_id_for_subscription, cx);
                if new_favorites != picker.delegate.favorites {
                    picker.delegate.favorites = new_favorites;
                    picker.refresh(window, cx);
                }
            });

        cx.notify();

        Self {
            config_options,
            config_id,
            agent_server,
            fs,
            filtered_entries,
            all_options,
            effort: None,
            model_settings_focus: None,
            option_description: None,
            selected_index,
            selected_description: None,
            favorites,
            agent_modes: None,
            _settings_subscription: settings_subscription,
        }
    }

    fn current_value(&self) -> Option<acp::SessionConfigValueId> {
        get_current_select_value(&self.config_options, &self.config_id)
    }

    fn agent_mode(&self, cx: &App) -> Option<AgentMode> {
        self.agent_modes.as_ref()?.current(&self.current_value()?, cx)
    }

    fn reset_agent_mode_entries(&mut self, cx: &App) {
        self.filtered_entries = AgentMode::ALL
            .into_iter()
            .map(ConfigOptionPickerEntry::AgentMode)
            .collect();
        let current = self.agent_mode(cx);
        self.selected_index = AgentMode::ALL
            .iter()
            .position(|mode| Some(*mode) == current)
            .unwrap_or(0);
    }

    fn render_model_speed(&self) -> AnyElement {
        let options = self.config_options.config_options();
        let Some(option) = primary_toolbar_option(&options, &acp::SessionConfigOptionCategory::Speed)
            .and_then(|index| options.get(index))
        else {
            return crate::ui::unavailable_composer_control(
                "acp-model-speed-unavailable",
                "响应速度",
                "此 Agent 未提供可调的响应速度。",
            )
            .into_any_element();
        };
        let config_options = self.config_options.clone();
        let agent_server = self.agent_server.clone();
        let fs = self.fs.clone();
        let config_id = option.config_id.clone();
        match &option.kind {
            acp::SessionConfigKind::Boolean(speed) => ui::Switch::new(
                "acp-model-speed",
                if speed.current_value { ToggleState::Selected } else { ToggleState::Unselected },
            )
            .label(option.name.clone())
            .label_position(ui::SwitchLabelPosition::Start)
            .full_width(true)
            .tab_index(0_isize)
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                toggle_boolean_config_option(
                    config_options.clone(), agent_server.clone(), config_id.clone(),
                    fs.clone(), window, cx,
                );
            })
            .into_any_element(),
            acp::SessionConfigKind::Select(speed) => v_flex()
                .child(Label::new(option.name.clone()).size(LabelSize::Small))
                .child(h_flex().flex_wrap().gap_1().children(
                    extract_options(&config_options, &config_id).into_iter().map(|choice| {
                        let selected = choice.value == speed.current_value;
                        let config_id = config_id.clone();
                        let config_options = config_options.clone();
                        let agent_server = agent_server.clone();
                        let fs = fs.clone();
                        Button::new(
                            (
                                ElementId::from("acp-model-speed"),
                                SharedString::from(choice.value.0.to_string()),
                            ),
                            choice.name,
                        )
                            .label_size(LabelSize::Small)
                            .toggle_state(selected)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                set_config_option_and_default(
                                    config_options.clone(), agent_server.clone(), config_id.clone(),
                                    acp::SessionConfigOptionValue::id(choice.value.clone()),
                                    fs.clone(), window, cx,
                                )
                                .detach_and_log_err(cx);
                            })
                    }),
                ))
                .into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn render_model_effort(&self, cx: &mut App) -> Option<AnyElement> {
        let config_id = self.effort.clone()?;
        let options = extract_options(&self.config_options, &config_id);
        if options.is_empty() {
            return None;
        }
        let selected_index = get_current_select_value(&self.config_options, &config_id)
            .and_then(|selected| options.iter().position(|option| option.value == selected));
        let levels = options
            .into_iter()
            .map(|option| LanguageModelEffortLevel {
                name: option.name.into(),
                value: option.value.0.to_string().into(),
                is_default: false,
                supports_disabling_thinking: None,
            })
            .collect();
        let config_options = self.config_options.clone();
        let agent_server = self.agent_server.clone();
        let fs = self.fs.clone();
        Some(
            div()
                .id("acp-model-effort-slider")
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
                .child(effort_slider(
                    levels,
                    selected_index,
                    LabelSize::Custom(rems_from_px(15.4)),
                    move |value, window, cx| {
                        set_config_option_and_default(
                            config_options.clone(),
                            agent_server.clone(),
                            config_id.clone(),
                            acp::SessionConfigOptionValue::id(value.to_string()),
                            fs.clone(),
                            window,
                            cx,
                        )
                        .detach_and_log_err(cx);
                    },
                    cx,
                ))
                .into_any_element(),
        )
    }
}

impl PickerDelegate for ConfigOptionPickerDelegate {
    type ListItem = AnyElement;

    fn container_background(&self, cx: &App) -> Option<Hsla> {
        self.agent_modes
            .as_ref()
            .map(|_| crate::conversation_view::ThreadView::chat_surface_bg(cx))
    }

    fn container_corner_radius(&self) -> Option<Rems> {
        self.agent_modes.as_ref().map(|_| rems_from_px(6.))
    }

    fn container_border_color(&self, cx: &App) -> Option<Hsla> {
        self.agent_modes
            .as_ref()
            .map(|_| cx.theme().colors().border.opacity(0.75))
    }

    fn name() -> &'static str {
        "配置选项"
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

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        match self.filtered_entries.get(ix) {
            Some(ConfigOptionPickerEntry::Option(option)) => {
                extract_options(&self.config_options, &self.config_id)
                    .iter()
                    .any(|current| current.value == option.value)
            }
            Some(ConfigOptionPickerEntry::AgentMode(_)) => true,
            Some(ConfigOptionPickerEntry::Separator(_)) | None => false,
        }
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "选择选项…".into()
    }

    fn render_header(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let description = self.option_description.clone()?;
        let format = self.config_options.description_format();
        Some(
            div()
                .id("config-option-description")
                .debug_selector(|| "config-option-description".into())
                .px_2()
                .py_1()
                .tooltip(description_tooltip(description.clone(), format))
                .child(
                    LabelLike::new()
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(3)
                        .child(crate::ui::description(description, format)),
                )
                .into_any_element(),
        )
    }

    fn has_another_open_menu(&self, window: &Window, cx: &App) -> bool {
        self.model_settings_focus
            .as_ref()
            .is_some_and(|focus_handle| focus_handle.contains_focused(window, cx))
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let focus_handle = self.model_settings_focus.as_ref()?;
        let effort = self.render_model_effort(cx).unwrap_or_else(|| {
            crate::ui::unavailable_composer_control(
                "acp-effort-unavailable",
                "推理强度",
                "此 Agent 未提供可调的推理强度。",
            )
            .into_any_element()
        });
        Some(
            v_flex()
                .track_focus(focus_handle)
                .px_2()
                .gap_1()
                .child(crate::ui::unavailable_composer_control(
                    "acp-context-window-unavailable", "上下文窗口",
                    "此 Agent 未提供可识别的上下文窗口设置。",
                ))
                .child(self.render_model_speed())
                .child(effort)
                .into_any_element(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if self.agent_modes.is_some() {
            self.reset_agent_mode_entries(cx);
            cx.notify();
            return Task::ready(());
        }
        let all_options = self.all_options.clone();

        cx.spawn_in(window, async move |this, cx| {
            let filtered_options = match this
                .read_with(cx, |_, cx| {
                    if query.is_empty() {
                        None
                    } else {
                        Some((all_options.clone(), query.clone(), cx.background_executor().clone()))
                    }
                })
                .ok()
                .flatten()
            {
                Some((options, q, executor)) => fuzzy_search_options(options, &q, executor).await,
                None => all_options,
            };

            this.update_in(cx, |this, window, cx| {
                this.delegate.filtered_entries =
                    options_to_picker_entries(&filtered_options, &this.delegate.favorites);

                let current_value = this.delegate.current_value();
                let new_index = current_value
                    .and_then(|current| {
                        this.delegate.filtered_entries.iter().position(|entry| {
                            matches!(entry, ConfigOptionPickerEntry::Option(opt) if opt.value == current)
                        })
                    })
                    .unwrap_or(0);

                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(&ConfigOptionPickerEntry::AgentMode(mode)) =
            self.filtered_entries.get(self.selected_index)
            && let Some(agent_modes) = self.agent_modes.clone()
        {
            agent_modes.pick(
                mode,
                self.config_options.clone(),
                self.agent_server.clone(),
                self.config_id.clone(),
                self.fs.clone(),
                window,
                cx,
            );
            cx.emit(DismissEvent);
            return;
        }
        if let Some(ConfigOptionPickerEntry::Option(option)) =
            self.filtered_entries.get(self.selected_index)
        {
            // A deployed picker may outlive the option kind or choices that created it.
            if !extract_options(&self.config_options, &self.config_id)
                .iter()
                .any(|current| current.value == option.value)
            {
                return;
            }

            set_config_option_and_default(
                self.config_options.clone(),
                self.agent_server.clone(),
                self.config_id.clone(),
                acp::SessionConfigOptionValue::id(option.value.clone()),
                self.fs.clone(),
                window,
                cx,
            )
            .detach_and_log_err(cx);

            cx.emit(DismissEvent);
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.defer_in(window, |picker, window, cx| {
            picker.set_query("", window, cx);
        });
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.filtered_entries.get(ix)? {
            ConfigOptionPickerEntry::AgentMode(mode) => {
                let is_active = self.agent_mode(cx) == Some(*mode);
                Some(
                    mode_picker_row(
                        ("config-option-picker-item", ix),
                        mode.id(),
                        HighlightedLabel::new(mode.name(), Vec::new()),
                        selected,
                        h_flex().gap_1().pr_1().when(is_active, |this| {
                            this.child(
                                Icon::new(IconName::Check)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }),
                        cx,
                    )
                    .into_any_element(),
                )
            }
            ConfigOptionPickerEntry::Separator(title) => Some(
                div()
                    .when(ix > 0, |this| this.mt_1())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(cx.theme().colors().text_muted)
                            .child(title.clone()),
                    )
                    .into_any_element(),
            ),
            ConfigOptionPickerEntry::Option(option) => {
                let current_value = self.current_value();
                let is_selected = current_value.as_ref() == Some(&option.value);

                let is_favorite = self.favorites.contains(&option.value);

                let option_name = option.name.clone();
                let description = option.description.clone();

                Some(
                    div()
                        .id(("config-option-picker-item", ix))
                        .when_some(description, |this, desc| {
                            let desc: SharedString = desc.into();
                            this.on_hover(cx.listener(move |menu, hovered, _, cx| {
                                if *hovered {
                                    menu.delegate.selected_description = Some((ix, desc.clone()));
                                } else if matches!(menu.delegate.selected_description, Some((id, _)) if id == ix)
                                {
                                    menu.delegate.selected_description = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child(
                            ListItem::new(ix)
                                .inset(true)
                                .spacing(ListItemSpacing::Sparse)
                                .toggle_state(selected)
                                .child(h_flex().w_full().child(Label::new(option_name).truncate()))
                                .end_slot(div().pr_2().when(is_selected, |this| {
                                    this.child(Icon::new(IconName::Check).color(Color::Accent))
                                }))
                                .end_slot_on_hover(div().pr_1p5().child({
                                    let (icon, color, tooltip) = if is_favorite {
                                        (IconName::StarFilled, Color::Accent, "取消收藏")
                                    } else {
                                        (IconName::Star, Color::Default, "收藏")
                                    };

                                    let config_id = self.config_id.clone();
                                    let value_id = option.value.clone();
                                    let agent_server = self.agent_server.clone();
                                    let fs = self.fs.clone();
                                    let config_options = self.config_options.clone();

                                    IconButton::new(("toggle-favorite-config-option", ix), icon)
                                        .layer(ElevationIndex::ElevatedSurface)
                                        .icon_color(color)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text(tooltip))
                                        .on_click(move |_, _, cx| {
                                            if !extract_options(&config_options, &config_id)
                                                .iter()
                                                .any(|current| current.value == value_id)
                                            {
                                                return;
                                            }

                                            agent_server.toggle_favorite_config_option_value(
                                                config_id.clone(),
                                                value_id.clone(),
                                                !is_favorite,
                                                fs.clone(),
                                                cx,
                                            );
                                        })
                                })),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ui::DocumentationAside> {
        self.selected_description.as_ref().map(|(_, description)| {
            let description = description.clone();
            let format = self.config_options.description_format();

            let side = documentation_aside_side(cx);

            ui::DocumentationAside::new(
                side,
                Rc::new(move |_| crate::ui::description(description.clone(), format)),
            )
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.selected_description.as_ref().map(|(ix, _)| *ix)
    }
}

fn extract_options(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Vec<ConfigOptionValue> {
    let Some(option) = config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
    else {
        return Vec::new();
    };

    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|opt| ConfigOptionValue {
                    value: opt.value.clone(),
                    name: opt.name.clone(),
                    description: opt.description.clone(),
                    group: None,
                })
                .collect(),
            acp::SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|group| {
                    group.options.iter().map(|opt| ConfigOptionValue {
                        value: opt.value.clone(),
                        name: opt.name.clone(),
                        description: opt.description.clone(),
                        group: Some(group.name.clone()),
                    })
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn get_current_select_value(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Option<acp::SessionConfigValueId> {
    config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
        .and_then(|opt| match &opt.kind {
            acp::SessionConfigKind::Select(select) => Some(select.current_value.clone()),
            _ => None,
        })
}

fn set_config_option_and_default(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    value: acp::SessionConfigOptionValue,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    if config_options.is_read_only() {
        return Task::ready(Err(anyhow::anyhow!("Session configuration is read-only")));
    }
    let workspace = Workspace::for_window(window, cx).map(|workspace| workspace.downgrade());
    let response = config_options.set_config_option(config_id.clone(), value, cx);
    cx.spawn(async move |cx| {
        let options = match response.await {
            Ok(options) => options,
            Err(error) => {
                if let Some(workspace) = workspace.and_then(|workspace| workspace.upgrade()) {
                    workspace.update(cx, |workspace, cx| {
                        workspace.show_error(
                            anyhow::anyhow!("Could not change agent option: {error:#}"),
                            cx,
                        );
                    });
                }
                return Err(error);
            }
        };
        if config_options.is_local_draft() {
            return Ok(());
        }
        // Saving the request would make rejected or normalized choices future defaults.
        if let Some(value) = options
            .iter()
            .find(|option| option.config_id == config_id)
            .and_then(setting_value_for_config_option)
        {
            cx.update(|cx| {
                agent_server.set_default_config_option(config_id.0.as_ref(), Some(value), fs, cx);
            });
        }
        Ok(())
    })
}

fn toggle_boolean_config_option(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) {
    if config_options.is_read_only() {
        return;
    }
    let Some(acp::SessionConfigKind::Boolean(boolean)) = config_options
        .config_options()
        .into_iter()
        .find(|option| option.config_id == config_id)
        .map(|option| option.kind)
    else {
        return;
    };
    set_config_option_and_default(
        config_options,
        agent_server,
        config_id,
        acp::SessionConfigOptionValue::boolean(!boolean.current_value),
        fs,
        window,
        cx,
    )
    .detach_and_log_err(cx);
}

fn setting_value_for_config_option(
    option: &acp::SessionConfigOption,
) -> Option<AgentConfigOptionValue> {
    match &option.kind {
        acp::SessionConfigKind::Select(select)
            if find_option_name(&select.options, &select.current_value).is_some() =>
        {
            Some(AgentConfigOptionValue::ValueId(
                select.current_value.0.to_string(),
            ))
        }
        acp::SessionConfigKind::Boolean(boolean) => {
            Some(AgentConfigOptionValue::Boolean(boolean.current_value))
        }
        _ => None,
    }
}

fn options_to_picker_entries(
    options: &[ConfigOptionValue],
    favorites: &HashSet<acp::SessionConfigValueId>,
) -> Vec<ConfigOptionPickerEntry> {
    let mut entries = Vec::new();

    let mut favorite_options = Vec::new();

    for option in options {
        if favorites.contains(&option.value) {
            favorite_options.push(option.clone());
        }
    }

    if !favorite_options.is_empty() {
        entries.push(ConfigOptionPickerEntry::Separator("收藏".into()));
        for option in favorite_options {
            entries.push(ConfigOptionPickerEntry::Option(option));
        }

        // If the remaining list would start ungrouped (group == None), insert a separator so
        // Favorites doesn't visually run into the main list.
        if let Some(option) = options.first()
            && option.group.is_none()
        {
            entries.push(ConfigOptionPickerEntry::Separator("所有选项".into()));
        }
    }

    let mut current_group: Option<String> = None;
    for option in options {
        if option.group != current_group {
            if let Some(group_name) = &option.group {
                entries.push(ConfigOptionPickerEntry::Separator(
                    group_name.clone().into(),
                ));
            }
            current_group = option.group.clone();
        }
        entries.push(ConfigOptionPickerEntry::Option(option.clone()));
    }

    entries
}

async fn fuzzy_search_options(
    options: Vec<ConfigOptionValue>,
    query: &str,
    executor: BackgroundExecutor,
) -> Vec<ConfigOptionValue> {
    model_search::search(options, query, executor, |index, option| {
        (
            StringMatchCandidate::new(index, option.name.clone()),
            StringMatchCandidate::new(
                index,
                format!(
                    "{} {} {} {}",
                    option.name,
                    option.group.as_deref().unwrap_or_default(),
                    option.description.as_deref().unwrap_or_default(),
                    option.value.0,
                ),
            ),
        )
    })
    .await
}

fn find_option_name(
    options: &acp::SessionConfigSelectOptions,
    value_id: &acp::SessionConfigValueId,
) -> Option<String> {
    match options {
        acp::SessionConfigSelectOptions::Ungrouped(opts) => opts
            .iter()
            .find(|o| &o.value == value_id)
            .map(|o| o.name.clone()),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups.iter().find_map(|group| {
            group
                .options
                .iter()
                .find(|o| &o.value == value_id)
                .map(|o| o.name.clone())
        }),
        _ => None,
    }
}

fn count_config_options(option: &acp::SessionConfigOption) -> usize {
    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options.len(),
            acp::SessionConfigSelectOptions::Grouped(groups) => {
                groups.iter().map(|g| g.options.len()).sum()
            }
            _ => 0,
        },
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::AgentConnection;
    use fs::FakeFs;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use parking_lot::Mutex;
    use project::{AgentId, Project};
    use std::{any::Any, cell::RefCell};

    #[test]
    fn composer_uses_the_first_matching_option_for_each_toolbar_control() {
        use acp::SessionConfigOptionCategory::*;

        let select = |id, category| {
            acp::SessionConfigOption::select(
                id,
                id,
                "value",
                vec![acp::SessionConfigSelectOption::new("value", "Value")],
            )
            .category(category)
        };
        let (toolbar, overflow) = split_config_options(
            vec![
                select("model", Model),
                acp::SessionConfigOption::boolean("extra-mode", "Extra Mode", true).category(Mode),
                select("effort", ThoughtLevel),
                select("another-model", Model),
                select("speed-select", Speed),
                acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", true).category(Speed),
                acp::SessionConfigOption::boolean("tools", "Tools", true),
                acp::SessionConfigOption::select(
                    "empty-mode",
                    "Empty",
                    "none",
                    Vec::<acp::SessionConfigSelectOption>::new(),
                )
                .category(Mode),
                select("mode", Mode),
            ],
            false,
        );
        let ids = |options: Vec<acp::SessionConfigOption>| {
            options
                .into_iter()
                .map(|option| option.config_id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(toolbar), ["fast-mode", "effort", "mode", "model"]);
        assert_eq!(
            ids(overflow),
            ["extra-mode", "another-model", "speed-select", "tools"]
        );
    }

    #[gpui::test]
    fn composer_response_controls_follow_live_config(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let config_options = Rc::new(TestSessionConfigOptions::new(Vec::new()));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (composer, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            move |window, cx| {
                let options = cx
                    .new(|cx| {
                        ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
                            .with_composer_layout()
                    });
                cx.observe(&options, |_, _, cx| cx.notify()).detach();
                TestConfigComposer { options }
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());

        config_options.replace_options(vec![
            acp::SessionConfigOption::boolean("fast", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::select(
                "effort",
                "Effort",
                "medium",
                vec![
                    acp::SessionConfigSelectOption::new("medium", "Medium"),
                    acp::SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::ThoughtLevel),
            acp::SessionConfigOption::boolean("tools", "Tools", false),
        ]);
        cx.run_until_parked();

        let response = cx
            .debug_bounds("ICON-FastForwardOff")
            .expect("fast mode control");
        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        assert!(response.right() < overflow.left());
        cx.simulate_click(response.center(), Modifiers::default());
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[("fast".into(), acp::SessionConfigOptionValue::boolean(true))]
        );

        let options = composer.read_with(cx, |composer, _| composer.options.clone());
        let effort_picker_deployed = options.update_in(cx, |options, window, cx| {
            options.toggle_category_picker(
                acp::SessionConfigOptionCategory::ThoughtLevel,
                window,
                cx,
            );
            options
                .selector_for_config_id(&"effort".into(), cx)
                .and_then(|selector| selector.read(cx).picker_handle.clone())
                .is_some_and(|handle| handle.is_deployed())
        });
        assert!(effort_picker_deployed);

        use acp::SessionConfigOptionCategory::{Model, Speed, ThoughtLevel};
        let mut with_model = config_options.config_options();
        with_model.push(
            acp::SessionConfigOption::select(
                "provider-model",
                "Model",
                "provider-model-a",
                vec![acp::SessionConfigSelectOption::new("provider-model-a", "Model A")],
            )
            .category(Model),
        );
        config_options.replace_options(with_model);
        cx.run_until_parked();
        options.read_with(cx, |options, cx| {
            assert!(options.composer_selector(Model, cx).is_some());
            assert!(options.composer_selector(ThoughtLevel, cx).is_none());
            assert!(options.composer_selector(Speed, cx).is_none());
        });
        assert!(cx.debug_bounds("ICON-Filter").is_some());
        assert!(options.update_in(cx, |options, window, cx| {
            options.toggle_category_picker(ThoughtLevel, window, cx)
        }));
    }

    #[gpui::test]
    fn overflow_options_stay_editable_after_a_config_update(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let fast_mode = acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", false)
            .category(acp::SessionConfigOptionCategory::Speed);
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![fast_mode.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            let agent_server = agent_server.clone();
            move |window, cx| {
                ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());
        let initial_config_owners = Rc::strong_count(&config_options);

        config_options.replace_options(vec![
            fast_mode.clone(),
            acp::SessionConfigOption::boolean("web-search", "Web Search", false),
            acp::SessionConfigOption::select(
                "scope",
                "Scope",
                "choice-0",
                (0..PICKER_THRESHOLD)
                    .map(|index| {
                        acp::SessionConfigSelectOption::new(
                            format!("choice-{index}"),
                            format!("Choice {index}"),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .description("| Scope |\n| --- |\n| Folders the agent can see |"),
        ]);
        cx.run_until_parked();

        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        let boolean = cx
            .debug_bounds("MENU_ITEM-Web Search")
            .expect("overflow boolean row");
        cx.simulate_click(boolean.center(), Modifiers::default());
        cx.run_until_parked();

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("config-option-description").is_some());
        assert!(
            cx.debug_bounds("markdown_table").is_some(),
            "option description renders as Markdown"
        );
        cx.simulate_input("Choice 4");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();

        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[
                (
                    "web-search".into(),
                    acp::SessionConfigOptionValue::boolean(true)
                ),
                (
                    "scope".into(),
                    acp::SessionConfigOptionValue::id("choice-4")
                ),
            ]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[
                (
                    "web-search".into(),
                    Some(AgentConfigOptionValue::Boolean(true))
                ),
                (
                    "scope".into(),
                    Some(AgentConfigOptionValue::ValueId("choice-4".into()))
                ),
            ]
        );

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| {
            let menu = &view.read(cx).overflow_menu;
            menu.is_deployed() && !menu.is_focused(window, cx) && window.focused(cx).is_some()
        }));
        config_options.replace_options(vec![fast_mode]);
        cx.run_until_parked();
        draw_menu_frames(cx);
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert_eq!(
            Rc::strong_count(&config_options),
            initial_config_owners,
            "removing options must also release the open overflow menu and its picker"
        );
    }

    fn option_names(options: Vec<ConfigOptionValue>) -> Vec<String> {
        options.into_iter().map(|option| option.name).collect()
    }

    #[gpui::test]
    async fn config_option_search_matches_all_searchable_fields(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("openai/gpt-5.6-sol"),
                name: "GPT-5.6 Sol".to_string(),
                description: Some("旗舰推理模型".to_string()),
                group: Some("OpenAI".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("anthropic/claude-sonnet-4"),
                name: "Claude Sonnet 4".to_string(),
                description: None,
                group: Some("Anthropic".to_string()),
            },
        ];

        for query in [
            "GPT 5.6",
            "GPT-5.6",
            "gpt5.6 sol",
            "openai",
            "openai/gpt-5.6-sol",
            "flagship",
            "openai reasoning",
        ] {
            assert_eq!(
                option_names(fuzzy_search_options(options.clone(), query, executor.clone()).await),
                ["GPT-5.6 Sol"],
                "查询 {query:?} 应匹配 GPT 模型",
            );
        }
    }

    #[gpui::test]
    async fn config_option_search_ranks_names_before_metadata(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("reasoner"),
                name: "推理器".to_string(),
                description: Some("高推理强度".to_string()),
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("xhigh"),
                name: "极高".to_string(),
                description: None,
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("high"),
                name: "高".to_string(),
                description: Some(
                    "针对复杂任务的高强度输出,配备高级推理能力。".to_string(),
                ),
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "high", executor).await),
            ["高", "极高", "推理器"],
        );
    }

    #[gpui::test]
    async fn config_option_search_preserves_name_order_with_different_metadata(
        executor: BackgroundExecutor,
    ) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("model-a"),
                name: "模型 A".to_string(),
                description: Some("适用于复杂任务的进阶推理".to_string()),
                group: Some("提供商 A".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("b"),
                name: "Model B".to_string(),
                description: None,
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "model", executor).await),
            ["模型 A", "模型 B"],
        );
    }

    #[gpui::test]
    async fn config_option_search_returns_more_than_one_hundred_matches(
        executor: BackgroundExecutor,
    ) {
        let options = (0..101)
            .map(|index| ConfigOptionValue {
                value: acp::SessionConfigValueId::new(format!("model-{index}")),
                name: format!("模型 {index}"),
                description: None,
                group: None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            fuzzy_search_options(options, "model", executor).await.len(),
            101
        );
    }

    #[gpui::test]
    fn config_defaults_wait_for_authoritative_response(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for boolean in [false, true] {
            let agent_server = Rc::new(TestAgentServer::default());
            let offered = if boolean {
                acp::SessionConfigOption::boolean("config", "配置", false)
            } else {
                acp::SessionConfigOption::select(
                    "config",
                    "配置",
                    "auto",
                    vec![
                        acp::SessionConfigSelectOption::new("auto", "自动"),
                        acp::SessionConfigSelectOption::new("manual", "手动"),
                    ],
                )
            }
            .category(acp::SessionConfigOptionCategory::ModelConfig);
            let config_options = Rc::new(TestSessionConfigOptions::new(vec![offered.clone()]));
            let _updates = config_options.updates.borrow().receiver();
            let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
            let view = cx.update(|window, cx| {
                cx.new(|cx| {
                    ConfigOptionsView::new(
                        config_options.clone(),
                        agent_server.clone(),
                        fs,
                        None,
                        window,
                        cx,
                    )
                })
            });
            let rejected = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "接受前不持久化"
            );
            rejected
                .send(Err(anyhow::anyhow!("rejected")))
                .expect("配置响应");
            cx.run_until_parked();
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "拒绝后保留偏好设置"
            );

            let accepted = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(vec![offered.clone()]);
            accepted
                .send(Ok(vec![offered]))
                .expect("权威响应");
            cx.run_until_parked();
            let expected = if boolean {
                AgentConfigOptionValue::Boolean(false)
            } else {
                AgentConfigOptionValue::ValueId("auto".into())
            };
            assert_eq!(
                agent_server.saved_defaults.lock().as_slice(),
                &[("config".into(), Some(expected))]
            );

            let removed = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(Vec::new());
            removed.send(Ok(Vec::new())).expect("选项已移除");
            cx.run_until_parked();
            assert_eq!(
                agent_server.saved_defaults.lock().len(),
                1,
                "不保存已不存在的选项"
            );
        }
    }

    #[gpui::test]
    fn cycling_preferred_config_option_saves_selected_value_as_default(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("extra_mode", "Extra Mode", false)
                .category(acp::SessionConfigOptionCategory::Mode),
            acp::SessionConfigOption::select(
                "mode",
                "模式",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "自动"),
                    acp::SessionConfigSelectOption::new("manual", "手动"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Mode),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::Mode,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
    }

    #[gpui::test]
    fn cycling_category_falls_back_to_boolean_if_it_has_no_selector(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "网络搜索", false)
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ThoughtLevel,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "web_search".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "web_search".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_fast_mode_uses_the_boolean_speed_option(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::select(
                "speed",
                "速度",
                "standard",
                vec![acp::SessionConfigSelectOption::new("standard", "标准")],
            )
            .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::ModelConfig),
            acp::SessionConfigOption::boolean("fast_mode", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });
            view.update(cx, |view, cx| view.toggle_fast_mode(window, cx));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "fast_mode".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "fast_mode".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_category_picker_without_select_config_option_is_unhandled(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "网络搜索", false)
                .category(acp::SessionConfigOptionCategory::Model),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update({
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = agent_server;
                cx.new(|cx| {
                    ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
                })
            }
        });

        let handled = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.toggle_category_picker(acp::SessionConfigOptionCategory::Model, window, cx)
            })
        });

        assert!(!handled);
    }

    #[gpui::test]
    fn unknown_config_options_survive_live_selector_updates(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let category = acp::SessionConfigOptionCategory::Mode;
        let unknown = acp::SessionConfigOption::new(
            "mode",
            "模式",
            acp::SessionConfigKind::Other(acp::OtherSessionConfigKind::new(
                "_future",
                agent_client_protocol::schema::IndexMap::from([(
                    "currentValue".to_string(),
                    serde_json::json!({"opaque": [1, true]}),
                )]),
            )),
        )
        .category(category.clone());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![unknown.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            let config_options: Rc<dyn AgentSessionConfigOptions> = config_options.clone();
            let agent_server: Rc<dyn AgentServer> = agent_server.clone();
            cx.new(|cx| {
                ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
            })
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown.clone()]);

        config_options.replace_options(vec![
            acp::SessionConfigOption::select(
                "mode",
                "模式",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "自动"),
                    acp::SessionConfigSelectOption::new("manual", "手动"),
                ],
            )
            .category(category.clone()),
        ]);
        cx.run_until_parked();
        let selector = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 1);
                assert!(view.toggle_category_picker(category.clone(), window, cx));
                assert!(view.cycle_category_option(category.clone(), false, window, cx));
                view.selectors.first().expect("选择控件").clone()
            })
        });
        let picker = cx.update(|_, cx| selector.read(cx).picker.clone().expect("选择器"));

        config_options.replace_options(vec![unknown.clone()]);
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
            assert!(!selector.update(cx, |selector, cx| selector.toggle_picker(window, cx)));
            picker.update(cx, |picker, cx| {
                assert!(!picker.delegate.can_select(0, window, cx));
                picker.delegate.confirm(false, window, cx);
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown]);
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
    }

    #[gpui::test]
    async fn read_only_config_options_do_not_set_values_or_defaults(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions {
            read_only: true,
            ..TestSessionConfigOptions::new(vec![
                acp::SessionConfigOption::select(
                    "model",
                    "模型",
                    "child",
                    vec![acp::SessionConfigSelectOption::new("child", "Child model")],
                )
                .category(acp::SessionConfigOptionCategory::Model),
                acp::SessionConfigOption::boolean("fast", "Fast", true)
                    .category(acp::SessionConfigOptionCategory::Speed),
            ])
        });
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs.clone(),
                    None,
                    window,
                    cx,
                )
            })
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 2);
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(
                    acp::SessionConfigOptionCategory::Model,
                    window,
                    cx,
                ));
                for category in [
                    acp::SessionConfigOptionCategory::Model,
                    acp::SessionConfigOptionCategory::Speed,
                ] {
                    assert!(!view.cycle_category_option(category, false, window, cx));
                }
                view.toggle_fast_mode(window, cx);
            });
        });
        let error = cx
            .update(|window, cx| {
                set_config_option_and_default(
                    config_options.clone(),
                    agent_server.clone(),
                    "fast".into(),
                    acp::SessionConfigOptionValue::boolean(false),
                    fs,
                    window,
                    cx,
                )
            })
            .await
            .expect_err("even a stale picker cannot set a read-only value");
        assert!(error.to_string().contains("read-only"));
        assert!(config_options.set_values.borrow().is_empty());
        assert!(agent_server.saved_defaults.lock().is_empty());

        config_options.replace_options(vec![acp::SessionConfigOption::boolean(
            "fast", "Fast", false,
        )]);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.selectors.len(), 1);
            assert!(matches!(
                view.selectors.first().expect("updated selector").read(cx).current_option()
                    .expect("updated option").kind,
                acp::SessionConfigKind::Boolean(boolean) if !boolean.current_value
            ));
        });
    }

    fn init_test_ui(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    }

    fn draw_menu_frames(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
        }
    }

    struct TestConfigComposer {
        options: Entity<ConfigOptionsView>,
    }

    impl Render for TestConfigComposer {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            use acp::SessionConfigOptionCategory::{Mode, Model, Speed, ThoughtLevel};

            h_flex()
                .w_full()
                .justify_between()
                .child(h_flex().children([Mode, Model, ThoughtLevel, Speed].into_iter().filter_map(
                    |category| self.options.read(cx).composer_selector(category, cx),
                )))
                .child(self.options.clone())
        }
    }

    #[derive(Default)]
    struct TestAgentServer {
        saved_defaults: Arc<Mutex<Vec<(String, Option<AgentConfigOptionValue>)>>>,
    }

    impl AgentServer for TestAgentServer {
        fn logo(&self) -> IconName {
            IconName::ZedAssistant
        }

        fn agent_id(&self) -> AgentId {
            AgentId::new("test-agent")
        }

        fn connect(
            &self,
            _delegate: agent_servers::AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<anyhow::Result<Rc<dyn AgentConnection>>> {
            Task::ready(Err(anyhow::anyhow!("test agent server cannot connect")))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }

        fn set_default_config_option(
            &self,
            config_id: &str,
            value: Option<AgentConfigOptionValue>,
            _fs: Arc<dyn Fs>,
            _cx: &mut App,
        ) {
            self.saved_defaults
                .lock()
                .push((config_id.to_string(), value));
        }
    }

    struct TestSessionConfigOptions {
        read_only: bool,
        options: RefCell<Vec<acp::SessionConfigOption>>,
        set_values: RefCell<Vec<(String, acp::SessionConfigOptionValue)>>,
        updates: RefCell<watch::Sender<()>>,
        next_response: RefCell<
            Option<
                futures::channel::oneshot::Receiver<anyhow::Result<Vec<acp::SessionConfigOption>>>,
            >,
        >,
    }

    impl TestSessionConfigOptions {
        fn new(options: Vec<acp::SessionConfigOption>) -> Self {
            Self {
                read_only: false,
                options: RefCell::new(options),
                set_values: RefCell::new(Vec::new()),
                updates: RefCell::new(watch::channel(()).0),
                next_response: RefCell::new(None),
            }
        }

        fn defer_next_response(
            &self,
        ) -> futures::channel::oneshot::Sender<anyhow::Result<Vec<acp::SessionConfigOption>>>
        {
            let (sender, receiver) = futures::channel::oneshot::channel();
            assert!(self.next_response.borrow_mut().replace(receiver).is_none());
            sender
        }

        fn replace_options(&self, options: Vec<acp::SessionConfigOption>) {
            *self.options.borrow_mut() = options;
            self.updates.borrow_mut().send(()).expect("config watcher");
        }
    }

    impl AgentSessionConfigOptions for TestSessionConfigOptions {
        fn description_format(&self) -> acp_thread::AgentDescriptionFormat {
            acp_thread::AgentDescriptionFormat::Markdown
        }

        fn config_options(&self) -> Vec<acp::SessionConfigOption> {
            self.options.borrow().clone()
        }

        fn is_read_only(&self) -> bool {
            self.read_only
        }

        fn set_config_option(
            &self,
            config_id: acp::SessionConfigId,
            value: acp::SessionConfigOptionValue,
            cx: &mut App,
        ) -> Task<anyhow::Result<Vec<acp::SessionConfigOption>>> {
            self.set_values
                .borrow_mut()
                .push((config_id.0.to_string(), value.clone()));

            if let Some(response) = self.next_response.borrow_mut().take() {
                return cx.spawn(async move |_| response.await?);
            }
            let options = {
                let mut options = self.options.borrow_mut();
                if let Some(option) = options
                    .iter_mut()
                    .find(|option| option.config_id == config_id)
                {
                    match (&mut option.kind, value) {
                        (
                            acp::SessionConfigKind::Select(select),
                            acp::SessionConfigOptionValue::Id { value },
                        ) => {
                            select.current_value = value;
                        }
                        (
                            acp::SessionConfigKind::Boolean(boolean),
                            acp::SessionConfigOptionValue::Boolean { value },
                        ) => {
                            boolean.current_value = value;
                        }
                        _ => {}
                    }
                }
                options.clone()
            };

            self.updates.borrow_mut().send(()).expect("config watcher");
            Task::ready(Ok(options))
        }

        fn watch(&self, _cx: &mut App) -> Option<watch::Receiver<()>> {
            Some(self.updates.borrow().receiver())
        }
    }
}
