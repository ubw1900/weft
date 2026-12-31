use super::tool_permissions::resolve_external_path;
use crate::{GlobalSkillFiles, Thread, ToolCallEventStream};
use acp_thread::{
    DEFAULT_SNIPPET_CONTEXT_LINES, Diff, DiffSnippet, compute_snippet_bundle,
    should_use_snippet_mode,
};
use action_log::{ActionLog, ExistingFileSnapshot, MAX_SNAPSHOT_FILE_BYTES};
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use gpui::{App, AppContext, AsyncApp, Entity, Task, WeakEntity};
use language::LanguageRegistry;
use language_model::LanguageModelToolResultContent;
use project::{Project, ProjectPath};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ui::SharedString;
use util::rel_path::RelPath;

const MAX_EDIT_FILE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditSessionMode {
    Write,
    Edit,
}

/// A single edit operation that replaces old text with new text
/// Properly escape all text fields as valid JSON strings.
/// Remember to escape special characters like newlines (`\n`) and quotes (`"`) in JSON strings.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Edit {
    /// The exact text to find in the file. This will be matched using fuzzy matching
    /// to handle minor differences in whitespace or formatting.
    ///
    /// Be minimal with replacements:
    /// - For unique lines, include only those lines
    /// - For non-unique lines, include enough context to identify them
    pub old_text: String,
    /// The text to replace it with
    pub new_text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EditSessionOutput {
    SuccessCompact {
        #[serde(alias = "original_path")]
        input_path: PathBuf,
        base_text_exists: bool,
        snippets: Vec<DiffSnippet>,
        lines_added: u32,
        lines_removed: u32,
        has_changes: bool,
    },
    Success {
        #[serde(alias = "original_path")]
        input_path: PathBuf,
        new_text: String,
        old_text: Arc<String>,
        #[serde(default)]
        diff: String,
    },
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        diff: String,
    },
}

impl EditSessionOutput {
    pub fn error(error: impl Into<String>) -> Self {
        Self::Error {
            error: error.into(),
            input_path: None,
            diff: String::new(),
        }
    }

    /// Serializes a compact representation for thread persistence so large files only store
    /// changed hunk snippets and diff stats rather than full-file `old_text` / `new_text`.
    pub fn to_persisted_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        match self {
            Self::Success {
                input_path,
                old_text,
                new_text,
                diff,
            } => {
                let base_text_exists = !(old_text.is_empty() && !diff.is_empty() && !new_text.is_empty() && diff.lines().all(|line| !line.starts_with('-') || line.starts_with("---")));
                let (snippets, (lines_added, lines_removed), has_changes) = compute_snippet_bundle(
                    old_text.as_str(),
                    base_text_exists,
                    new_text.as_str(),
                    DEFAULT_SNIPPET_CONTEXT_LINES,
                );
                let compact = Self::SuccessCompact {
                    input_path: input_path.clone(),
                    base_text_exists,
                    snippets,
                    lines_added,
                    lines_removed,
                    has_changes,
                };
                serde_json::to_value(&compact)
            }
            Self::SuccessCompact { .. } | Self::Error { .. } => serde_json::to_value(self),
        }
    }
}

impl std::fmt::Display for EditSessionOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditSessionOutput::SuccessCompact {
                has_changes,
                input_path,
                ..
            } => {
                if !has_changes {
                    write!(f, "未进行任何编辑。")
                } else {
                    write!(f, "已成功编辑 {}", input_path.display())
                }
            }
            EditSessionOutput::Success {
                diff, input_path, ..
            } => {
                if diff.is_empty() {
                    write!(f, "未进行任何编辑。")
                } else {
                    write!(f, "已成功编辑 {}", input_path.display())
                }
            }
            EditSessionOutput::Error {
                error,
                diff,
                input_path,
            } => {
                write!(f, "{error}\n")?;
                if let Some(input_path) = input_path
                    && !diff.is_empty()
                {
                    write!(
                        f,
                        "已编辑 {}:\n\n```差异\n{diff}\n```",
                        input_path.display()
                    )
                } else {
                    write!(f, "未进行任何编辑。")
                }
            }
        }
    }
}

impl From<EditSessionOutput> for LanguageModelToolResultContent {
    fn from(output: EditSessionOutput) -> Self {
        output.to_string().into()
    }
}

pub(crate) struct EditSessionContext {
    project: Entity<Project>,
    thread: WeakEntity<Thread>,
    action_log: Entity<ActionLog>,
    language_registry: Arc<LanguageRegistry>,
}

impl EditSessionContext {
    pub(crate) fn new(
        project: Entity<Project>,
        thread: WeakEntity<Thread>,
        action_log: Entity<ActionLog>,
        language_registry: Arc<LanguageRegistry>,
    ) -> Self {
        Self {
            project,
            thread,
            action_log,
            language_registry,
        }
    }

    pub(crate) fn language_registry(&self) -> &Arc<LanguageRegistry> {
        &self.language_registry
    }

