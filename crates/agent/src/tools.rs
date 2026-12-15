mod ask_user_tool;
mod codemode_sandbox;
mod codemode_tool;
mod context_server_registry;
mod create_plan_tool;
mod delete_path_tool;
mod diagnostics_tool;
mod edit_file_tool;
mod edit_session;
mod embedding_model;
#[cfg(all(test, feature = "unit-eval"))]
mod evals;
mod low_cost_code_search_tool;
mod fetch_tool;
mod find_path_tool;
mod find_references_tool;
mod go_to_definition_tool;
mod grep_tool;

mod list_directory_tool;
mod read_file_tool;
mod rename_tool;
mod skill_tool;
mod spawn_agent_tool;
mod symbol_locator;
mod terminal_tool;
mod tgrep_index_store;
mod tool_permissions;
mod update_todos_tool;
mod web_search_tool;
mod write_file_tool;

use crate::AgentTool;
use language_model::LanguageModelRequestTool;
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, Error as _},
};

/// Deserialize a value that may have been provided as a JSON-encoded string
/// instead of the structured value. Some models occasionally stringify nested
/// arguments, so we accept either form.
pub(crate) fn deserialize_maybe_stringified<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    fn to_custom_error<E>(e: serde_json::Error) -> E
    where
        E: serde::de::Error,
    {
        E::custom(format!("{e}"))
    }

    let raw_value = serde_json::Value::deserialize(deserializer)
        .map_err(|error| D::Error::custom(format!("无效的 JSON: {error}")))?;

    match T::deserialize(&raw_value) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            let Some(string) = raw_value.as_str() else {
                return Err(to_custom_error(original_error));
            };

            serde_json::from_str(string).map_err(to_custom_error)
        }
    }
}

pub use ask_user_tool::*;
pub use codemode_tool::{CodeModeTool, StoreChanges};
pub use context_server_registry::*;
pub use create_plan_tool::*;
pub use delete_path_tool::*;
pub use diagnostics_tool::*;
pub use edit_file_tool::*;
pub use embedding_model::init_embedding_model;
pub use low_cost_code_search_tool::*;
pub use fetch_tool::*;
pub use find_path_tool::*;
pub use find_references_tool::*;
pub use go_to_definition_tool::*;
pub use grep_tool::*;
pub use list_directory_tool::*;
pub use read_file_tool::*;
pub use rename_tool::*;
pub use skill_tool::*;
pub use spawn_agent_tool::*;
pub use symbol_locator::*;

pub use terminal_tool::*;
pub use tgrep_index_store::*;
pub use tool_permissions::*;
pub use update_todos_tool::*;
pub use web_search_tool::*;
pub use write_file_tool::*;

macro_rules! tools {
    ($($tool:ty),* $(,)?) => {
        /// Every built-in tool name, determined at compile time.
        pub const ALL_TOOL_NAMES: &[&str] = &[
            $(<$tool>::NAME,)*
        ];

        const _: () = {
            const fn str_eq(a: &str, b: &str) -> bool {
                let a = a.as_bytes();
                let b = b.as_bytes();
                if a.len() != b.len() {
                    return false;
                }
                let mut i = 0;
                while i < a.len() {
                    if a[i] != b[i] {
                        return false;
                    }
                    i += 1;
                }
                true
            }

            const NAMES: &[&str] = ALL_TOOL_NAMES;
            let mut i = 0;
            while i < NAMES.len() {
                let mut j = i + 1;
                while j < NAMES.len() {
                    if str_eq(NAMES[i], NAMES[j]) {
                        panic!("tools! 宏中存在重复的工具名称");
                    }
                    j += 1;
                }
                i += 1;
            }
        };

        /// Returns whether the tool with the given name supports the given provider.
        pub fn tool_supports_provider(name: &str, provider: &language_model::LanguageModelProviderId) -> bool {
            $(
                if name == <$tool>::NAME {
                    return <$tool>::supports_provider(provider);
                }
            )*
            false
        }

        /// Returns whether the tool with the given name may be provided to an
        /// agent in a restricted workspace. Unknown tools (e.g. MCP tools) are
        /// considered allowed.
        pub fn tool_allowed_in_restricted_mode(name: &str) -> bool {
            $(
                if name == <$tool>::NAME {
                    return <$tool>::allow_in_restricted_mode();
                }
            )*
            true
        }

        /// A list of all built-in tools
        pub fn built_in_tools() -> impl Iterator<Item = LanguageModelRequestTool> {
            fn language_model_tool<T: AgentTool>() -> LanguageModelRequestTool {
                let mut input_schema = T::input_schema().to_value();
                language_model::tool_schema::normalize_tool_schema(&mut input_schema);
                LanguageModelRequestTool::function(
                    T::NAME.to_string(),
                    T::description().to_string(),
                    input_schema,
                    T::supports_input_streaming(),
                )
            }
            [
                $(
                    language_model_tool::<$tool>(),
                )*
            ]
            .into_iter()
        }
    };
}

