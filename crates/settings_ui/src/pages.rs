mod edit_prediction_provider_setup;
mod external_agents_page;
mod global_rules_page;
mod llm_providers_page;
mod mcp_servers_page;
mod skill_creator;
mod skills_setup;
mod subagents_page;

pub(crate) use edit_prediction_provider_setup::render_edit_prediction_setup_page;
pub(crate) use external_agents_page::{
    CustomAgentForm, render_add_agent_popover, render_external_agents_page,
};
pub(crate) use global_rules_page::{
    GlobalRuleForm, render_add_global_rule_button, render_global_rules_page,
};
pub(crate) use llm_providers_page::{
    LlmProviderForm, ModelSpeedTest, render_add_llm_provider_popover, render_llm_providers_page,
};
pub(crate) use mcp_servers_page::{
    McpServerForm, render_add_server_popover, render_mcp_servers_page,
};
pub use skill_creator::SkillCreatorOpenMode;
pub(crate) use skill_creator::{
    SkillCreatorEvent, SkillCreatorPage, render_skill_creator_page, skill_url_from_clipboard,
};
#[cfg(test)]
pub(crate) use skills_setup::displayed_skills;
pub(crate) use skills_setup::{DeletedSkill, render_skills_setup_page};
pub(crate) use subagents_page::{
    SubagentForm, render_add_subagent_button, render_search_model_picker, render_subagents_page,
};
#[cfg(test)]
pub(crate) use skills_setup::{copy_skill_share_link, trash_skill};