    pub(crate) fn authorize(
        &self,
        tool_name: &str,
        path: &PathBuf,
        event_stream: &ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<()>> {
        super::tool_permissions::authorize_file_edit(
            tool_name,
            path,
            &self.thread,
            event_stream,
            cx,
        )
    }

    pub(crate) fn initial_title_from_input(
        &self,
        input: Result<&Path, &serde_json::Value>,
        default: &str,
        cx: &App,
    ) -> SharedString {
        match input {
            Ok(path) => self.initial_title_from_path(path, default, cx),
            Err(raw) => raw
                .get("path")
                .and_then(|value| value.as_str())
                .map(Path::new)
                .map(|path| self.initial_title_from_path(path, default, cx))
                .unwrap_or_else(|| default.into()),
        }
    }

    pub(crate) fn initial_title_from_path(
        &self,
        path: &Path,
        default: &str,
        cx: &App,
    ) -> SharedString {
        let display = path.to_string_lossy();
        if display.is_empty() {
            return default.into();
        }

        let project = self.project.read(cx);
        if let Some(project_path) = project.find_project_path(path, cx)
            && let Some(short) = project.short_full_path_for_project_path(&project_path, cx)
            && !short.is_empty()
        {
            return short.into();
        }

        display.into_owned().into()
    }

    pub(crate) fn replay_output(
        &self,
        output: EditSessionOutput,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()> {
        match output {
            EditSessionOutput::SuccessCompact {
                input_path,
                base_text_exists,
                snippets,
                lines_added,
                lines_removed,
                has_changes,
            } => {
                let project = self.project.read(cx);
                let abs_path = project
                    .find_project_path(&input_path, cx)
                    .and_then(|project_path| project.absolute_path(&project_path, cx))
                    .unwrap_or_else(|| input_path.clone());
                event_stream.update_fields(|update| {
                    update.locations(vec![acp::ToolCallLocation::new(abs_path)])
                });
                event_stream.update_diff(cx.new(|_| {
                    Diff::finalized_snippets(
                        input_path.to_string_lossy().into_owned(),
                        base_text_exists,
                        snippets,
                        (lines_added, lines_removed),
                        has_changes,
                        self.language_registry.clone(),
                    )
                }));
                Ok(())
            }
            EditSessionOutput::Success {
                input_path,
                old_text,
                new_text,
                ..
            } => {
                let project = self.project.read(cx);
                let abs_path = project
                    .find_project_path(&input_path, cx)
                    .and_then(|project_path| project.absolute_path(&project_path, cx))
                    .unwrap_or_else(|| input_path.clone());
                event_stream.update_fields(|update| {
                    update.locations(vec![acp::ToolCallLocation::new(abs_path)])
                });
                let diff = if should_use_snippet_mode(old_text.as_str(), new_text.as_str()) {
                    let (snippets, diff_stats, has_changes) = compute_snippet_bundle(
                        old_text.as_str(),
                        true,
                        new_text.as_str(),
                        DEFAULT_SNIPPET_CONTEXT_LINES,
                    );
                    cx.new(|_| {
                        Diff::finalized_snippets(
                            input_path.to_string_lossy().into_owned(),
                            true,
                            snippets,
                            diff_stats,
                            has_changes,
                            self.language_registry.clone(),
                        )
                    })
                } else {
                    let old_text: Arc<str> = match Arc::try_unwrap(old_text) {
                        Ok(owned) => Arc::from(owned),
                        Err(shared) => Arc::from(shared.as_str()),
                    };
                    cx.new(|_| {
                        Diff::finalized_shared(
                            input_path.to_string_lossy().into_owned(),
                            Some(old_text),
                            Arc::from(new_text),
                            self.language_registry.clone(),
                        )
                    })
                };
                event_stream.update_diff(diff);
                Ok(())
            }
            EditSessionOutput::Error { .. } => Ok(()),
        }
    }
}

pub(crate) struct ResolvedEditTarget {
    pub(crate) abs_path: PathBuf,
    pub(crate) project_path: Option<ProjectPath>,
    pub(crate) is_remote_global_skill: bool,
}

impl ResolvedEditTarget {
    async fn write_contents(&self, fs: &dyn fs::Fs, content: String, events: &ToolCallEventStream) -> Result<()> {
        if events.isolated_member().is_some() {
            fs.atomic_write_preserving_permissions(self.abs_path.clone(), content).await
        } else {
            fs.atomic_write(self.abs_path.clone(), content).await
        }
    }
}

pub(crate) async fn resolve_and_authorize_target(
    mode: EditSessionMode,
    input_path: &PathBuf,
    tool_name: &str,
    context: &EditSessionContext,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<ResolvedEditTarget, String> {
    if event_stream.project_only {
        let relative = context.project.read_with(cx, |project, cx| {
            super::low_cost_code_search_tool::check_project_path(project, &input_path.to_string_lossy(), cx)
        })?;
        crate::collaboration::validate_relative(relative.path.as_unix_str()).map_err(|error| error.to_string())?;
    }
    let target = if let Some((abs_path, is_remote_global_skill)) =
        resolve_global_skill_or_external_path(mode, input_path, context, cx).await?
    {
        ResolvedEditTarget {
            abs_path,
            project_path: None,
            is_remote_global_skill,
        }
    } else {
        if !context.project.read_with(cx, |project, _| project.is_local()) {
            return Err(format!(
                "The {tool_name} tool is only available for local projects."
            ));
        }

        let project_path = cx.update(|cx| resolve_path(mode, input_path, &context.project, cx))?;

        let Some(abs_path) =
            cx.update(|cx| context.project.read(cx).absolute_path(&project_path, cx))
        else {
            return Err(format!("工作树“{}”不存在", input_path.to_string_lossy()));
        };

        ResolvedEditTarget {
            abs_path,
            project_path: Some(project_path),
            is_remote_global_skill: false,
        }
    };

    if event_stream.project_only && target.project_path.is_none() {
        return Err("协作代理不能写入项目外路径".into());
    }
    event_stream.update_fields(|update| {
        update.locations(vec![acp::ToolCallLocation::new(target.abs_path.clone())])
    });

    cx.update(|cx| context.authorize(tool_name, input_path, event_stream, cx))
        .await
        .map_err(|e| e.to_string())?;

    if event_stream.project_only && let Some(path) = &target.project_path {
        let root = context.project.read_with(cx, |project, cx| {
            project.worktree_for_id(path.worktree_id, cx).map(|tree| tree.read(cx).abs_path().to_path_buf())
        }).ok_or_else(|| "工作树已关闭".to_owned())?;
        crate::collaboration::validate_write(event_stream, root, path, &target.abs_path, cx).await?;
    }
    Ok(target)
}

async fn resolve_global_skill_or_external_path(
    mode: EditSessionMode,
    path: &PathBuf,
    context: &EditSessionContext,
    cx: &mut AsyncApp,
) -> Result<Option<(PathBuf, bool)>, String> {
    let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&context.project, cx));
    let skill_path = global_skill_files.resolve_creatable(path, cx).await;
    let is_remote_global_skill = skill_path.is_some()
        && !context.project.read_with(cx, |project, _| project.is_local());
    let Some(abs_path) = skill_path.or_else(|| {
        context
            .project
            .read_with(cx, |project, cx| resolve_external_path(project, path, cx))
    }) else {
        return Ok(None);
    };

    match mode {
        EditSessionMode::Edit => {
            let is_dir = global_skill_files
                .is_dir(&abs_path, cx)
                .await
                .map_err(|e| format!("无法编辑文件:{e}"))?
                .ok_or_else(|| "无法编辑文件: 路径未找到".to_string())?;
            if is_dir {
                return Err("无法编辑文件: 路径是目录".to_string());
            }
        }
        EditSessionMode::Write => {
            if let Some(is_dir) = global_skill_files
                .is_dir(&abs_path, cx)
                .await
                .map_err(|e| format!("无法写入文件:{e}"))?
            {
                if is_dir {
                    return Err("无法写入文件: 路径是目录".to_string());
                }
            } else {
                let path_style = cx.update(|cx| global_skill_files.path_style(cx));
                let parent_path = path_style
                    .parent(&abs_path)
                    .ok_or_else(|| "无法创建文件: 路径不正确".to_string())?;
                let parent_is_dir = global_skill_files
                    .is_dir(parent_path, cx)
                    .await
                    .map_err(|e| format!("无法创建文件:{e}"))?
                    .ok_or_else(|| "无法创建文件: 父目录不存在".to_string())?;
                if !parent_is_dir {
                    return Err("无法创建文件: 父路径不是目录".to_string());
                }
            }
        }
    }

    Ok(Some((abs_path, is_remote_global_skill)))
}

fn resolve_path(
    mode: EditSessionMode,
    path: &PathBuf,
    project: &Entity<Project>,
    cx: &mut App,
) -> Result<ProjectPath, String> {
    let project = project.read(cx);

    match mode {
        EditSessionMode::Edit => {
            let path = project
                .find_project_path(path, cx)
                .ok_or_else(|| "无法编辑文件: 路径未找到".to_string())?;

            let entry = project
                .entry_for_path(&path, cx)
                .ok_or_else(|| "无法编辑文件: 路径未找到".to_string())?;

            if entry.is_file() {
                Ok(path)
            } else {
                Err("无法编辑文件: 路径是目录".to_string())
            }
        }
        EditSessionMode::Write => {
            if let Some(path) = project.find_project_path(path, cx)
                && let Some(entry) = project.entry_for_path(&path, cx)
            {
                if entry.is_file() {
                    return Ok(path);
                } else {
                    return Err("无法写入文件: 路径是目录".to_string());
                }
            }

            let parent_path = path
                .parent()
                .ok_or_else(|| "无法创建文件: 路径不正确".to_string())?;

            let parent_project_path = project.find_project_path(parent_path, cx);

            let parent_entry = parent_project_path
                .as_ref()
                .and_then(|path| project.entry_for_path(path, cx))
                .ok_or_else(|| "无法创建文件: 父目录不存在")?;

            if !parent_entry.is_dir() {
                return Err("无法创建文件: 父路径不是目录".to_string());
            }

            let file_name = path
                .file_name()
                .and_then(|file_name| file_name.to_str())
                .and_then(|file_name| RelPath::from_unix_str(file_name).ok())
                .ok_or_else(|| "无法创建文件: 文件名无效".to_string())?;

            let new_file_path = parent_project_path.map(|parent| ProjectPath {
                path: parent.path.join(file_name).into(),
                ..parent
            });

            new_file_path.ok_or_else(|| "无法创建文件".to_string())
        }
    }
}

pub(crate) struct DiskEditOutcome {
    pub(crate) original_disk_content: String,
    pub(crate) final_disk_content: String,
    pub(crate) before_lf: String,
    pub(crate) after_lf: String,
    pub(crate) first_changed_line: Option<u32>,
}

/// Applies all `edits` sequentially in memory on `raw_bytes` using pi_agent_rust's
/// unique exact-then-normalized matching, preserving BOM, line endings, and untouched bytes.
/// If any edit fails, returns `Err` so the caller never writes partial edits to disk.
pub(crate) fn apply_edits_to_bytes(
    raw_bytes: &[u8],
    edits: &[Edit],
    file_changed_since_last_read: bool,
) -> Result<DiskEditOutcome, String> {
    if raw_bytes.len() > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "File is too large to edit ({} bytes; maximum supported is {} bytes).",
            raw_bytes.len(),
            MAX_EDIT_FILE_BYTES
        ));
    }

    let raw_content = String::from_utf8(raw_bytes.to_vec()).map_err(|_| {
        "File contains invalid UTF-8 characters and cannot be safely edited as text.".to_string()
    })?;

    let (content_no_bom, had_bom) = strip_bom(&raw_content);
    let original_ending = detect_line_ending(content_no_bom);
    let before_lf = normalize_to_lf(content_no_bom).into_owned();
    let mut current = content_no_bom.to_string();
    let mut first_changed_line: Option<u32> = None;

    for (edit_index, edit) in edits.iter().enumerate() {
        let normalized_old_text = normalize_to_lf(&edit.old_text);
        if normalized_old_text.is_empty() {
            return Err(format!(
                "Edit {edit_index}: old_text cannot be empty."
            ));
        }

        let content_for_matching: Cow<'_, str> =
            if current.contains('\r') && !current.contains('\n') {
                Cow::Owned(current.replace('\r', "\n"))
            } else {
                Cow::Borrowed(current.as_str())
            };

        let normalized_current = normalize_to_lf(&current);
        let match_result = find_unique_match(
            &current,
            content_for_matching.as_ref(),
            normalized_current.as_ref(),
            normalized_old_text.as_ref(),
            edit_index,
            file_changed_since_last_read,
        )?;

        if first_changed_line.is_none() {
            let line = byte_offset_to_1based_line(&current, match_result.start);
            first_changed_line = Some(line);
        }

        let adapted_new_text =
            restore_line_endings(normalize_to_lf(&edit.new_text).as_ref(), original_ending);
        let mut updated =
            String::with_capacity(current.len() - match_result.len + adapted_new_text.len());
        updated.push_str(&current[..match_result.start]);
        updated.push_str(&adapted_new_text);
        updated.push_str(&current[match_result.start + match_result.len..]);
        current = updated;
    }

    let after_lf = normalize_to_lf(&current).into_owned();
    let final_disk_content = if had_bom {
        format!("\u{FEFF}{current}")
    } else {
        current
    };

    Ok(DiskEditOutcome {
        original_disk_content: raw_content,
        final_disk_content,
        before_lf,
        after_lf,
        first_changed_line,
    })
}

