//! `.plan.md` files written by plan mode: YAML frontmatter (Cursor-compatible
//! `name`/`overview`/`todos`, plus the originating `session_id`) followed by
//! the markdown plan body.

use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result};
pub use paths::plans_dir;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const PLAN_FILE_EXTENSION: &str = ".plan.md";

pub(crate) fn relocated_path(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;
    let plans = plans_dir();
    if !name.ends_with(PLAN_FILE_EXTENSION) || parent == plans {
        return None;
    }
    let target = plans.join(name);
    if parent == paths::config_dir().join("plans") {
        return Some(target);
    }
    // A root migration may have run on the same launch as the layout upgrade.
    ((parent.ends_with("config/plans") || parent.ends_with("ai/plans"))
        && target.is_file()
        && !path.exists())
    .then_some(target)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanTodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTodo {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub status: PlanTodoStatus,
}

impl PlanTodo {
    pub(crate) fn is_unfinished(&self) -> bool {
        matches!(
            self.status,
            PlanTodoStatus::Pending | PlanTodoStatus::InProgress
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanFrontmatter {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub todos: Vec<PlanTodo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanDocument {
    pub frontmatter: PlanFrontmatter,
    pub body: String,
}

impl PlanDocument {
    pub fn todos_finished(&self) -> bool {
        !self.frontmatter.todos.is_empty()
            && !self.frontmatter.todos.iter().any(PlanTodo::is_unfinished)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let Some(rest) = text
            .strip_prefix("---\n")
            .or_else(|| text.strip_prefix("---\r\n"))
        else {
            return Ok(Self {
                frontmatter: PlanFrontmatter::default(),
                body: text.to_string(),
            });
        };
        let (yaml, body) = match rest.find("\n---") {
            Some(end) => {
                let after = &rest[end + "\n---".len()..];
                let body = after
                    .strip_prefix("\r\n")
                    .or_else(|| after.strip_prefix('\n'))
                    .unwrap_or(after);
                (&rest[..end], body)
            }
            None => anyhow::bail!("计划文件的 frontmatter 缺少结束标记 `---`"),
        };
        let frontmatter =
            serde_yaml_ng::from_str(yaml).context("无法解析计划文件的 frontmatter")?;
        Ok(Self {
            frontmatter,
            body: body.trim_start_matches(['\r', '\n']).to_string(),
        })
    }

    pub fn to_markdown(&self) -> Result<String> {
        let yaml = serde_yaml_ng::to_string(&self.frontmatter)?;
        Ok(format!("---\n{}---\n\n{}", yaml, self.body.trim_start()))
    }

    /// First markdown heading of the body, falling back to the frontmatter name.
    pub fn title(&self) -> &str {
        self.body
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("# "))
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.frontmatter.name)
    }
}

/// Id of the thread plan (the to-do list) that `update_todos` maintains.
pub const TODOS_PLAN_ID: &str = "todos";

/// The to-do list as the thread's plan, shown in the plan bar and Build card.
pub fn plan_items(todos: &[PlanTodo]) -> acp_v2::PlanItems {
    let entries = todos
        .iter()
        .map(|todo| {
            let status = match todo.status {
                PlanTodoStatus::Pending => acp_v2::PlanEntryStatus::Pending,
                PlanTodoStatus::InProgress => acp_v2::PlanEntryStatus::InProgress,
                PlanTodoStatus::Completed => acp_v2::PlanEntryStatus::Completed,
                PlanTodoStatus::Cancelled => acp_v2::PlanEntryStatus::Cancelled,
            };
            acp_v2::PlanEntry::new(
                todo.content.clone(),
                acp_v2::PlanEntryPriority::Medium,
                status,
            )
        })
        .collect();
    acp_v2::PlanItems::new(TODOS_PLAN_ID, entries)
}

/// File name for a new plan: the plan name made filesystem-safe, plus a random suffix.
pub fn new_plan_file_name(name: &str) -> String {
    let mut stem: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_whitespace() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .take(60)
        .collect();
    if stem.is_empty() {
        stem.push_str("plan");
    }
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("{stem}_{}{PLAN_FILE_EXTENSION}", &suffix[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_frontmatter_and_body() {
        let document = PlanDocument {
            frontmatter: PlanFrontmatter {
                name: "添加计划模式".into(),
                overview: "概述".into(),
                todos: vec![PlanTodo {
                    id: "profile".into(),
                    content: "新增 plan 配置".into(),
                    status: PlanTodoStatus::InProgress,
                }],
                session_id: Some("session-1".into()),
            },
            body: "# 标题\n\n正文\n".into(),
        };
        let text = document.to_markdown().unwrap();
        let parsed = PlanDocument::parse(&text).unwrap();
        assert_eq!(parsed, document);
        assert_eq!(parsed.title(), "标题");
    }

    #[test]
    fn parses_cursor_plan_without_session() {
        let text = "---\nname: Demo\noverview: x\ntodos:\n  - id: a\n    content: do a\n    status: completed\nisProject: false\n---\n\n# Demo plan\n";
        let parsed = PlanDocument::parse(text).unwrap();
        assert_eq!(parsed.frontmatter.todos[0].status, PlanTodoStatus::Completed);
        assert_eq!(parsed.frontmatter.session_id, None);
        assert_eq!(parsed.body, "# Demo plan\n");
    }

    #[test]
    fn plan_file_name_is_filesystem_safe() {
        let name = new_plan_file_name("a/b: c");
        assert!(name.starts_with("a_b__c_"));
        assert!(name.ends_with(PLAN_FILE_EXTENSION));
    }
}