// `Thread::enabled_tools` only exposes tools enabled by the active profile.
// Update the `write` and `ask` profile allowlists in `assets/settings/default.json`
// as appropriate. LSP tools also require a running language server.
tools! {
    AskUserTool,
    CodeModeTool,
    CreatePlanTool,
    DeletePathTool,
    DiagnosticsTool,
    EditFileTool,
    LowCostCodeSearchTool,
    FetchTool,
    FindPathTool,
    FindReferencesTool,
    GoToDefinitionTool,
    GrepTool,
    ListDirectoryTool,
    ReadFileTool,
    RenameTool,
    SkillTool,
    SpawnAgentTool,
    TerminalTool,
    UpdateTodosTool,
    WebSearchTool,
    WriteFileTool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_tool_schemas_are_normalized() {
        let tools = built_in_tools().collect::<Vec<_>>();

        assert_eq!(tools.len(), ALL_TOOL_NAMES.len());
        for tool in tools {
            let language_model::LanguageModelRequestToolInput::Function { input_schema, .. } =
                tool.input
            else {
                panic!("内置工具 `{}` 应使用 JSON Schema", tool.name);
            };
            assert_eq!(input_schema.get("$schema"), None, "工具 `{}`", tool.name);
            assert_eq!(input_schema.get("title"), None, "工具 `{}`", tool.name);
            assert_eq!(
                input_schema.get("description"),
                None,
                "工具 `{}`",
                tool.name
            );
            assert!(
                input_schema["properties"].is_object(),
                "工具 `{}` 应具有对象属性",
                tool.name
            );
        }
    }

    #[test]
    fn subagent_tool_names_cover_every_built_in_tool() {
        let mut expected = ALL_TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| !matches!(*name, SpawnAgentTool::NAME | CreatePlanTool::NAME | CodeModeTool::NAME | LowCostCodeSearchTool::NAME))
            .collect::<Vec<_>>();
        let mut actual = agent_settings::SUBAGENT_TOOL_NAMES.to_vec();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        for name in agent_settings::DEFAULT_SEARCH_SUBAGENT_TOOLS {
            assert!(agent_settings::SUBAGENT_TOOL_NAMES.contains(name), "{name}");
        }
    }

    #[test]
    fn fetch_and_terminal_are_forbidden_in_restricted_mode() {
        assert!(!tool_allowed_in_restricted_mode(FetchTool::NAME));
        assert!(!tool_allowed_in_restricted_mode(TerminalTool::NAME));

        // Every other built-in tool, and unknown (e.g. MCP) tools, are allowed.
        for name in ALL_TOOL_NAMES {
            let expected = *name != FetchTool::NAME && *name != TerminalTool::NAME;
            assert_eq!(
                tool_allowed_in_restricted_mode(name),
                expected,
                "工具 `{name}` 的受限模式策略不符合预期"
            );
        }
        assert!(tool_allowed_in_restricted_mode("some_mcp_tool"));
    }
}