pub(crate) async fn execute_disk_edit(
    input_path: PathBuf,
    edits: Vec<Edit>,
    tool_name: &str,
    context: &EditSessionContext,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<EditSessionOutput, EditSessionOutput> {
    let target = match resolve_and_authorize_target(
        EditSessionMode::Edit,
        &input_path,
        tool_name,
        context,
        event_stream,
        cx,
    )
    .await
    {
        Ok(target) => target,
        Err(error) => {
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };

    if target.is_remote_global_skill {
        return execute_remote_global_skill_edit(
            input_path,
            target.abs_path,
            edits,
            context,
            event_stream,
            cx,
        )
        .await;
    }

    let fs = context.project.read_with(cx, |project, _| project.fs().clone());
    let last_read_mtime = context
        .action_log
        .read_with(cx, |log, _| log.file_read_time(&target.abs_path));

    let metadata_before = match fs.metadata(&target.abs_path).await {
        Ok(Some(metadata)) => metadata,
        Ok(None) => {
            let error = "无法编辑文件: 路径未找到".to_string();
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
        Err(error) => {
            let error = format!("无法编辑文件: {error}");
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };

    if metadata_before.len > MAX_EDIT_FILE_BYTES as u64 {
        let error = format!(
            "File is too large to edit ({} bytes; maximum supported is {} bytes).",
            metadata_before.len, MAX_EDIT_FILE_BYTES
        );
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::error(error));
    }

    let file_changed_since_last_read =
        last_read_mtime.is_some_and(|last_read| last_read != metadata_before.mtime);

    let raw_bytes = match fs.load_bytes(&target.abs_path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let error = format!("无法读取文件: {error}");
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };
    let original_sha256 = sha256_bytes(&raw_bytes);

    let outcome = match cx
        .background_spawn(async move {
            apply_edits_to_bytes(&raw_bytes, &edits, file_changed_since_last_read)
        })
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::Error {
                error,
                input_path: Some(input_path),
                diff: String::new(),
            });
        }
    };

    if let Some(line) = outcome.first_changed_line {
        event_stream.update_fields(|update| {
            update.locations(vec![
                acp::ToolCallLocation::new(target.abs_path.clone()).line(Some(line)),
            ])
        });
    }

    // Optimistic CAS check before writing so concurrent external edits or deletions aren't silently clobbered.
    let modified_concurrently = match fs.metadata(&target.abs_path).await {
        Ok(None) => {
            let error = "File was deleted on disk while applying edits.".to_string();
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::Error {
                error,
                input_path: Some(input_path),
                diff: String::new(),
            });
        }
        Ok(Some(latest_meta))
            if latest_meta.mtime == metadata_before.mtime
                && latest_meta.len == metadata_before.len =>
        {
            false
        }
        Ok(Some(_)) => match fs.load_bytes(&target.abs_path).await {
            Ok(latest_bytes) => sha256_bytes(&latest_bytes) != original_sha256,
            Err(_) => true,
        },
        Err(_) => true,
    };
    if modified_concurrently {
        let error =
            "File was modified on disk while applying edits. Please read the file again and retry."
                .to_string();
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::Error {
            error,
            input_path: Some(input_path),
            diff: String::new(),
        });
    }

    if let Err(error) = target
        .write_contents(fs.as_ref(), outcome.final_disk_content.clone(), event_stream)
        .await
    {
        let error = format!("写入文件失败: {error}");
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::Error {
            error,
            input_path: Some(input_path),
            diff: String::new(),
        });
    }

    let new_mtime = fs
        .metadata(&target.abs_path)
        .await
        .ok()
        .flatten()
        .map(|metadata| metadata.mtime);

    let before_lf = outcome.before_lf;
    let after_lf = outcome.after_lf;
    let unified_diff = cx
        .background_spawn({
            let before_lf = before_lf.clone();
            let after_lf = after_lf.clone();
            async move { language::unified_diff(&before_lf, &after_lf) }
        })
        .await;

    let language_registry = context.language_registry().clone();
    event_stream.update_diff(cx.new(|_| {
        Diff::finalized_shared(
            input_path.to_string_lossy().into_owned(),
            Some(Arc::from(before_lf.as_str())),
            Arc::from(after_lf.as_str()),
            language_registry,
        )
    }));

    context.action_log.update(cx, |log, cx| {
        log.record_file_edited(
            target.abs_path,
            target.project_path,
            Some(&outcome.original_disk_content),
            &outcome.final_disk_content,
            new_mtime,
            cx,
        );
    });

    Ok(EditSessionOutput::Success {
        input_path,
        old_text: Arc::new(before_lf),
        new_text: after_lf,
        diff: unified_diff,
    })
}

