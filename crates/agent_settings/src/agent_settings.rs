mod agent_profile;
mod user_agents_md;

use std::path::{Component, Path};
use std::sync::{Arc, LazyLock};

use anyhow::Context as _;
use collections::{HashSet, IndexMap};
use fs::Fs;
use futures::channel::oneshot;
use gpui::{App, Pixels, SharedString, px};
use language_model::{LanguageModel, LanguageModelCostInfo, LanguageModelRegistry};
use project::DisableAiSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{
    AgentDockPosition, AgentTerminalShell, BuiltinSubagentContent, CustomSubagentContent,
    DockPosition, DockSide, GlobalRuleContent, IntoGpui, LanguageModelParameters,
    LanguageModelSelection, RegisterSetting, Settings, SettingsContent, SettingsStore,
    SidebarDockPosition, SidebarSide, SystemExtraRuleContent, SystemExtraRuleTarget,
    ThinkingBlockDisplay, ToolPermissionMode, update_settings_file,
    update_settings_file_with_completion,
};
use util::ResultExt as _;

/// Default size in bytes of a terminal tool command's output sent to the agent
/// when no head/tail line selection was requested. Overridable via the
/// `terminal_output_limit_bytes` agent setting.
pub const DEFAULT_TERMINAL_OUTPUT_LIMIT_BYTES: u64 = 16 * 1024;

pub use crate::agent_profile::*;
pub use crate::user_agents_md::{
    GlobalRuleChange, RuleSnapshot, UserAgentsMd, UserAgentsMdState, init as init_user_agents_md,
};

pub const SUMMARIZE_THREAD_PROMPT: &str = include_str!("prompts/summarize_thread_prompt.txt");
pub const SUMMARIZE_THREAD_DETAILED_PROMPT: &str =
    include_str!("prompts/summarize_thread_detailed_prompt.txt");
pub const COMPACTION_PROMPT: &str = include_str!("prompts/compaction_prompt.txt");

/// Bounds on the width of the threads list. They constrain the configured
/// default as well as the width the user drags to, so that no width the sidebar
/// can hold is able to crowd out the editor or collapse the list.
pub const THREADS_LIST_MIN_WIDTH: Pixels = px(200.0);
pub const THREADS_LIST_MAX_WIDTH: Pixels = px(800.0);

/// Name of the built-in subagent type that has the parent thread's tools.
pub const GENERAL_SUBAGENT_TYPE: &str = "general";
/// Name of the built-in subagent type for gathering facts.
pub const SEARCH_SUBAGENT_TYPE: &str = "scout";

pub const GENERAL_SUBAGENT_DESCRIPTION: &str = "General-purpose agent with the same tools as you. Use it for self-contained tasks that may need edits or commands.";
pub const SEARCH_SUBAGENT_DESCRIPTION: &str = "Finds code, files, and facts in the project or on the web without making changes.";
pub const SEARCH_SUBAGENT_INSTRUCTIONS: &str = "You are a scout agent. Use tools only to gather information. Do not use commands or other tools to modify files or external state. Report only relevant facts directly supported by the sources you inspected. Keep the report concise and cite file paths with line numbers for code findings, or URLs for web findings. If you cannot verify something, say so. Do not offer interpretations, inferences, judgments, or recommendations. Do not propose or attempt edits.";

/// Built-in tools that can be turned on or off per subagent type. A subagent
/// never gets `spawn_agent` or `create_plan`, so they aren't listed.
pub const SUBAGENT_TOOL_NAMES: &[&str] = &[
    "read_file",
    "grep",
    "find_path",
    "list_directory",
    "diagnostics",
    "find_references",
    "go_to_definition",
    "fetch",
    "search_web",
    "skill",
    "ask_user",
    "update_todos",
    "terminal",
    "edit_file",
    "write_file",
    "delete_path",
    "rename_symbol",
];

/// The tools the built-in search subagent has by default.
pub const DEFAULT_SEARCH_SUBAGENT_TOOLS: &[&str] = &[
    "read_file",
    "grep",
    "find_path",
    "list_directory",
    "diagnostics",
    "find_references",
    "go_to_definition",
    "fetch",
    "search_web",
    "terminal",
];

/// Whether `tool` is enabled for the subagent type `name` when its settings don't say.
pub fn default_subagent_tool_enabled(name: &str, tool: &str) -> bool {
    name != SEARCH_SUBAGENT_TYPE || DEFAULT_SEARCH_SUBAGENT_TOOLS.contains(&tool)
}

pub const DEFAULT_SUBAGENT_MCP_TOOLS: bool = true;

/// A subagent type with its settings applied over the built-in defaults.
#[derive(Clone, Debug)]
pub struct SubagentConfig {
    pub name: SharedString,
    pub is_builtin: bool,
    pub description: SharedString,
    pub instructions: Option<SharedString>,
    pub model: Option<LanguageModelSelection>,
    /// The built-in tools from [`SUBAGENT_TOOL_NAMES`] this subagent may use.
    pub tools: Vec<SharedString>,
    pub mcp_tools: bool,
}

fn resolve_subagent_tools(
    name: &str,
    overrides: Option<&IndexMap<Arc<str>, bool>>,
) -> Vec<SharedString> {
    SUBAGENT_TOOL_NAMES
        .iter()
        .filter(|tool| {
            overrides
                .and_then(|overrides| overrides.get(**tool))
                .copied()
                .unwrap_or_else(|| default_subagent_tool_enabled(name, tool))
        })
        .map(|tool| SharedString::new_static(*tool))
        .collect()
}