async fn execute_remote_global_skill_edit(
    input_path: PathBuf,
    abs_path: PathBuf,
    edits: Vec<Edit>,
    context: &EditSessionContext,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<EditSessionOutput, EditSessionOutput> {
    let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&context.project, cx));
    let raw_content = match global_skill_files.load(&abs_path, cx).await {
        Ok(content) => content,
        Err(error) => {
            let error = format!("无法读取文件: {error}");
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };

    let outcome = match cx
        .background_spawn(async move {
            apply_edits_to_bytes(raw_content.as_bytes(), &edits, false)
        })
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::Error {
                error,
                input_path: Some(input_path),
                diff: String::new(),
            });
        }
    };

    let buffer = match context
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(abs_path.clone(), cx)
        })
        .await
    {
        Ok(buffer) => buffer,
        Err(error) => {
            let error = format!("无法保存远程技能文件: {error}");
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };
    buffer.update(cx, |buffer, cx| {
        buffer.set_text(outcome.final_disk_content, cx);
    });
    if let Err(error) = context
        .project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
    {
        let error = format!("保存远程技能文件失败: {error}");
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::error(error));
    }

    let before_lf = outcome.before_lf;
    let after_lf = outcome.after_lf;
    let unified_diff = cx
        .background_spawn({
            let before_lf = before_lf.clone();
            let after_lf = after_lf.clone();
            async move { language::unified_diff(&before_lf, &after_lf) }
        })
        .await;

    let language_registry = context.language_registry().clone();
    event_stream.update_diff(cx.new(|_| {
        Diff::finalized_shared(
            input_path.to_string_lossy().into_owned(),
            Some(Arc::from(before_lf.as_str())),
            Arc::from(after_lf.as_str()),
            language_registry,
        )
    }));

    Ok(EditSessionOutput::Success {
        input_path,
        old_text: Arc::new(before_lf),
        new_text: after_lf,
        diff: unified_diff,
    })
}

pub(crate) async fn execute_disk_write(
    input_path: PathBuf,
    content: String,
    tool_name: &str,
    context: &EditSessionContext,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<EditSessionOutput, EditSessionOutput> {
    let target = match resolve_and_authorize_target(
        EditSessionMode::Write,
        &input_path,
        tool_name,
        context,
        event_stream,
        cx,
    )
    .await
    {
        Ok(target) => target,
        Err(error) => {
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };

    if target.is_remote_global_skill {
        return execute_remote_global_skill_write(
            input_path,
            target.abs_path,
            content,
            context,
            event_stream,
            cx,
        )
        .await;
    }

    let fs = context.project.read_with(cx, |project, _| project.fs().clone());
    enum PreWriteState {
        NotExisted,
        Recorded { raw_disk: String, lf_for_diff: String },
        Unrecorded,
    }
    let pre_write_state = match fs.metadata(&target.abs_path).await {
        Ok(None) => PreWriteState::NotExisted,
        Ok(Some(meta)) if !meta.is_dir && meta.len <= MAX_SNAPSHOT_FILE_BYTES as u64 => {
            match fs.load_bytes(&target.abs_path).await {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(raw_disk) => {
                        let (no_bom, _) = strip_bom(&raw_disk);
                        let lf_for_diff = normalize_to_lf(no_bom).into_owned();
                        PreWriteState::Recorded {
                            raw_disk,
                            lf_for_diff,
                        }
                    }
                    Err(_) => PreWriteState::Unrecorded,
                },
                Err(_) => PreWriteState::Unrecorded,
            }
        }
        Ok(Some(_)) | Err(_) => PreWriteState::Unrecorded,
    };

    if let Err(error) = target
        .write_contents(fs.as_ref(), content.clone(), event_stream)
        .await
    {
        let error = format!("写入文件失败: {error}");
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::Error {
            error,
            input_path: Some(input_path),
            diff: String::new(),
        });
    }

    let new_mtime = fs
        .metadata(&target.abs_path)
        .await
        .ok()
        .flatten()
        .map(|metadata| metadata.mtime);

    let (content_no_bom, _) = strip_bom(&content);
    let after_lf = normalize_to_lf(content_no_bom).into_owned();
    let existing_before_lf = match &pre_write_state {
        PreWriteState::Recorded { lf_for_diff, .. } => Some(lf_for_diff.clone()),
        PreWriteState::NotExisted | PreWriteState::Unrecorded => None,
    };
    let old_text_for_diff = existing_before_lf.clone().unwrap_or_default();
    let unified_diff = cx
        .background_spawn({
            let old_text = old_text_for_diff.clone();
            let after_lf = after_lf.clone();
            async move { language::unified_diff(&old_text, &after_lf) }
        })
        .await;

    let language_registry = context.language_registry().clone();
    event_stream.update_diff(cx.new(|_| {
        Diff::finalized_shared(
            input_path.to_string_lossy().into_owned(),
            existing_before_lf.as_deref().map(Arc::from),
            Arc::from(after_lf.as_str()),
            language_registry,
        )
    }));

    let existing_snapshot = match &pre_write_state {
        PreWriteState::NotExisted => ExistingFileSnapshot::NotExisted,
        PreWriteState::Recorded { raw_disk, .. } => ExistingFileSnapshot::Recorded(raw_disk),
        PreWriteState::Unrecorded => ExistingFileSnapshot::Unrecorded,
    };
    context.action_log.update(cx, |log, cx| {
        log.record_file_created(
            target.abs_path,
            target.project_path,
            existing_snapshot,
            &content,
            new_mtime,
            cx,
        );
    });

    Ok(EditSessionOutput::Success {
        input_path,
        old_text: Arc::new(old_text_for_diff),
        new_text: after_lf,
        diff: unified_diff,
    })
}