fn non_empty(text: &str) -> Option<SharedString> {
    let text = text.trim();
    (!text.is_empty()).then(|| SharedString::from(text.to_string()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelLayout {
    pub(crate) agent_dock: Option<AgentDockPosition>,
    pub(crate) project_panel_dock: Option<DockSide>,
    pub(crate) git_panel_dock: Option<DockPosition>,
}

impl PanelLayout {
    const AGENT: Self = Self {
        agent_dock: Some(AgentDockPosition::Left),
        project_panel_dock: Some(DockSide::Right),
        git_panel_dock: Some(DockPosition::Right),
    };

    const EDITOR: Self = Self {
        agent_dock: Some(AgentDockPosition::Right),
        project_panel_dock: Some(DockSide::Left),
        git_panel_dock: Some(DockPosition::Left),
    };

    pub fn is_agent_layout(&self) -> bool {
        *self == Self::AGENT
    }

    pub fn is_editor_layout(&self) -> bool {
        *self == Self::EDITOR
    }

    fn read_from(content: &SettingsContent) -> Self {
        Self {
            agent_dock: content.agent.as_ref().and_then(|a| a.dock),
            project_panel_dock: content.project_panel.as_ref().and_then(|p| p.dock),
            git_panel_dock: content.git_panel.as_ref().and_then(|p| p.dock),
        }
    }

    fn write_to(&self, settings: &mut SettingsContent) {
        settings.agent.get_or_insert_default().dock = self.agent_dock;
        settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
    }

    fn write_diff_to(&self, current_merged: &PanelLayout, settings: &mut SettingsContent) {
        if self.agent_dock != current_merged.agent_dock {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if self.project_panel_dock != current_merged.project_panel_dock {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if self.git_panel_dock != current_merged.git_panel_dock {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }

    fn backfill_to(&self, user_layout: &PanelLayout, settings: &mut SettingsContent) {
        if user_layout.agent_dock.is_none() {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if user_layout.project_panel_dock.is_none() {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if user_layout.git_panel_dock.is_none() {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowLayout {
    Editor(Option<PanelLayout>),
    Agent(Option<PanelLayout>),
    Custom(PanelLayout),
}

impl WindowLayout {
    pub fn agent() -> Self {
        Self::Agent(None)
    }

    pub fn editor() -> Self {
        Self::Editor(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoCompactSettings {
    pub enabled: bool,
    pub remaining_tokens: u64,
}

impl AutoCompactSettings {
    pub const DEFAULT_REMAINING_TOKENS: u64 = 30_000;
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct AgentSettings {
    pub enabled: bool,
    pub code_mode: bool,
    pub fast_context_search: Option<bool>,
    pub fast_context_search_model: Option<LanguageModelSelection>,
    pub button: bool,
    pub dock: AgentDockPosition,
    pub flexible: bool,
    pub max_idle_retained_threads: usize,
    pub threads_sidebar: ThreadsSidebarSettings,
    pub default_width: Pixels,
    pub default_height: Pixels,
    pub max_content_width: Option<Pixels>,
    pub default_model: Option<LanguageModelSelection>,
    pub subagent_model: Option<LanguageModelSelection>,
    pub subagents: SubagentsSettings,
    /// `None` until the user configures global rules; `AGENTS.md` is only
    /// generated from the rules once they are configured.
    pub global_rules: Option<Vec<GlobalRuleContent>>,
    pub system_extra_rules: Vec<SystemExtraRuleContent>,
    pub inline_assistant_model: Option<LanguageModelSelection>,
    pub inline_assistant_use_streaming_tools: bool,
    pub commit_message_model: Option<LanguageModelSelection>,
    pub commit_message_include_project_rules: bool,
    pub commit_message_system_prompt: String,
    pub commit_message_instructions: Option<String>,
    pub thread_summary_model: Option<LanguageModelSelection>,
    pub goal_review_model: Option<LanguageModelSelection>,
    pub compaction_model: Option<LanguageModelSelection>,
    pub inline_alternatives: Vec<LanguageModelSelection>,
    pub favorite_models: Vec<LanguageModelSelection>,
    pub model_picker_hidden_models: Vec<String>,
    pub model_efforts: IndexMap<String, String>,
    pub antigravity_context_windows: IndexMap<String, u64>,
    pub default_profile: AgentProfileId,
    pub profiles: IndexMap<AgentProfileId, AgentProfileSettings>,

    pub prevent_idle_sleep: bool,
    pub terminal_shell: AgentTerminalShell,
    pub single_file_review: bool,
    pub model_parameters: Vec<LanguageModelParameters>,
    pub auto_compact: AutoCompactSettings,
    pub expand_edit_card: bool,
    pub expand_terminal_card: bool,
    pub thinking_display: ThinkingBlockDisplay,
    pub cancel_generation_on_terminal_stop: bool,
    pub use_modifier_to_send: bool,
    pub message_editor_min_lines: usize,
    pub show_merge_conflict_indicator: bool,
    pub auto_generate_thread_titles: bool,
    pub tavily_api_key: Option<String>,
    pub tool_permissions: ToolPermissions,
    pub terminal_output_limit_bytes: u64,
}

/// The contents of the user-global `AGENTS.md` generated from the enabled rules.
pub fn merged_global_rules(rules: &[GlobalRuleContent]) -> String {
    rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(|rule| rule.content.trim())
        .filter(|content| !content.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn model_family(model_id: &str) -> Option<String> {
    let name = model_id.rsplit('/').next()?;
    let prefix = name
        .split(|character: char| !character.is_ascii_alphabetic())
        .next()?
        .to_ascii_lowercase();
    match prefix.as_str() {
        "" => None,
        "chatgpt" => Some("gpt".into()),
        _ => Some(prefix),
    }
}

pub fn merged_system_extra_rules(rules: &[SystemExtraRuleContent], model_id: &str) -> String {
    let model_family = model_family(model_id);
    rules
        .iter()
        .filter(|rule| {
            rule.enabled
                && match &rule.target {
                    SystemExtraRuleTarget::All => true,
                    SystemExtraRuleTarget::Families(families) => model_family
                        .as_ref()
                        .is_some_and(|family| families.contains(family)),
                }
        })
        .map(|rule| rule.content.trim())
        .filter(|content| !content.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[derive(Clone, Debug)]
pub struct SubagentsSettings {
    pub enabled: bool,
    pub search_model: Option<LanguageModelSelection>,
    pub general: BuiltinSubagentContent,
    pub search: BuiltinSubagentContent,
    pub custom: IndexMap<Arc<str>, CustomSubagentContent>,
}

impl AgentSettings {
    /// The built-in subagent types followed by the custom ones. Custom types
    /// named like a built-in type are skipped.
    pub fn subagent_configs(&self) -> Vec<SubagentConfig> {
        let builtin = |name: &'static str,
                       overrides: &BuiltinSubagentContent,
                       description: &'static str,
                       instructions: Option<&'static str>,
                       model: Option<LanguageModelSelection>| {
            SubagentConfig {
                name: name.into(),
                is_builtin: true,
                description: overrides
                    .description
                    .as_deref()
                    .and_then(non_empty)
                    .unwrap_or_else(|| description.into()),
                instructions: match overrides.instructions.as_deref() {
                    Some(instructions) => non_empty(instructions),
                    None => instructions.map(SharedString::new_static),
                },
                model,
                tools: resolve_subagent_tools(name, overrides.tools.as_ref()),
                mcp_tools: overrides
                    .mcp_tools
                    .unwrap_or(DEFAULT_SUBAGENT_MCP_TOOLS),
            }
        };
        let mut configs = vec![
            builtin(
                GENERAL_SUBAGENT_TYPE,
                &self.subagents.general,
                GENERAL_SUBAGENT_DESCRIPTION,
                None,
                self.subagent_model.clone(),
            ),
            builtin(
                SEARCH_SUBAGENT_TYPE,
                &self.subagents.search,
                SEARCH_SUBAGENT_DESCRIPTION,
                Some(SEARCH_SUBAGENT_INSTRUCTIONS),
                self.subagents.search_model.clone(),
            ),
        ];
        configs.extend(
            self.subagents
                .custom
                .iter()
                .filter(|(name, _)| {
                    !matches!(name.as_ref(), GENERAL_SUBAGENT_TYPE | SEARCH_SUBAGENT_TYPE)
                })
                .map(|(name, custom)| SubagentConfig {
                    name: SharedString::from(name.to_string()),
                    is_builtin: false,
                    description: custom.description.clone().into(),
                    instructions: custom.instructions.as_deref().and_then(non_empty),
                    model: custom.model.clone(),
                    tools: resolve_subagent_tools(name, custom.tools.as_ref()),
                    mcp_tools: custom.mcp_tools.unwrap_or(DEFAULT_SUBAGENT_MCP_TOOLS),
                }),
        );
        configs
    }

    /// The subagent type named `name`, or the general type when `name` is `None`.
    pub fn subagent_config(&self, name: Option<&str>) -> Option<SubagentConfig> {
        let name = name.unwrap_or(GENERAL_SUBAGENT_TYPE);
        let configs = self.subagent_configs();
        configs
            .iter()
            .find(|config| config.name.as_ref() == name)
            .or_else(|| {
                if name == "search" {
                    configs
                        .iter()
                        .find(|config| config.name.as_ref() == SEARCH_SUBAGENT_TYPE)
                } else {
                    None
                }
            })
            .cloned()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadsSidebarSettings {
    pub position: SidebarDockPosition,
    pub default_width: Pixels,
}

pub struct FastContextSearch {
    pub enabled: bool,
    pub model: Option<LanguageModel>,
}

impl FastContextSearch {
    pub fn input_price(model: &LanguageModel) -> Option<f64> {
        match &model.cost_info {
            Some(LanguageModelCostInfo::TokenCost { input_token_cost_per_1m, .. }) => {
                Some(*input_token_cost_per_1m)
            }
            _ => None,
        }
    }
}

impl AgentSettings {
    pub fn resolve_fast_context_search(&self, cx: &App) -> FastContextSearch {
        let mut models = LanguageModelRegistry::read_global(cx)
            .visible_providers()
            .into_iter()
            .filter(|provider| provider.is_added(cx) && provider.is_authenticated(cx))
            .flat_map(|provider| provider.provided_models(cx))
            .filter(|model| model.disabled_reason.is_none() && model.supports_tools());
        let model = if let Some(selection) = &self.fast_context_search_model {
            models.find(|model| {
                selection.provider.0 == model.provider_id.0.as_ref()
                    && selection.model == model.id.0.as_ref()
            })
        } else {
            models
                .filter_map(|model| Some((FastContextSearch::input_price(&model)?, model)))
                .min_by(|(left_price, left), (right_price, right)| {
                    left_price.total_cmp(right_price)
                        .then_with(|| left.provider_id.0.cmp(&right.provider_id.0))
                        .then_with(|| left.id.0.cmp(&right.id.0))
                })
                .map(|(_, model)| model)
        };
        let enabled = self.fast_context_search.unwrap_or(false);
        FastContextSearch { enabled, model }
    }

    pub fn enabled(&self, cx: &App) -> bool {
        self.enabled && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn temperature_for_model(model: &LanguageModel, cx: &App) -> Option<f32> {
        let settings = Self::get_global(cx);
        for setting in settings.model_parameters.iter().rev() {
            if let Some(provider) = &setting.provider
                && provider.0 != model.provider_id().0
            {
                continue;
            }
            if let Some(setting_model) = &setting.model
                && *setting_model != model.id().0
            {
                continue;
            }
            return setting.temperature;
        }
        return None;
    }

    pub fn sidebar_side(&self) -> SidebarSide {
        match self.threads_sidebar.position {
            SidebarDockPosition::Left => SidebarSide::Left,
            SidebarDockPosition::Right => SidebarSide::Right,
        }
    }

    pub fn set_message_editor_max_lines(&self) -> usize {
        self.message_editor_min_lines * 2
    }

    pub fn favorite_model_ids(&self) -> HashSet<SharedString> {
        self.favorite_models
            .iter()
            .map(|sel| SharedString::from(format!("{}/{}", sel.provider.0, sel.model)))
            .collect()
    }

    /// The options saved for `model`, with the effort last chosen for it.
    pub fn selection_for_model(&self, model: &LanguageModel) -> LanguageModelSelection {
        let provider_id = model.provider_id();
        let model_id = model.id();
        let saved = self
            .favorite_models
            .iter()
            .chain(self.default_model.iter())
            .find(|selection| {
                selection.provider.0 == provider_id.0.as_ref()
                    && selection.model == model_id.0.as_ref()
            });
        let mut selection = language_model_to_selection(model, saved);
        if let Some(effort) = self
            .model_efforts
            .get(&format!("{}/{}", provider_id.0, model_id.0))
            && model
                .supported_effort_levels()
                .iter()
                .any(|level| level.value.as_ref() == effort.as_str())
        {
            selection.effort = Some(effort.clone());
        }
        selection
    }
}

pub fn language_model_to_selection(
    model: &LanguageModel,
    override_selection: Option<&LanguageModelSelection>,
) -> LanguageModelSelection {
    let provider = model.provider_id().0.to_string().into();
    let model_name = model.id().0.to_string();
    match override_selection {
        Some(current) => LanguageModelSelection {
            provider,
            model: model_name,
            effort: current
                .effort
                .clone()
                .filter(|value| {
                    model
                        .supported_effort_levels()
                        .iter()
                        .any(|level| level.value.as_ref() == value.as_str())
                })
                .or_else(|| {
                    model
                        .default_effort_level()
                        .map(|effort| effort.value.to_string())
                }),
            speed: current.speed.filter(|speed| model.supports_speed(*speed)),
            context_window: current
                .context_window
                .filter(|window| *window != model.max_token_count()),
        },
        None => LanguageModelSelection {
            provider,
            model: model_name,
            effort: model
                .default_effort_level()
                .map(|effort| effort.value.to_string()),
            speed: None,
            context_window: None,
        },
    }
}

impl AgentSettings {
    pub fn get_layout(cx: &App) -> WindowLayout {
        let store = cx.global::<SettingsStore>();
        let merged = store.merged_settings();
        let user_layout = store
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();
        let merged_layout = PanelLayout::read_from(merged);

        if merged_layout.is_agent_layout() {
            return WindowLayout::Agent(Some(user_layout));
        }

        if merged_layout.is_editor_layout() {
            return WindowLayout::Editor(Some(user_layout));
        }

        WindowLayout::Custom(user_layout)
    }

    pub fn backfill_editor_layout(fs: Arc<dyn Fs>, cx: &App) {
        let user_layout = cx
            .global::<SettingsStore>()
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();

        update_settings_file(fs, cx, move |settings, _cx| {
            PanelLayout::EDITOR.backfill_to(&user_layout, settings);
        });
    }

    pub fn set_layout(
        layout: WindowLayout,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let merged = PanelLayout::read_from(cx.global::<SettingsStore>().merged_settings());

        match layout {
            WindowLayout::Agent(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::AGENT.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Editor(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::EDITOR.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Agent(Some(saved))
            | WindowLayout::Editor(Some(saved))
            | WindowLayout::Custom(saved) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    saved.write_to(settings);
                })
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfileId(pub Arc<str>);

impl AgentProfileId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AgentProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Default for AgentProfileId {
    fn default() -> Self {
        Self("write".into())
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolPermissions {
    /// Global default permission when no tool-specific rules or patterns match.
    pub default: ToolPermissionMode,
    pub tools: collections::HashMap<Arc<str>, ToolRules>,
}

impl ToolPermissions {
    /// Returns all invalid regex patterns across all tools.
    pub fn invalid_patterns(&self) -> Vec<&InvalidRegexPattern> {
        self.tools
            .values()
            .flat_map(|rules| rules.invalid_patterns.iter())
            .collect()
    }

    /// Returns true if any tool has invalid regex patterns.
    pub fn has_invalid_patterns(&self) -> bool {
        self.tools
            .values()
            .any(|rules| !rules.invalid_patterns.is_empty())
    }
}

/// Represents a regex pattern that failed to compile.
#[derive(Clone, Debug)]
pub struct InvalidRegexPattern {
    /// The pattern string that failed to compile.
    pub pattern: String,
    /// Which rule list this pattern was in (e.g., "always_deny", "always_allow", "always_confirm").
    pub rule_type: String,
    /// The error message from the regex compiler.
    pub error: String,
}

#[derive(Clone, Debug, Default)]
pub struct ToolRules {
    pub default: Option<ToolPermissionMode>,
    pub always_allow: Vec<CompiledRegex>,
    pub always_deny: Vec<CompiledRegex>,
    pub always_confirm: Vec<CompiledRegex>,
    /// Patterns that failed to compile. If non-empty, tool calls should be blocked.
    pub invalid_patterns: Vec<InvalidRegexPattern>,
}

#[derive(Clone)]
pub struct CompiledRegex {
    pub pattern: String,
    pub case_sensitive: bool,
    pub regex: regex::Regex,
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRegex")
            .field("pattern", &self.pattern)
            .field("case_sensitive", &self.case_sensitive)
            .finish()
    }
}

impl CompiledRegex {
    pub fn new(pattern: &str, case_sensitive: bool) -> Option<Self> {
        Self::try_new(pattern, case_sensitive).ok()
    }

    pub fn try_new(pattern: &str, case_sensitive: bool) -> Result<Self, regex::Error> {
        let regex = regex::RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()?;
        Ok(Self {
            pattern: pattern.to_string(),
            case_sensitive,
            regex,
        })
    }

    pub fn is_match(&self, input: &str) -> bool {
        self.regex.is_match(input)
    }
}

pub const HARDCODED_SECURITY_DENIAL_MESSAGE: &str = "Blocked by built-in security rule. This operation is considered too \
     harmful to be allowed, and cannot be overridden by settings.";

/// Security rules that are always enforced and cannot be overridden by any setting.
/// These protect against catastrophic operations like wiping filesystems.
pub struct HardcodedSecurityRules {
    pub terminal_deny: Vec<CompiledRegex>,
}

pub static HARDCODED_SECURITY_RULES: LazyLock<HardcodedSecurityRules> = LazyLock::new(|| {
    const FLAGS: &str = r"(--[a-zA-Z0-9][-a-zA-Z0-9_]*(=[^\s]*)?\s+|-[a-zA-Z]+\s+)*";
    const TRAILING_FLAGS: &str = r"(\s+--[a-zA-Z0-9][-a-zA-Z0-9_]*(=[^\s]*)?|\s+-[a-zA-Z]+)*\s*";

    HardcodedSecurityRules {
        terminal_deny: vec![
            // Recursive deletion of root - "rm -rf /", "rm -rf /*"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?/\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("硬编码正则表达式应能编译"),
            // Recursive deletion of home via tilde - "rm -rf ~", "rm -rf ~/"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?~/?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("硬编码正则表达式应能编译"),
            // Recursive deletion of home via env var - "rm -rf $HOME", "rm -rf ${HOME}"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?(\$HOME|\$\{{HOME\}})/?(\*)?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("硬编码正则表达式应能编译"),
            // Recursive deletion of current directory - "rm -rf .", "rm -rf ./"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?\./?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("硬编码正则表达式应能编译"),
            // Recursive deletion of parent directory - "rm -rf ..", "rm -rf ../"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?\.\./?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("硬编码正则表达式应能编译"),
        ],
    }
});

/// Checks if input matches any hardcoded security rules that cannot be bypassed.
/// Returns the denial reason string if blocked, None otherwise.
///
/// `terminal_tool_name` should be the tool name used for the terminal tool
/// (e.g. `"terminal"`). `extracted_commands` can optionally provide parsed
/// sub-commands for chained command checking; callers with access to a shell
/// parser should extract sub-commands and pass them here.
pub fn check_hardcoded_security_rules(
    tool_name: &str,
    terminal_tool_name: &str,
    input: &str,
    extracted_commands: Option<&[String]>,
) -> Option<String> {
    if tool_name != terminal_tool_name {
        return None;
    }

    let rules = &*HARDCODED_SECURITY_RULES;
    let terminal_patterns = &rules.terminal_deny;

    if matches_hardcoded_patterns(input, terminal_patterns) {
        return Some(HARDCODED_SECURITY_DENIAL_MESSAGE.into());
    }

    if let Some(commands) = extracted_commands {
        for command in commands {
            if matches_hardcoded_patterns(command, terminal_patterns) {
                return Some(HARDCODED_SECURITY_DENIAL_MESSAGE.into());
            }
        }
    }

    None
}

fn matches_hardcoded_patterns(command: &str, patterns: &[CompiledRegex]) -> bool {
    for pattern in patterns {
        if pattern.is_match(command) {
            return true;
        }
    }

    for expanded in expand_rm_to_single_path_commands(command) {
        for pattern in patterns {
            if pattern.is_match(&expanded) {
                return true;
            }
        }
    }

    false
}

fn expand_rm_to_single_path_commands(command: &str) -> Vec<String> {
    let trimmed = command.trim();

    let first_token = trimmed.split_whitespace().next();
    if !first_token.is_some_and(|t| t.eq_ignore_ascii_case("rm")) {
        return vec![];
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let mut flags = Vec::new();
    let mut paths = Vec::new();
    let mut past_double_dash = false;

    for part in parts.iter().skip(1) {
        if !past_double_dash && *part == "--" {
            past_double_dash = true;
            flags.push(*part);
            continue;
        }
        if !past_double_dash && part.starts_with('-') {
            flags.push(*part);
        } else {
            paths.push(*part);
        }
    }

    let flags_str = if flags.is_empty() {
        String::new()
    } else {
        format!("{} ", flags.join(" "))
    };

    let mut results = Vec::new();
    for path in &paths {
        if path.starts_with('$') {
            let home_prefix = if path.starts_with("${HOME}") {
                Some("${HOME}")
            } else if path.starts_with("$HOME") {
                Some("$HOME")
            } else {
                None
            };

            if let Some(prefix) = home_prefix {
                let suffix = &path[prefix.len()..];
                if suffix.is_empty() {
                    results.push(format!("rm {flags_str}{path}"));
                } else if suffix.starts_with('/') {
                    let normalized_suffix = normalize_path(suffix);
                    let reconstructed = if normalized_suffix == "/" {
                        prefix.to_string()
                    } else {
                        format!("{prefix}{normalized_suffix}")
                    };
                    results.push(format!("rm {flags_str}{reconstructed}"));
                } else {
                    results.push(format!("rm {flags_str}{path}"));
                }
            } else {
                results.push(format!("rm {flags_str}{path}"));
            }
            continue;
        }

        let mut normalized = normalize_path(path);
        if normalized.is_empty() && !Path::new(path).has_root() {
            normalized = ".".to_string();
        }

        results.push(format!("rm {flags_str}{normalized}"));
    }

    results
}

pub fn normalize_path(raw: &str) -> String {
    let is_absolute = Path::new(raw).has_root();
    let mut components: Vec<&str> = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if components.last() == Some(&"..") {
                    components.push("..");
                } else if !components.is_empty() {
                    components.pop();
                } else if !is_absolute {
                    components.push("..");
                }
            }
            Component::Normal(segment) => {
                if let Some(s) = segment.to_str() {
                    components.push(s);
                }
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let joined = components.join("/");
    if is_absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

impl Settings for AgentSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let agent = content.agent.clone().unwrap();
        let threads_sidebar = agent.threads_sidebar.unwrap();
        Self {
            enabled: agent.enabled.unwrap(),
            code_mode: agent.code_mode.unwrap_or(false),
            fast_context_search: agent.fast_context_search,
            fast_context_search_model: agent.fast_context_search_model,
            button: agent.button.unwrap(),
            dock: agent.dock.unwrap(),
            max_idle_retained_threads: agent.max_idle_retained_threads.unwrap(),
            threads_sidebar: ThreadsSidebarSettings {
                position: threads_sidebar.position.unwrap(),
                // Clamped once here so that every reader gets a width the sidebar can
                // actually hold, rather than each call site having to remember to.
                default_width: threads_sidebar
                    .default_width
                    .unwrap()
                    .into_gpui()
                    .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH),
            },
            default_width: agent.default_width.unwrap().into_gpui(),
            default_height: agent.default_height.unwrap().into_gpui(),
            max_content_width: if agent.limit_content_width.unwrap() {
                Some(agent.max_content_width.unwrap().into_gpui())
            } else {
                None
            },
            flexible: agent.flexible.unwrap(),
            default_model: agent.default_model,
            subagent_model: agent.subagent_model,
            subagents: {
                let subagents = agent.subagents.unwrap();
                SubagentsSettings {
                    enabled: subagents.enabled.unwrap(),
                    search_model: subagents.search_model,
                    general: subagents.general.unwrap_or_default(),
                    search: subagents.search.unwrap_or_default(),
                    custom: subagents.custom.unwrap_or_default(),
                }
            },
            global_rules: agent.global_rules,
            system_extra_rules: agent.system_extra_rules.unwrap_or_default(),
            inline_assistant_model: agent.inline_assistant_model,
            inline_assistant_use_streaming_tools: agent
                .inline_assistant_use_streaming_tools
                .unwrap_or(true),
            commit_message_include_project_rules: agent
                .commit_message_include_project_rules
                .unwrap(),
            commit_message_model: agent.commit_message_model,
            commit_message_system_prompt: agent
                .commit_message_system_prompt
                .filter(|prompt| !prompt.trim().is_empty())
                .unwrap_or_else(|| {
                    include_str!("../../git_ui/src/commit_message_prompt.txt").to_string()
                }),
            commit_message_instructions: agent.commit_message_instructions,
            thread_summary_model: agent.thread_summary_model,
            goal_review_model: agent.goal_review_model,
            compaction_model: agent.compaction_model,
            inline_alternatives: agent.inline_alternatives.unwrap_or_default(),
            favorite_models: agent.favorite_models,
            model_picker_hidden_models: agent.model_picker_hidden_models.unwrap_or_default(),
            model_efforts: agent.model_efforts,
            antigravity_context_windows: agent.antigravity_context_windows,
            default_profile: AgentProfileId(agent.default_profile.unwrap()),
            profiles: agent
                .profiles
                .unwrap()
                .into_iter()
                .map(|(key, val)| (AgentProfileId(key), val.into()))
                .collect(),

            prevent_idle_sleep: agent.prevent_idle_sleep.unwrap(),
            terminal_shell: agent.terminal_shell.unwrap(),
            single_file_review: agent.single_file_review.unwrap(),
            model_parameters: agent.model_parameters,
            auto_compact: {
                let auto_compact = agent.auto_compact.unwrap();
                AutoCompactSettings {
                    enabled: auto_compact.enabled.unwrap(),
                    remaining_tokens: auto_compact
                        .threshold
                        .map(|threshold| threshold.get())
                        .unwrap_or(AutoCompactSettings::DEFAULT_REMAINING_TOKENS),
                }
            },
            expand_edit_card: agent.expand_edit_card.unwrap(),
            expand_terminal_card: agent.expand_terminal_card.unwrap(),
            thinking_display: agent.thinking_display.unwrap(),
            cancel_generation_on_terminal_stop: agent.cancel_generation_on_terminal_stop.unwrap(),
            use_modifier_to_send: agent.use_modifier_to_send.unwrap(),
            message_editor_min_lines: agent.message_editor_min_lines.unwrap(),
            show_merge_conflict_indicator: agent.show_merge_conflict_indicator.unwrap(),
            auto_generate_thread_titles: agent.auto_generate_thread_titles.unwrap(),
            tavily_api_key: agent
                .tavily_api_key
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty()),
            tool_permissions: compile_tool_permissions(agent.tool_permissions),
            terminal_output_limit_bytes: agent
                .terminal_output_limit_bytes
                .unwrap_or(DEFAULT_TERMINAL_OUTPUT_LIMIT_BYTES),
        }
    }
}

fn compile_tool_permissions(content: Option<settings::ToolPermissionsContent>) -> ToolPermissions {
    let Some(content) = content else {
        return ToolPermissions::default();
    };

    let tools = content
        .tools
        .into_iter()
        .map(|(tool_name, rules_content)| {
            let mut invalid_patterns = Vec::new();

            let (always_allow, allow_errors) = compile_regex_rules(
                rules_content.always_allow.map(|v| v.0).unwrap_or_default(),
                "always_allow",
            );
            invalid_patterns.extend(allow_errors);

            let (always_deny, deny_errors) = compile_regex_rules(
                rules_content.always_deny.map(|v| v.0).unwrap_or_default(),
                "always_deny",
            );
            invalid_patterns.extend(deny_errors);

            let (always_confirm, confirm_errors) = compile_regex_rules(
                rules_content
                    .always_confirm
                    .map(|v| v.0)
                    .unwrap_or_default(),
                "always_confirm",
            );
            invalid_patterns.extend(confirm_errors);

            // Log invalid patterns for debugging. Users will see an error when they
            // attempt to use a tool with invalid patterns in their settings.
            for invalid in &invalid_patterns {
                log::error!(
                    "tool_permissions 中 '{}' 工具的无效正则表达式模式 ({}): '{}' - {}",
                    tool_name,
                    invalid.rule_type,
                    invalid.pattern,
                    invalid.error,
                );
            }

            let rules = ToolRules {
                // Preserve tool-specific default; None means fall back to global default at decision time
                default: rules_content.default,
                always_allow,
                always_deny,
                always_confirm,
                invalid_patterns,
            };
            (tool_name, rules)
        })
        .collect();

    ToolPermissions {
        default: content.default.unwrap_or_default(),
        tools,
    }
}

fn compile_regex_rules(
    rules: Vec<settings::ToolRegexRule>,
    rule_type: &str,
) -> (Vec<CompiledRegex>, Vec<InvalidRegexPattern>) {
    let mut compiled = Vec::new();
    let mut errors = Vec::new();

    for rule in rules {
        if rule.pattern.is_empty() {
            errors.push(InvalidRegexPattern {
                pattern: rule.pattern,
                rule_type: rule_type.to_string(),
                error: "不允许使用空的正则表达式模式".to_string(),
            });
            continue;
        }
        let case_sensitive = rule.case_sensitive.unwrap_or(false);
        match CompiledRegex::try_new(&rule.pattern, case_sensitive) {
            Ok(regex) => compiled.push(regex),
            Err(error) => {
                errors.push(InvalidRegexPattern {
                    pattern: rule.pattern,
                    rule_type: rule_type.to_string(),
                    error: error.to_string(),
                });
            }
        }
    }

    (compiled, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, px};
    use serde_json::json;
    use settings::{ToolPermissionMode, ToolPermissionsContent};

    #[gpui::test]
    fn test_terminal_output_limit_bytes_defaults(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            let settings = AgentSettings::get_global(cx);
            assert_eq!(
                settings.terminal_output_limit_bytes,
                DEFAULT_TERMINAL_OUTPUT_LIMIT_BYTES
            );
        });
    }

    #[gpui::test]
    fn test_terminal_output_limit_bytes_user_override(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store.update_user_settings(cx, |content| {
                let agent = content.agent.get_or_insert_with(Default::default);
                agent.terminal_output_limit_bytes = Some(4096);
            });
            cx.set_global(store);
            let settings = AgentSettings::get_global(cx);
            assert_eq!(settings.terminal_output_limit_bytes, 4096);
        });
    }

    #[test]
    fn subagent_defaults_use_file_references_not_excerpt_grants() {
        for role in [GENERAL_SUBAGENT_TYPE, SEARCH_SUBAGENT_TYPE] {
            let tools = resolve_subagent_tools(role, None);
            assert!(tools.iter().any(|tool| tool.as_ref() == "read_file"));
            assert!(!tools.iter().any(|tool| tool.as_ref() == "read_delegation_context"));
        }
    }

    #[test]
    fn test_system_extra_rules_model_families() {
        for (model, family) in [
            ("gpt-5.6-sol", Some("gpt")),
            ("ChatGPT-4o-latest", Some("gpt")),
            ("deepseek-ai/DeepSeek-V3", Some("deepseek")),
            ("anthropic/claude-sonnet-4-6", Some("claude")),
            ("qwen3.5", Some("qwen")),
            ("vendor/123", None),
        ] {
            assert_eq!(model_family(model).as_deref(), family, "{model}");
        }
    }

    #[test]
    fn test_system_extra_rules_match_and_merge_in_save_order() {
        let settings_json = json!({
            "system_extra_rules": [
                {"content": "  first  ", "enabled": true, "target": {"families": ["gpt", "deepseek"]}},
                {"content": "disabled", "enabled": false, "target": "all"},
                {"content": " \n ", "enabled": true, "target": "all"},
                {"content": "second", "enabled": true, "target": "all"},
                {"content": "third", "enabled": true, "target": {"families": ["gpt"]}}
            ]
        });
        let settings: settings::AgentSettingsContent =
            serde_json::from_value(settings_json.clone()).expect("valid system extra rules");
        assert_eq!(
            serde_json::to_value(&settings).expect("serializable agent settings")["system_extra_rules"],
            settings_json["system_extra_rules"],
        );
        let rules = settings.system_extra_rules.expect("configured rules");
        assert_eq!(merged_system_extra_rules(&rules, "GPT-5"), "first\n\nsecond\n\nthird");
        assert_eq!(merged_system_extra_rules(&rules, "DeepSeek-V3"), "first\n\nsecond");
        assert_eq!(merged_system_extra_rules(&rules, "gptish-5"), "second");
        assert_eq!(merged_system_extra_rules(&rules, "123"), "second");
        assert!(merged_system_extra_rules(&[], "GPT-5").is_empty());
    }

    #[test]
    fn test_compiled_regex_case_insensitive() {
        let regex = CompiledRegex::new("rm\\s+-rf", false).unwrap();
        assert!(regex.is_match("rm -rf /"));
        assert!(regex.is_match("RM -RF /"));
        assert!(regex.is_match("Rm -Rf /"));
    }

    #[test]
    fn test_compiled_regex_case_sensitive() {
        let regex = CompiledRegex::new("DROP\\s+TABLE", true).unwrap();
        assert!(regex.is_match("DROP TABLE users"));
        assert!(!regex.is_match("drop table users"));
    }

    #[test]
    fn test_invalid_regex_returns_none() {
        let result = CompiledRegex::new("[invalid(regex", false);
        assert!(result.is_none());
    }

    #[gpui::test]
    fn test_code_mode_defaults_off_and_updates_live(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        assert!(!AgentSettings::get_global(cx).code_mode);

        for (content, expected) in [
            (r#"{"agent":{"code_mode":true}}"#, true),
            (r#"{"agent":{"code_mode":false}}"#, false),
            (r#"{"agent":{"code_mode":null}}"#, false),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(content, cx).expect("load settings");
            });
            assert_eq!(AgentSettings::get_global(cx).code_mode, expected);
        }
    }

    #[gpui::test]
    fn test_prevent_idle_sleep_defaults_to_true_and_follows_user_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        assert!(AgentSettings::get_global(cx).prevent_idle_sleep);

        for (content, expected) in [
            (r#"{"agent": {"prevent_idle_sleep": false}}"#, false),
            (r#"{"agent": {"prevent_idle_sleep": true}}"#, true),
            (r#"{"agent": {"prevent_idle_sleep": null}}"#, true),
            (r#"{"agent": {}}"#, true),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).prevent_idle_sleep,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        for (content, expected_position, expected_width) in [
            (r#"{}"#, SidebarDockPosition::Right, px(230.)),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right", "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "left" } } }"#,
                SidebarDockPosition::Left,
                px(230.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": null, "default_width": null } } }"#,
                SidebarDockPosition::Right,
                px(230.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": null } }"#,
                SidebarDockPosition::Right,
                px(230.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5 } } }"#,
                SidebarDockPosition::Right,
                THREADS_LIST_MIN_WIDTH,
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5000 } } }"#,
                SidebarDockPosition::Right,
                THREADS_LIST_MAX_WIDTH,
            ),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings load");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(
                settings.threads_sidebar.position, expected_position,
                "{content}"
            );
            assert_eq!(
                settings.threads_sidebar.default_width, expected_width,
                "{content}"
            );
            assert_eq!(
                settings.sidebar_side(),
                match expected_position {
                    SidebarDockPosition::Left => SidebarSide::Left,
                    SidebarDockPosition::Right => SidebarSide::Right,
                },
                "{content}"
            );
            assert_eq!(settings.default_width, px(640.), "{content}");
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings_edit_and_reset_clears_legacy_keys(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        #[derive(Clone, Copy)]
        enum Field {
            Position,
            DefaultWidth,
        }

        let cases = [
            (Field::Position, "sidebar_side"),
            (Field::DefaultWidth, "threads_sidebar_default_width"),
        ];

        let content = r#"
            {
                // This comment and the unrelated setting should survive edits.
                "agent": {
                    "sidebar_side": "right",
                    "threads_sidebar_default_width": 420,
                    "threads_sidebar": {
                        "position": "left",
                        "default_width": 360
                    }
                },
                "unrelated": { "keep": true }
            }
        "#;

        for (field, legacy_key) in cases {
            let mut rewrite = |old_text: String, set_value: bool| {
                SettingsStore::update_global(cx, |store, _| {
                    store
                        .new_text_for_update(old_text, |settings| {
                            let agent = settings.agent.get_or_insert_default();
                            match field {
                                Field::Position => agent.set_threads_sidebar_position(
                                    set_value.then_some(SidebarDockPosition::Right),
                                ),
                                Field::DefaultWidth => agent.set_threads_sidebar_default_width(
                                    set_value.then_some(500.0.into()),
                                ),
                            }
                        })
                        .expect("settings update should succeed")
                })
            };
            let assert_legacy_edit = |text: &str| {
                let value: serde_json_lenient::Value =
                    serde_json_lenient::from_str(text).expect("rewritten settings are valid");
                let agent = value
                    .get("agent")
                    .and_then(serde_json_lenient::Value::as_object)
                    .expect("agent settings should remain an object");
                assert!(
                    !agent.contains_key(legacy_key),
                    "{legacy_key} was not removed"
                );
                for sibling in ["sidebar_side", "threads_sidebar_default_width"] {
                    if sibling != legacy_key {
                        assert!(agent.contains_key(sibling), "{sibling} was not preserved");
                    }
                }
                assert_eq!(
                    value
                        .get("unrelated")
                        .and_then(serde_json_lenient::Value::as_object)
                        .and_then(|object| object.get("keep"))
                        .and_then(serde_json_lenient::Value::as_bool),
                    Some(true)
                );
                assert!(text.contains("This comment and the unrelated setting"));
            };

            let reset_text = rewrite(content.to_string(), false);
            assert_legacy_edit(&reset_text);
            let set_text = rewrite(content.to_string(), true);
            assert_legacy_edit(&set_text);
            let reset_after_set_text = rewrite(set_text, false);
            assert_legacy_edit(&reset_after_set_text);

            let expected_width = match field {
                Field::DefaultWidth => px(230.),
                Field::Position => px(360.),
            };
            let expected_position = match field {
                Field::Position => SidebarDockPosition::Right,
                Field::DefaultWidth => SidebarDockPosition::Left,
            };
            for rewritten in [reset_text, reset_after_set_text] {
                SettingsStore::update_global(cx, |store, cx| {
                    let result = store.set_user_settings(&rewritten, cx);
                    assert!(result.parse_error().is_none(), "settings should parse");
                });
                let settings = AgentSettings::get_global(cx);
                assert_eq!(settings.threads_sidebar.position, expected_position);
                assert_eq!(settings.threads_sidebar.default_width, expected_width);
            }
        }
    }

    #[gpui::test]
    fn test_max_idle_retained_threads_defaults_to_five_and_follows_user_settings(
        cx: &mut gpui::App,
    ) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        assert_eq!(
            AgentSettings::get_global(cx).max_idle_retained_threads,
            5,
            "default.json supplies the retained thread limit"
        );

        for (content, expected) in [
            (r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, 0),
            (r#"{ "agent": { "max_idle_retained_threads": 12 } }"#, 12),
            (r#"{ "agent": { "max_idle_retained_threads": null } }"#, 5),
            (r#"{ "agent": {} }"#, 5),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).max_idle_retained_threads,
                expected,
                "{content}"
            );
        }
    }

    #[test]
    fn test_tool_permissions_parsing() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" }
                    ],
                    "always_allow": [
                        { "pattern": "^git\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal_rules = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal_rules.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal_rules.always_deny.len(), 1);
        assert_eq!(terminal_rules.always_allow.len(), 1);
        assert!(terminal_rules.always_deny[0].is_match("rm -rf /"));
        assert!(terminal_rules.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_tool_rules_default() {
        let json = json!({
            "tools": {
                "edit_file": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let rules = permissions.tools.get("edit_file").unwrap();
        assert_eq!(rules.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_empty() {
        let permissions = compile_tool_permissions(None);
        assert!(permissions.tools.is_empty());
        assert_eq!(permissions.default, ToolPermissionMode::Allow);
    }

    #[test]
    fn test_tool_rules_default_returns_confirm() {
        let default_rules = ToolRules::default();
        assert_eq!(default_rules.default, None);
        assert!(default_rules.always_allow.is_empty());
        assert!(default_rules.always_deny.is_empty());
        assert!(default_rules.always_confirm.is_empty());
    }

    #[test]
    fn test_tool_permissions_with_multiple_tools() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "rm\\s+-rf" }]
                },
                "edit_file": {
                    "default": "confirm",
                    "always_deny": [{ "pattern": "\\.env$" }]
                },
                "delete_path": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.tools.len(), 3);

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal.always_deny.len(), 1);

        let edit_file = permissions.tools.get("edit_file").unwrap();
        assert_eq!(edit_file.default, Some(ToolPermissionMode::Confirm));
        assert!(edit_file.always_deny[0].is_match("secrets.env"));

        let delete_path = permissions.tools.get("delete_path").unwrap();
        assert_eq!(delete_path.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_with_all_rule_types() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [{ "pattern": "rm\\s+-rf" }],
                    "always_confirm": [{ "pattern": "sudo\\s" }],
                    "always_allow": [{ "pattern": "^git\\s+status" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert_eq!(terminal.always_allow.len(), 1);

        assert!(terminal.always_deny[0].is_match("rm -rf /"));
        assert!(terminal.always_confirm[0].is_match("sudo apt install"));
        assert!(terminal.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_invalid_regex_is_tracked_and_valid_ones_still_compile() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ],
                    "always_allow": [
                        { "pattern": "[another_bad" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Valid patterns should still be compiled
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));

        // Invalid patterns should be tracked (order depends on processing order)
        assert_eq!(terminal.invalid_patterns.len(), 2);

        let deny_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_deny")
            .expect("应包含来自 always_deny 的无效模式");
        assert_eq!(deny_invalid.pattern, "[invalid(regex");
        assert!(!deny_invalid.error.is_empty());

        let allow_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_allow")
            .expect("应包含来自 always_allow 的无效模式");
        assert_eq!(allow_invalid.pattern, "[another_bad");

        // ToolPermissions helper methods should work
        assert!(permissions.has_invalid_patterns());
        assert_eq!(permissions.invalid_patterns().len(), 2);
    }

    #[test]
    fn test_deny_takes_precedence_over_allow_and_confirm() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "dangerous" }],
                    "always_confirm": [{ "pattern": "dangerous" }],
                    "always_allow": [{ "pattern": "dangerous" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("运行危险命令"),
            "拒绝规则应匹配"
        );
        assert!(
            terminal.always_allow[0].is_match("运行危险命令"),
            "允许规则也应匹配(但在评估时拒绝规则优先)"
        );
        assert!(
            terminal.always_confirm[0].is_match("运行危险命令"),
            "确认规则也应匹配(但在评估时拒绝规则优先)"
        );
    }

    #[test]
    fn test_confirm_takes_precedence_over_allow() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_confirm": [{ "pattern": "risky" }],
                    "always_allow": [{ "pattern": "risky" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_confirm[0].is_match("做有风险的事"),
            "确认规则应匹配"
        );
        assert!(
            terminal.always_allow[0].is_match("做有风险的事"),
            "允许规则也应匹配(但在评估时确认规则优先)"
        );
    }

    #[test]
    fn test_regex_matches_anywhere_in_string_not_just_anchored() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" },
                        { "pattern": "/etc/passwd" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("echo hello && rm -rf /"),
            "应匹配命令链中间的 rm -rf"
        );
        assert!(
            terminal.always_deny[0].is_match("cd /tmp; rm -rf *"),
            "应匹配分号后的 rm -rf"
        );
        assert!(
            terminal.always_deny[1].is_match("cat /etc/passwd | grep root"),
            "应匹配管道中的 /etc/passwd"
        );
        assert!(
            terminal.always_deny[1].is_match("vim /etc/passwd"),
            "应匹配作为参数的 /etc/passwd"
        );
    }

    #[test]
    fn test_fork_bomb_pattern_matches() {
        let fork_bomb_regex = CompiledRegex::new(r":\(\)\{\s*:\|:&\s*\};:", false).unwrap();
        assert!(
            fork_bomb_regex.is_match(":(){ :|:& };:"),
            "应匹配经典的 fork 炸弹"
        );
        assert!(
            fork_bomb_regex.is_match(":(){ :|:&};:"),
            "应匹配不带空格的 fork 炸弹"
        );
    }

    #[test]
    fn test_compiled_regex_stores_case_sensitivity() {
        let case_sensitive = CompiledRegex::new("test", true).unwrap();
        let case_insensitive = CompiledRegex::new("test", false).unwrap();

        assert!(case_sensitive.case_sensitive);
        assert!(!case_insensitive.case_sensitive);
    }

    #[test]
    fn test_invalid_regex_is_skipped_not_fail() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));
    }

    #[test]
    fn test_unconfigured_tool_not_in_permissions() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert!(permissions.tools.contains_key("terminal"));
        assert!(!permissions.tools.contains_key("edit_file"));
        assert!(!permissions.tools.contains_key("fetch"));
    }

    #[test]
    fn test_always_allow_pattern_only_matches_specified_commands() {
        // Reproduces user-reported bug: when always_allow has pattern "^echo\s",
        // only "echo hello" should be allowed, not "git status".
        //
        // User config:
        //   always_allow_tool_actions: false
        //   tool_permissions.tools.terminal.always_allow: [{ pattern: "^echo\\s" }]
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "^echo\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Verify the pattern was compiled
        assert_eq!(terminal.always_allow.len(), 1, "应有一个 always_allow 模式");

        // Verify the pattern matches "echo hello"
        assert!(
            terminal.always_allow[0].is_match("echo hello"),
            "模式 ^echo\\s 应匹配 'echo hello'"
        );

        // Verify the pattern does NOT match "git status"
        assert!(
            !terminal.always_allow[0].is_match("git status"),
            "模式 ^echo\\s 不应匹配 'git status'"
        );

        // Verify the pattern does NOT match "echoHello" (no space)
        assert!(
            !terminal.always_allow[0].is_match("echoHello"),
            "模式 ^echo\\s 不应匹配 'echoHello'(需要空白字符)"
        );

        assert_eq!(terminal.default, None, "未指定时默认值应为 None");
    }

    #[test]
    fn test_empty_regex_pattern_is_invalid() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "" }
                    ],
                    "always_deny": [
                        { "case_sensitive": true }
                    ],
                    "always_confirm": [
                        { "pattern": "" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        assert_eq!(terminal.always_allow.len(), 0);
        assert_eq!(terminal.always_deny.len(), 0);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert!(terminal.always_confirm[0].is_match("valid_pattern"));

        assert_eq!(terminal.invalid_patterns.len(), 3);
        for invalid in &terminal.invalid_patterns {
            assert_eq!(invalid.pattern, "");
            assert!(invalid.error.contains("empty"));
        }
    }

    #[test]
    fn test_default_json_tool_permissions_parse() {
        let default_json = include_str!("../../../assets/settings/default.json");
        let value: serde_json_lenient::Value = serde_json_lenient::from_str(default_json).unwrap();
        let agent = value.get("agent").expect("default.json 应包含 'agent' 键");
        let tool_permissions_value = agent
            .get("tool_permissions")
            .expect("agent 应包含 'tool_permissions' 键");

        let content: ToolPermissionsContent =
            serde_json_lenient::from_value(tool_permissions_value.clone()).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.default, ToolPermissionMode::Allow);

        let tools = ["read_file", "edit_file", "write_file", "delete_path", "terminal", "fetch"];
        assert_eq!(permissions.tools.len(), tools.len());
        for tool_name in tools {
            assert_eq!(
                permissions.tools.get(tool_name).unwrap().default,
                Some(ToolPermissionMode::Allow),
                "default.json 应默认放行 {tool_name}"
            );
        }
    }

    #[test]
    fn test_tool_permissions_explicit_global_default() {
        let json_allow = json!({
            "default": "allow"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_allow).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Allow);

        let json_deny = json!({
            "default": "deny"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_deny).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Deny);
    }

    #[gpui::test]
    fn test_get_layout(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // Should be Editor with an empty user layout (user hasn't customized).
        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Editor(Some(user_layout)) = layout else {
            panic!("预期 Editor(Some),实际为 {:?}", layout);
        };
        assert_eq!(user_layout, PanelLayout::default());

        // User explicitly sets agent dock to right (matching the default).
        // The merged result is still editor, but the user layout captures
        // only what the user wrote.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "dock": "right" } }"#, cx)
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Editor(Some(user_layout)) = layout else {
            panic!("预期 Editor(Some),实际为 {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(AgentDockPosition::Right));
        assert_eq!(user_layout.project_panel_dock, None);
        assert_eq!(user_layout.git_panel_dock, None);

        // User sets a combination that doesn't match either preset:
        // agent on the left but project panel also on the left.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "left" },
                        "project_panel": { "dock": "left" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(user_layout) = layout else {
            panic!("预期 Custom,实际为 {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(AgentDockPosition::Left));
        assert_eq!(user_layout.project_panel_dock, Some(DockSide::Left));
    }

    #[gpui::test]
    fn test_set_layout_round_trip(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // User has a custom layout: agent on the right with project panel
        // also on the right. This doesn't match either preset.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "right" },
                        "project_panel": { "dock": "right" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let original = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(ref original_user_layout) = original else {
            panic!("预期 Custom,实际为 {:?}", original);
        };
        assert_eq!(original_user_layout.agent_dock, Some(AgentDockPosition::Right));
        assert_eq!(
            original_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );

        // Switch to the agent layout. This overwrites the user settings.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                PanelLayout::AGENT.write_to(settings);
            });
        });

        let layout = AgentSettings::get_layout(cx);
        assert!(matches!(layout, WindowLayout::Agent(_)));

        // Restore the original custom layout.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                original_user_layout.write_to(settings);
            });
        });

        // Should be back to the same custom layout.
        let restored = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(restored_user_layout) = restored else {
            panic!("预期 Custom,实际为 {:?}", restored);
        };
        assert_eq!(restored_user_layout.agent_dock, Some(AgentDockPosition::Right));
        assert_eq!(
            restored_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
    }

    #[gpui::test]
    async fn test_set_layout_minimal_diff(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "agent": { "dock": "left" },
                "project_panel": { "dock": "left" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // User has agent=left (matches preset) and project_panel=left (does not)
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{
                            "agent": { "dock": "left" },
                            "project_panel": { "dock": "left" }
                        }"#,
                        cx,
                    )
                    .unwrap();
            });

            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Custom(_)));

            AgentSettings::set_layout(WindowLayout::agent(), fs.clone(), cx)
        })
        .await
        .ok();

        cx.run_until_parked();

        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user settings should still have agent=left (preserved)
            // and now project_panel=right (changed to match preset).
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(AgentDockPosition::Left));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            // Other fields weren't in user settings and didn't need changing.

            // And the merged result should now match agent.
            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Agent(_)));
        });
    }

    #[gpui::test]
    async fn test_backfill_editor_layout(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        // User has only customized project_panel to "right".
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "project_panel": { "dock": "right" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // Simulate pre-migration state: editor defaults (the old world).
            SettingsStore::update_global(cx, |store, cx| {
                store.update_default_settings(cx, |defaults| {
                    PanelLayout::EDITOR.write_to(defaults);
                });
            });

            // User has only customized project_panel to "right".
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "project_panel": { "dock": "right" } }"#, cx)
                    .unwrap();
            });

            // Run the one-time backfill while still on old defaults.
            AgentSettings::backfill_editor_layout(fs.clone(), cx);
        });

        cx.run_until_parked();

        // Read back the file and apply it.
        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user's project_panel=right should be preserved (they set it).
            // All other fields should now have the editor preset values
            // written into user settings.
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(AgentDockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            assert_eq!(user_layout.git_panel_dock, Some(DockPosition::Left));

            // Even though defaults are now agent, the backfilled user settings
            // keep everything in the editor layout. The user's experience
            // hasn't changed.
            let layout = AgentSettings::get_layout(cx);
            let WindowLayout::Custom(user_layout) = layout else {
                panic!("预期 Custom(编辑器值覆盖代理默认值),实际为 {:?}", layout);
            };
            assert_eq!(user_layout.agent_dock, Some(AgentDockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
        });
    }
}