async fn execute_remote_global_skill_write(
    input_path: PathBuf,
    abs_path: PathBuf,
    content: String,
    context: &EditSessionContext,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<EditSessionOutput, EditSessionOutput> {
    let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&context.project, cx));
    let existing_before_lf = global_skill_files.load(&abs_path, cx).await.ok().map(|raw| {
        let (no_bom, _) = strip_bom(&raw);
        normalize_to_lf(no_bom).into_owned()
    });

    let buffer = match context
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(abs_path.clone(), cx)
        })
        .await
    {
        Ok(buffer) => buffer,
        Err(error) => {
            let error = format!("无法写入远程技能文件: {error}");
            event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
            return Err(EditSessionOutput::error(error));
        }
    };
    buffer.update(cx, |buffer, cx| {
        buffer.set_text(content.clone(), cx);
    });
    if let Err(error) = context
        .project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
    {
        let error = format!("保存远程技能文件失败: {error}");
        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
        return Err(EditSessionOutput::error(error));
    }

    let (content_no_bom, _) = strip_bom(&content);
    let after_lf = normalize_to_lf(content_no_bom).into_owned();
    let old_text_for_diff = existing_before_lf.clone().unwrap_or_default();
    let unified_diff = cx
        .background_spawn({
            let old_text = old_text_for_diff.clone();
            let after_lf = after_lf.clone();
            async move { language::unified_diff(&old_text, &after_lf) }
        })
        .await;

    let language_registry = context.language_registry().clone();
    event_stream.update_diff(cx.new(|_| {
        Diff::finalized_shared(
            input_path.to_string_lossy().into_owned(),
            existing_before_lf.as_deref().map(Arc::from),
            Arc::from(after_lf.as_str()),
            language_registry,
        )
    }));

    Ok(EditSessionOutput::Success {
        input_path,
        old_text: Arc::new(old_text_for_diff),
        new_text: after_lf,
        diff: unified_diff,
    })
}

struct UniqueMatch {
    start: usize,
    len: usize,
}

fn find_unique_match(
    original_content: &str,
    content_for_matching: &str,
    normalized_lf_content: &str,
    normalized_old_text: &str,
    edit_index: usize,
    file_changed_since_last_read: bool,
) -> Result<UniqueMatch, String> {
    let changed_hint = if file_changed_since_last_read {
        " 该文件自上次读取以来已在磁盘上更改。"
    } else {
        ""
    };

    // 1. Exact match in original coordinate space (handles LF files directly without remapping)
    let exact_in_orig: Vec<usize> = find_overlapping_positions(original_content, normalized_old_text);
    if exact_in_orig.len() == 1 {
        return Ok(UniqueMatch {
            start: exact_in_orig[0],
            len: normalized_old_text.len(),
        });
    }
    if exact_in_orig.len() > 1 {
        return Err(format_multiple_matches_error(
            edit_index,
            original_content,
            &exact_in_orig,
        ));
    }

    // 2. Exact match in LF-normalized space (handles CRLF / CR files when old_text uses LF)
    if normalized_lf_content != original_content {
        let exact_in_lf: Vec<usize> =
            find_overlapping_positions(normalized_lf_content, normalized_old_text);
        if exact_in_lf.len() == 1 {
            let (start, len) = map_lf_range_to_original(
                original_content,
                exact_in_lf[0],
                normalized_old_text.len(),
            );
            return Ok(UniqueMatch { start, len });
        }
        if exact_in_lf.len() > 1 {
            let orig_positions: Vec<usize> = exact_in_lf
                .iter()
                .map(|&pos| map_lf_range_to_original(original_content, pos, 0).0)
                .collect();
            return Err(format_multiple_matches_error(
                edit_index,
                original_content,
                &orig_positions,
            ));
        }
    }

    // 3. Normalized fuzzy match (trims trailing whitespace per line and normalizes smart quotes/dashes/unicode spaces)
    let normalized_content = build_normalized_content(content_for_matching);
    let normalized_query = build_normalized_content(normalized_old_text);
    if normalized_query.is_empty() {
        return Err(format!(
            "无法找到索引 {edit_index} 处编辑的匹配文本。old_text 未匹配文件中的任何内容。{changed_hint}请重新读取文件以获取当前内容。"
        ));
    }

    let fuzzy_positions = find_overlapping_positions(&normalized_content, &normalized_query);
    match fuzzy_positions.as_slice() {
        [] => Err(format!(
            "无法找到索引 {edit_index} 处编辑的匹配文本。old_text 未匹配文件中的任何内容。{changed_hint}请重新读取文件以获取当前内容。"
        )),
        [norm_pos] => {
            let (start_in_matching, len_in_matching) = map_normalized_range_to_original(
                content_for_matching,
                *norm_pos,
                normalized_query.len(),
            );
            Ok(UniqueMatch {
                start: start_in_matching,
                len: len_in_matching,
            })
        }
        positions => {
            let orig_positions: Vec<usize> = positions
                .iter()
                .map(|&pos| {
                    map_normalized_range_to_original(
                        content_for_matching,
                        pos,
                        normalized_query.len(),
                    )
                    .0
                })
                .collect();
            Err(format_multiple_matches_error(
                edit_index,
                original_content,
                &orig_positions,
            ))
        }
    }
}

fn format_multiple_matches_error(edit_index: usize, content: &str, byte_positions: &[usize]) -> String {
    let lines = byte_positions
        .iter()
        .map(|&pos| byte_offset_to_1based_line(content, pos).to_string())
        .collect::<Vec<_>>()
        .join("、");
    format!(
        "编辑 {edit_index} 在文件中的第 {lines} 行匹配到多个位置。请在 old_text 中提供更多上下文以唯一定位该位置。"
    )
}

fn byte_offset_to_1based_line(content: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(content.len());
    let prefix = &content.as_bytes()[..clamped];
    let mut line: u32 = 1;
    let mut idx = 0;
    while idx < prefix.len() {
        match prefix[idx] {
            b'\n' => {
                line = line.saturating_add(1);
                idx += 1;
            }
            b'\r' => {
                line = line.saturating_add(1);
                if prefix.get(idx + 1) == Some(&b'\n') {
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            _ => idx += 1,
        }
    }
    line
}

fn find_overlapping_positions(haystack: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut positions = Vec::new();
    let mut search_start = 0;
    while let Some(rel_idx) = haystack[search_start..].find(needle) {
        let abs_idx = search_start + rel_idx;
        positions.push(abs_idx);
        let Some(first_char) = haystack[abs_idx..].chars().next() else {
            break;
        };
        search_start = abs_idx + first_char.len_utf8();
    }
    positions
}

fn map_lf_range_to_original(original: &str, lf_start: usize, lf_len: usize) -> (usize, usize) {
    let lf_end = lf_start + lf_len;
    let bytes = original.as_bytes();
    let mut orig_idx = 0usize;
    let mut lf_idx = 0usize;
    let mut mapped_start = None;
    let mut mapped_end = None;

    while orig_idx < bytes.len() {
        if lf_idx == lf_start && mapped_start.is_none() {
            mapped_start = Some(orig_idx);
        }
        if lf_idx == lf_end && mapped_end.is_none() {
            mapped_end = Some(orig_idx);
            break;
        }
        if bytes[orig_idx] == b'\r' {
            if bytes.get(orig_idx + 1) == Some(&b'\n') {
                orig_idx += 2;
            } else {
                orig_idx += 1;
            }
            lf_idx += 1;
        } else {
            orig_idx += 1;
            lf_idx += 1;
        }
    }

    if lf_idx == lf_start && mapped_start.is_none() {
        mapped_start = Some(orig_idx);
    }
    if lf_idx == lf_end && mapped_end.is_none() {
        mapped_end = Some(orig_idx);
    }

    let start = mapped_start.unwrap_or(0);
    let end = mapped_end.unwrap_or(original.len());
    (start, end.saturating_sub(start))
}

fn strip_bom(text: &str) -> (&str, bool) {
    text.strip_prefix('\u{FEFF}')
        .map_or_else(|| (text, false), |stripped| (stripped, true))
}

fn detect_line_ending(content: &str) -> &'static str {
    let bytes = content.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\r' => {
                return if bytes.get(idx + 1) == Some(&b'\n') {
                    "\r\n"
                } else {
                    "\r"
                };
            }
            b'\n' => return "\n",
            _ => idx += 1,
        }
    }
    "\n"
}

fn normalize_to_lf(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            out.push('\n');
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn restore_line_endings(text: &str, ending: &str) -> String {
    match ending {
        "\r\n" => text.replace('\n', "\r\n"),
        "\r" => text.replace('\n', "\r"),
        _ => text.to_string(),
    }
}

fn is_special_unicode_space(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

fn normalize_char(ch: char) -> char {
    if is_special_unicode_space(ch) {
        ' '
    } else if matches!(ch, '\u{2018}' | '\u{2019}') {
        '\''
    } else if matches!(ch, '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}') {
        '"'
    } else if matches!(
        ch,
        '\u{2010}'
            | '\u{2011}'
            | '\u{2012}'
            | '\u{2013}'
            | '\u{2014}'
            | '\u{2015}'
            | '\u{2212}'
    ) {
        '-'
    } else {
        ch
    }
}

fn build_normalized_content(content: &str) -> String {
    let mut normalized = String::with_capacity(content.len());
    let mut lines = content.split('\n').peekable();

    while let Some(line) = lines.next() {
        let trimmed_len = line
            .trim_end_matches(|c: char| c.is_whitespace() || is_special_unicode_space(c))
            .len();
        for (char_offset, ch) in line.char_indices() {
            if char_offset >= trimmed_len {
                continue;
            }
            normalized.push(normalize_char(ch));
        }
        if lines.peek().is_some() {
            normalized.push('\n');
        }
    }
    normalized
}

fn map_normalized_range_to_original(
    content: &str,
    norm_match_start: usize,
    norm_match_len: usize,
) -> (usize, usize) {
    let mut norm_idx = 0;
    let mut orig_idx = 0;
    let mut match_start = None;
    let mut match_end = None;
    let norm_match_end = norm_match_start + norm_match_len;
    let mut last_trimmed_end = 0;
    let mut last_has_newline = false;

    for line in content.split_inclusive('\n') {
        let line_content = line.strip_suffix('\n').unwrap_or(line);
        let has_newline = line.ends_with('\n');
        let trimmed_len = line_content
            .trim_end_matches(|c: char| c.is_whitespace() || is_special_unicode_space(c))
            .len();
        let trimmed_end = orig_idx + trimmed_len;
        last_trimmed_end = trimmed_end;
        last_has_newline = has_newline;

        for (char_offset, ch) in line_content.char_indices() {
            if char_offset >= trimmed_len {
                continue;
            }

            if norm_idx == norm_match_end && match_end.is_none() {
                match_end = Some(orig_idx + char_offset);
            }

            if norm_idx == norm_match_start && match_start.is_none() {
                match_start = Some(orig_idx + char_offset);
            }
            if match_start.is_some() && match_end.is_some() {
                break;
            }

            norm_idx += normalize_char(ch).len_utf8();
        }

        let line_content_no_cr = line_content.strip_suffix('\r').unwrap_or(line_content);
        let line_visible_end = orig_idx + line_content_no_cr.len();
        orig_idx += line_content.len();

        if has_newline {
            if norm_idx == norm_match_start && match_start.is_none() {
                match_start = Some(line_visible_end);
            }
            if norm_idx == norm_match_end && match_end.is_none() {
                match_end = Some(line_visible_end);
            }

            norm_idx += 1;
            orig_idx += 1;
        }

        if match_start.is_some() && match_end.is_some() {
            break;
        }
    }

    if norm_idx == norm_match_end && match_end.is_none() {
        match_end = Some(if last_has_newline {
            orig_idx
        } else {
            last_trimmed_end
        });
    }

    let start = match_start.unwrap_or(0);
    let end = match_end.unwrap_or(content.len());
    (start, end.saturating_sub(start))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
pub(crate) async fn test_resolve_path(
    mode: &EditSessionMode,
    path: &str,
    project: &Entity<Project>,
    cx: &mut gpui::TestAppContext,
) -> Result<ProjectPath, String> {
    cx.update(|cx| resolve_path(*mode, &PathBuf::from(path), project, cx))
}
