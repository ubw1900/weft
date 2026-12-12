mod patch;

use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow, ensure};
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use gpui::{App, AppContext, AsyncApp, Context, Entity, SharedString, Subscription, Task};
use itertools::Itertools;
use language::{
    Anchor, Buffer, Capability, LanguageRegistry, LineEnding, OffsetRangeExt as _, Point,
    TextBuffer,
};
use markdown::Markdown;
use multi_buffer::{MultiBuffer, PathKey, excerpt_context_lines};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, OnceCell, RefCell},
    cmp::Reverse,
    ops::Range,
    path::Path,
    rc::Rc,
    sync::Arc,
};
use util::ResultExt;
use util::paths::PathStyle;

const SNIPPET_LINE_THRESHOLD: usize = 200;
const SNIPPET_BYTE_THRESHOLD: usize = 16 * 1024;
const SYNTAX_HIGHLIGHT_MAX_LINES: usize = 2_000;
const SYNTAX_HIGHLIGHT_MAX_LINE_BYTES: usize = 10 * 1024;

#[derive(Debug)]
pub struct DiffPatch {
    pub files: Vec<DiffPatchFile>,
    pub fallback: Option<Entity<Markdown>>,
}

#[derive(Debug)]
pub struct DiffPatchFile {
    pub change_index: usize,
    pub hunks: Vec<DiffPatchHunk>,
}

pub struct DiffPatchHunk {
    pub header: SharedString,
    pub buffer: Entity<MultiBuffer>,
    pub path: String,
    old_start_row: u32,
    new_start_row: u32,
    old_text: Arc<str>,
    new_text: Arc<str>,
    language_registry: Arc<LanguageRegistry>,
    state: RefCell<DiffPatchHunkState>,
}

impl std::fmt::Debug for DiffPatchHunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffPatchHunk")
            .field("header", &self.header)
            .field("buffer", &self.buffer)
            .field("path", &self.path)
            .field("populated", &self.state.borrow().populated)
            .finish()
    }
}

#[derive(Debug)]
struct DiffPatchHunkState {
    populated: bool,
    _update_diff: Task<()>,
}

impl DiffPatch {
    pub(crate) fn new(
        source: &acp_v2::Diff,
        language_registry: &Arc<LanguageRegistry>,
        cx: &mut App,
    ) -> Self {
        let mut files = source
            .changes
            .iter()
            .enumerate()
            .map(|(change_index, _)| DiffPatchFile {
                change_index,
                hunks: Vec::new(),
            })
            .collect::<Vec<_>>();
        // A patch in a format Zed doesn't recognize renders as if it were omitted.
        if source
            .patch
            .as_ref()
            .is_none_or(|patch| patch.format != acp_v2::DiffPatchFormat::GitPatch)
        {
            return Self {
                files,
                fallback: None,
            };
        }

        match Self::parse(source) {
            Ok(parsed) => {
                for (change_index, file) in parsed {
                    let path = file.new_path.or(file.old_path).unwrap_or_default();
                    if let Some(render) = files.get_mut(change_index) {
                        render.hunks = file
                            .hunks
                            .into_iter()
                            .map(|hunk| {
                                DiffPatchHunk::new(hunk, &path, language_registry.clone(), cx)
                            })
                            .collect();
                    }
                }
                Self {
                    files,
                    fallback: None,
                }
            }
            Err(error) => {
                let preview = format!(
                    "差异预览不可用: {error}\n\n{}",
                    crate::ToolCallContent::patch_preview(source)
                );
                Self {
                    files,
                    fallback: Some(crate::ContentBlock::create_markdown(
                        preview,
                        language_registry,
                        cx,
                    )),
                }
            }
        }
    }

    fn parse(source: &acp_v2::Diff) -> Result<Vec<(usize, patch::PatchFile)>> {
        let patch = source
            .patch
            .as_ref()
            .ok_or_else(|| anyhow!("未提供补丁"))?;
        ensure!(
            !source.changes.is_empty(),
            "补丁没有对应的文件变更记录"
        );
        let mut change_indices: HashMap<_, Option<usize>> = HashMap::default();
        for (index, change) in source.changes.iter().enumerate() {
            if let Some(paths) = diff_change_paths(change) {
                change_indices
                    .entry(paths)
                    .and_modify(|index| *index = None)
                    .or_insert(Some(index));
            }
        }
        let mut seen = HashSet::default();
        patch::parse_patch(&patch.text)?
            .into_iter()
            .map(|mut file| {
                let paths = (
                    file.old_path.as_deref().map(Path::new),
                    file.new_path.as_deref().map(Path::new),
                );
                let anonymous = paths == (None, None);
                let paths = if anonymous {
                    let [change] = source.changes.as_slice() else {
                        return Err(anyhow!(
                            "不含文件名的补丁需要且仅需一个文件变更"
                        ));
                    };
                    diff_change_paths(change)
                        .ok_or_else(|| anyhow!("不支持的文件操作"))?
                } else {
                    paths
                };
                let index = if let Some(index) = change_indices.get(&paths) {
                    *index
                } else if [paths.0, paths.1]
                    .into_iter()
                    .flatten()
                    .any(|path| !PathStyle::Windows.has_root(path))
                {
                    // Relative Git paths have no declared root. Only associate a
                    // hunk when both sides identify one reported file operation.
                    let mut matches = change_indices.iter().filter(|(reported, _)| {
                        patch_path_matches(paths.0, reported.0)
                            && patch_path_matches(paths.1, reported.1)
                    });
                    let index = matches.next().and_then(|(_, index)| *index);
                    ensure!(matches.next().is_none(), "相对补丁路径存在歧义");
                    index
                } else {
                    None
                }
                .ok_or_else(|| {
                    anyhow!("补丁路径存在歧义或与报告的文件变更不匹配")
                })?;
                ensure!(seen.insert(index), "重复的补丁文件");
                let change = source
                    .changes
                    .get(index)
                    .ok_or_else(|| anyhow!("缺少文件变更"))?;
                ensure!(
                    matches!(change.file_type, None | Some(acp_v2::DiffFileType::Text)),
                    "为非文本文件提供了文本补丁"
                );
                if let Some((old, new)) = diff_change_paths(change) {
                    file.old_path = old.map(|path| path.to_string_lossy().into_owned());
                    file.new_path = new.map(|path| path.to_string_lossy().into_owned());
                }
                ensure!(
                    file.hunks.iter().all(|hunk| {
                        (file.old_path.is_some() || hunk.old_count == 0)
                            && (file.new_path.is_some() || hunk.new_count == 0)
                    }),
                    "代码块内容与报告的文件操作冲突"
                );
                Ok((index, file))
            })
            .collect()
    }
}

fn patch_path_matches(patch: Option<&Path>, reported: Option<&Path>) -> bool {
    match (patch, reported) {
        (None, None) => true,
        (Some(patch), Some(reported)) if PathStyle::Windows.has_root(patch) => patch == reported,
        (Some(patch), Some(reported)) => reported.ends_with(patch),
        _ => false,
    }
}

impl DiffPatchHunk {
    fn new(
        hunk: patch::PatchHunk,
        path: &str,
        language_registry: Arc<LanguageRegistry>,
        cx: &mut App,
    ) -> Self {
        let range_label = |start, count| {
            if count == 1 {
                format!("{start}")
            } else {
                format!("{start},{count}")
            }
        };
        let header = format!(
            "@@ -{} +{} @@",
            range_label(hunk.old_start, hunk.old_count),
            range_label(hunk.new_start, hunk.new_count),
        )
        .into();
        let multibuffer = cx.new(|_| MultiBuffer::without_headers(Capability::ReadOnly));
        Self {
            header,
            buffer: multibuffer,
            path: path.to_owned(),
            old_start_row: hunk.old_start.saturating_sub(u32::from(hunk.old_count > 0)),
            new_start_row: hunk.new_start.saturating_sub(u32::from(hunk.new_count > 0)),
            old_text: Arc::from(hunk.old_text),
            new_text: Arc::from(hunk.new_text),
            language_registry,
            state: RefCell::new(DiffPatchHunkState {
                populated: false,
                _update_diff: Task::ready(()),
            }),
        }
    }

    pub fn ensure_populated(&self, cx: &mut App) {
        let mut state = self.state.borrow_mut();
        if state.populated {
            return;
        }
        state.populated = true;
        let allow_syntax = should_enable_syntax_highlighting(self.new_text.as_ref())
            && should_enable_syntax_highlighting(self.old_text.as_ref());
        let new_buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(self.new_text.as_ref(), cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        let multibuffer = self.buffer.clone();
        multibuffer.update(cx, |multibuffer, cx| {
            multibuffer.clear(cx);
            multibuffer.set_source_start_row(&new_buffer.read(cx).snapshot(), self.new_start_row);
            multibuffer.set_excerpts_for_path(
                PathKey::for_buffer(&new_buffer, cx),
                new_buffer.clone(),
                [Point::new(0, 0)..new_buffer.read(cx).max_point()],
                0,
                cx,
            );
        });
        let path = self.path.clone();
        let old_text = self.old_text.clone();
        let old_start_row = self.old_start_row;
        let language_registry = self.language_registry.clone();
        state._update_diff = cx.spawn(async move |cx| {
            let language = if allow_syntax {
                language_registry
                    .load_language_for_file_path(Path::new(&path))
                    .await
                    .log_err()
            } else {
                None
            };
            if allow_syntax {
                new_buffer.update(cx, |buffer, cx| buffer.set_language(language.clone(), cx));
            }
            let snapshot = new_buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let diff = cx.new(|cx| {
                // A hunk is only a snippet: it must never offer restore/apply operations.
                BufferDiff::new(
                    &snapshot,
                    language,
                    allow_syntax.then_some(language_registry),
                    cx,
                )
            });
            diff.update(cx, |diff, cx| {
                diff.set_base_text(Some(old_text), snapshot.text, cx)
            })
            .await;
            multibuffer.update(cx, |buffer, cx| {
                buffer.set_source_start_row(&diff.read(cx).base_text(cx), old_start_row);
                buffer.add_diff(diff, cx);
                buffer.set_all_diff_hunks_expanded(cx);
            });
        });
    }

    pub fn release_populated(&self, cx: &mut App) -> bool {
        let mut state = self.state.borrow_mut();
        if !state.populated {
            return false;
        }
        state.populated = false;
        state._update_diff = Task::ready(());
        drop(state);
        self.buffer.update(cx, |multibuffer, cx| {
            multibuffer.clear(cx);
        });
        true
    }

    pub fn is_populated(&self) -> bool {
        self.state.borrow().populated
    }
}

fn diff_change_paths(change: &acp_v2::DiffChange) -> Option<(Option<&Path>, Option<&Path>)> {
    match &change.operation {
        acp_v2::DiffChangeOperation::Add(change) => Some((None, Some(&change.path.0))),
        acp_v2::DiffChangeOperation::Delete(change) => Some((Some(&change.path.0), None)),
        acp_v2::DiffChangeOperation::Modify(change) => {
            Some((Some(&change.path.0), Some(&change.path.0)))
        }
        acp_v2::DiffChangeOperation::Move(change) | acp_v2::DiffChangeOperation::Copy(change) => {
            Some((Some(&change.old_path.0), Some(&change.path.0)))
        }
        _ => None,
    }
}

pub fn diff_change_label(change: &acp_v2::DiffChange) -> String {
    match &change.operation {
        acp_v2::DiffChangeOperation::Add(change) => format!("已添加 {}", change.path.0.display()),
        acp_v2::DiffChangeOperation::Delete(change) => {
            format!("已删除 {}", change.path.0.display())
        }
        acp_v2::DiffChangeOperation::Modify(change) => {
            format!("已修改 {}", change.path.0.display())
        }
        acp_v2::DiffChangeOperation::Move(change) => format!(
            "已移动 {} → {}",
            change.old_path.0.display(),
            change.path.0.display()
        ),
        acp_v2::DiffChangeOperation::Copy(change) => format!(
            "已复制 {} → {}",
            change.old_path.0.display(),
            change.path.0.display()
        ),
        _ => "不支持的文件操作".to_owned(),
    }
}

pub const DEFAULT_SNIPPET_CONTEXT_LINES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSnippet {
    pub old_text: String,
    pub new_text: String,
    pub new_start_row: u32,
}

pub enum Diff {
    Pending(PendingDiff),
    Finalized(FinalizedDiff),
}

impl Diff {
    pub fn finalized(
        path: String,
        old_text: Option<String>,
        new_text: String,
        language_registry: Arc<LanguageRegistry>,
    ) -> Self {
        Self::finalized_shared(
            path,
            old_text.map(Arc::from),
            Arc::from(new_text),
            language_registry,
        )
    }

    pub fn finalized_shared(
        path: String,
        old_text: Option<Arc<str>>,
        new_text: Arc<str>,
        language_registry: Arc<LanguageRegistry>,
    ) -> Self {
        let base_text_exists = old_text.is_some();
        let base_text = old_text.unwrap_or_else(|| Arc::from(""));
        if should_use_snippet_mode(base_text.as_ref(), new_text.as_ref()) {
            let (snippets, diff_stats, has_changes) = compute_snippet_bundle(
                base_text.as_ref(),
                base_text_exists,
                new_text.as_ref(),
                DEFAULT_SNIPPET_CONTEXT_LINES,
            );
            return Self::finalized_snippets(
                path,
                base_text_exists,
                snippets,
                diff_stats,
                has_changes,
                language_registry,
            );
        }
        Self::Finalized(FinalizedDiff {
            path,
            base_text,
            base_text_exists,
            diff_stats: OnceCell::new(),
            state: FinalizedDiffState::Deferred(DeferredSource {
                payload: DeferredPayload::FullText(new_text),
                language_registry,
                has_changes: OnceCell::new(),
            }),
        })
    }

    /// Creates a finalized diff backed purely by pre-sliced hunk snippets so large files
    /// never retain full-file `old_text` / `new_text` copies in memory.
    pub fn finalized_snippets(
        path: String,
        base_text_exists: bool,
        snippets: Vec<DiffSnippet>,
        diff_stats: (u32, u32),
        has_changes: bool,
        language_registry: Arc<LanguageRegistry>,
    ) -> Self {
        let stats_cell = OnceCell::from(diff_stats);
        let has_changes_cell = OnceCell::from(has_changes);
        Self::Finalized(FinalizedDiff {
            path,
            base_text: Arc::from(""),
            base_text_exists,
            diff_stats: stats_cell,
            state: FinalizedDiffState::Deferred(DeferredSource {
                payload: DeferredPayload::Snippets(Arc::from(snippets)),
                language_registry,
                has_changes: has_changes_cell,
            }),
        })
    }

    /// Restores an interrupted edit's buffer to its base text.
    pub fn discard_partial_edit(&mut self, cx: &mut Context<Self>) {
        let base_text = self.base_text().clone();
        match self {
            Self::Pending(PendingDiff { new_buffer, .. }) => {
                new_buffer.update(cx, |buffer, cx| buffer.set_text(base_text.as_ref(), cx));
            }
            Self::Finalized(finalized) => {
                finalized.base_text_exists = true;
                finalized.diff_stats = OnceCell::new();
                let new_buffer =
                    finalized.with_resolved(cx, |resolved| resolved.new_buffer.clone());
                new_buffer.update(cx, |buffer, cx| {
                    buffer.set_text(base_text.as_ref(), cx);
                });
                if let FinalizedDiffState::Resolved(resolved) = &mut finalized.state {
                    if let Some(source) = &mut resolved.source {
                        source.payload = DeferredPayload::FullText(base_text);
                        source.has_changes = OnceCell::new();
                    }
                    resolved.is_snippet_mode.set(false);
                }
            }
        }
    }

    pub fn new(buffer: Entity<Buffer>, cx: &mut Context<Self>) -> Self {
        let buffer_text_snapshot = buffer.read(cx).text_snapshot();
        let language = buffer.read(cx).language().cloned();
        let language_registry = buffer.read(cx).language_registry();
        let buffer_diff = cx.new(|cx| {
            let mut diff =
                BufferDiff::new_unchanged(&buffer_text_snapshot, language, language_registry, cx);
            diff.set_operations(Arc::new(buffer_diff::RestoreDiffOperations));
            diff
        });

        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::without_headers(Capability::ReadOnly);
            multibuffer.add_diff(buffer_diff.clone(), cx);
            multibuffer
        });

        Self::Pending(PendingDiff {
            multibuffer,
            base_text: Arc::from(buffer_text_snapshot.text().as_str()),
            _subscription: cx.observe(&buffer, |this, _, cx| {
                if let Diff::Pending(diff) = this {
                    diff.update(cx);
                }
            }),
            new_buffer: buffer,
            diff: buffer_diff,
            revealed_ranges: Vec::new(),
            update_diff: Task::ready(Ok(())),
        })
    }

    pub fn reveal_range(&mut self, range: Range<Anchor>, cx: &mut Context<Self>) {
        if let Self::Pending(diff) = self {
            diff.reveal_range(range, cx);
        }
    }

    pub fn finalize(&mut self, cx: &mut Context<Self>) {
        if let Self::Pending(diff) = self {
            *self = Self::Finalized(diff.finalize(cx));
        }
    }

    /// Returns the original text before any edits were applied.
    pub fn base_text(&self) -> &Arc<str> {
        match self {
            Self::Pending(PendingDiff { base_text, .. }) => base_text,
            Self::Finalized(FinalizedDiff { base_text, .. }) => base_text,
        }
    }

    pub fn file_path(&self, cx: &App) -> Option<String> {
        match self {
            Self::Pending(PendingDiff { new_buffer, .. }) => new_buffer
                .read(cx)
                .file()
                .map(|file| file.full_path(cx).to_string_lossy().into_owned()),
            Self::Finalized(FinalizedDiff { path, .. }) => Some(path.clone()),
        }
    }

    pub fn multibuffer(&mut self, cx: &mut Context<Self>) -> Entity<MultiBuffer> {
        match self {
            Self::Pending(PendingDiff { multibuffer, .. }) => multibuffer.clone(),
            Self::Finalized(finalized) => {
                finalized.with_resolved(cx, |resolved| resolved.multibuffer.clone())
            }
        }
    }

    /// Releases materialized buffers, `MultiBuffer`, and Tree-sitter parse trees for a
    /// `Finalized` diff that owns its deferred text source, returning it to `Deferred`
    /// so it can be transparently re-materialized if shown again later.
    pub fn release_resolved(&mut self) -> bool {
        match self {
            Self::Pending(_) => false,
            Self::Finalized(finalized) => finalized.release_resolved(),
        }
    }

    pub fn is_finalized_resolved(&self) -> bool {
        matches!(
            self,
            Self::Finalized(FinalizedDiff {
                state: FinalizedDiffState::Resolved(_),
                ..
            })
        )
    }

    pub fn can_release_resolved(&self) -> bool {
        matches!(
            self,
            Self::Finalized(FinalizedDiff {
                state: FinalizedDiffState::Resolved(resolved),
                ..
            }) if resolved.source.is_some()
        )
    }

    /// Returns true if this finalized diff will be (or has been) sliced into hunk snippets
    /// instead of holding the full file text in its display buffers.
    pub fn uses_snippet_mode(&self) -> bool {
        match self {
            Self::Pending(_) => false,
            Self::Finalized(finalized) => finalized.uses_snippet_mode(),
        }
    }

    /// Returns lightweight `(lines_added, lines_removed)` stats without forcing full buffer
    /// materialization or Tree-sitter parsing.
    pub fn line_diff_stats(&self, cx: &App) -> (u32, u32) {
        match self {
            Self::Pending(PendingDiff {
                base_text,
                new_buffer,
                ..
            }) => {
                let new_text = new_buffer.read(cx).text();
                compute_line_diff_stats(base_text.as_ref(), true, &new_text)
            }
            Self::Finalized(finalized) => finalized.line_diff_stats(cx),
        }
    }

    pub fn to_markdown(&self, cx: &App) -> String {
        let (path, buffer_text) = match self {
            Self::Pending(PendingDiff {
                new_buffer,
                multibuffer,
                ..
            }) => {
                let buffer_text = multibuffer
                    .read(cx)
                    .all_buffers()
                    .iter()
                    .map(|buffer| buffer.read(cx).text())
                    .join("\n");
                let path = new_buffer
                    .read(cx)
                    .file()
                    .map(|file| file.path().display(file.path_style(cx)));
                (path, buffer_text)
            }
            Self::Finalized(finalized) => {
                let buffer_text = match &finalized.state {
                    FinalizedDiffState::Resolved(resolved) => {
                        finalized.export_resolved(resolved, cx)
                    }
                    FinalizedDiffState::Deferred(deferred) => finalized.export_deferred(deferred),
                };
                (Some(finalized.path.as_str().into()), buffer_text)
            }
        };
        format!(
            "Diff: {}\n```\n{}\n```\n",
            path.unwrap_or(MultiBuffer::DEFAULT_TITLE.into()),
            buffer_text
        )
    }

    pub fn has_revealed_range(&self, cx: &App) -> bool {
        match self {
            Self::Pending(PendingDiff { multibuffer, .. }) => !multibuffer.read(cx).is_empty(),
            Self::Finalized(finalized) => match &finalized.state {
                FinalizedDiffState::Resolved(resolved) => !resolved.multibuffer.read(cx).is_empty(),
                FinalizedDiffState::Deferred(_) => false,
            },
        }
    }

    pub fn has_changes(&self, cx: &App) -> bool {
        match self {
            Self::Pending(PendingDiff { multibuffer, .. }) => !multibuffer.read(cx).is_empty(),
            Self::Finalized(finalized) => match &finalized.state {
                FinalizedDiffState::Resolved(resolved) => {
                    finalized.resolved_has_changes(resolved, cx)
                }
                FinalizedDiffState::Deferred(deferred) => {
                    *deferred
                        .has_changes
                        .get_or_init(|| finalized.deferred_has_changes(deferred))
                }
            },
        }
    }

    pub fn needs_update(&self, old_text: &str, new_text: &str, cx: &App) -> bool {
        match self {
            Self::Pending(PendingDiff {
                base_text,
                new_buffer,
                ..
            }) => {
                base_text.as_ref() != old_text
                    || !new_buffer.read(cx).as_rope().chunks().equals_str(new_text)
            }
            Self::Finalized(finalized) => {
                let is_snippets = matches!(
                    &finalized.state,
                    FinalizedDiffState::Deferred(DeferredSource {
                        payload: DeferredPayload::Snippets(_),
                        ..
                    }) | FinalizedDiffState::Resolved(ResolvedFinalized {
                        source: Some(DeferredSource {
                            payload: DeferredPayload::Snippets(_),
                            ..
                        }),
                        ..
                    })
                );
                if is_snippets {
                    let (snippets, diff_stats, has_changes) = compute_snippet_bundle(
                        old_text,
                        finalized.base_text_exists,
                        new_text,
                        DEFAULT_SNIPPET_CONTEXT_LINES,
                    );
                    if finalized.diff_stats.get().copied() != Some(diff_stats) {
                        return true;
                    }
                    let existing_snippets = match &finalized.state {
                        FinalizedDiffState::Deferred(DeferredSource {
                            payload: DeferredPayload::Snippets(existing),
                            has_changes: existing_has_changes,
                            ..
                        })
                        | FinalizedDiffState::Resolved(ResolvedFinalized {
                            source:
                                Some(DeferredSource {
                                    payload: DeferredPayload::Snippets(existing),
                                    has_changes: existing_has_changes,
                                    ..
                                }),
                            ..
                        }) => (existing.as_ref(), existing_has_changes.get().copied()),
                        _ => return true,
                    };
                    return existing_snippets.1 != Some(has_changes)
                        || existing_snippets.0 != snippets.as_slice();
                }
                if finalized.base_text.as_ref() != old_text {
                    return true;
                }
                match &finalized.state {
                    FinalizedDiffState::Deferred(deferred) => match &deferred.payload {
                        DeferredPayload::FullText(text) => text.as_ref() != new_text,
                        DeferredPayload::Snippets(_) => true,
                    },
                    FinalizedDiffState::Resolved(resolved) => {
                        if let Some(source) = &resolved.source {
                            match &source.payload {
                                DeferredPayload::FullText(text) => text.as_ref() != new_text,
                                DeferredPayload::Snippets(_) => true,
                            }
                        } else {
                            !resolved
                                .new_buffer
                                .read(cx)
                                .as_rope()
                                .chunks()
                                .equals_str(new_text)
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn buffer(&mut self, cx: &mut Context<Self>) -> Entity<Buffer> {
        match self {
            Self::Pending(PendingDiff { new_buffer, .. }) => new_buffer.clone(),
            Self::Finalized(finalized) => {
                finalized.with_resolved(cx, |resolved| resolved.new_buffer.clone())
            }
        }
    }
}

pub struct PendingDiff {
    multibuffer: Entity<MultiBuffer>,
    base_text: Arc<str>,
    new_buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
    revealed_ranges: Vec<Range<Anchor>>,
    _subscription: Subscription,
    update_diff: Task<Result<()>>,
}

impl PendingDiff {
    pub fn update(&mut self, cx: &mut Context<Diff>) {
        let buffer = self.new_buffer.clone();
        let buffer_diff = self.diff.clone();
        let base_text = self.base_text.clone();
        self.update_diff = cx.spawn(async move |diff, cx| {
            let text_snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let base_text_snapshot = buffer_diff.read_with(cx, |diff, cx| diff.base_text(cx));
            let update = buffer_diff
                .update(cx, |diff, cx| {
                    diff.update_diff(
                        text_snapshot.clone(),
                        &base_text_snapshot,
                        Some(base_text.clone()),
                        cx,
                    )
                })
                .await;
            buffer_diff.update(cx, |diff, cx| {
                diff.set_snapshot(update.clone(), cx);
            });
            diff.update(cx, |diff, cx| {
                if let Diff::Pending(diff) = diff {
                    diff.update_visible_ranges(cx);
                }
            })
        });
    }

    pub fn reveal_range(&mut self, range: Range<Anchor>, cx: &mut Context<Diff>) {
        self.revealed_ranges.push(range);
        self.update_visible_ranges(cx);
    }

    fn finalize(&self, cx: &mut Context<Diff>) -> FinalizedDiff {
        let ranges = self.excerpt_ranges(cx);
        let base_text = self.base_text.clone();
        let new_buffer = self.new_buffer.read(cx);

        let path: String = new_buffer
            .file()
            .map(|file| file.path().display(file.path_style(cx)))
            .unwrap_or(MultiBuffer::DEFAULT_TITLE.into())
            .into();
        let replica_id = new_buffer.replica_id();
        let new_text: Arc<str> = Arc::from(new_buffer.text());
        let language_registry = new_buffer.language_registry();
        let language = new_buffer.language().cloned();
        let line_ending = new_buffer.line_ending();
        let rope = new_buffer.as_rope().clone();

        // Replace the live buffer in the multibuffer with a frozen snapshot buffer so
        // `PendingDiff`'s strong reference to the project's live `new_buffer` is dropped.
        let buffer = cx.new(|cx| {
            let allow_syntax = should_enable_syntax_highlighting(new_text.as_ref())
                && should_enable_syntax_highlighting(base_text.as_ref());
            let buffer = TextBuffer::new_normalized(
                replica_id,
                cx.entity_id().as_non_zero_u64().into(),
                line_ending,
                rope,
            );
            let mut buffer = Buffer::build(buffer, None, Capability::ReadWrite, cx);
            if allow_syntax {
                buffer.set_language(language, cx);
            }
            buffer
        });

        let buffer_diff = cx.spawn({
            let buffer = buffer.clone();
            let base_text = base_text.clone();
            async move |_this, cx| {
                buffer.update(cx, |buffer, _| buffer.parsing_idle()).await;
                build_buffer_diff(base_text, true, &buffer, cx).await
            }
        });

        let update_diff = cx.spawn({
            let buffer = buffer.clone();
            async move |diff, cx| {
                let buffer_diff = buffer_diff.await?;
                diff.update(cx, |diff, cx| {
                    diff.multibuffer(cx).update(cx, |multibuffer, cx| {
                        let path_key = PathKey::for_buffer(&buffer, cx);
                        multibuffer.clear(cx);
                        multibuffer.set_excerpts_for_path(
                            path_key,
                            buffer,
                            ranges,
                            excerpt_context_lines(cx),
                            cx,
                        );
                        multibuffer.add_diff(buffer_diff.clone(), cx);
                    });

                    cx.notify();
                })
            }
        });

        let source = language_registry.map(|language_registry| DeferredSource {
            payload: DeferredPayload::FullText(new_text),
            language_registry,
            has_changes: OnceCell::new(),
        });

        FinalizedDiff {
            path,
            base_text,
            base_text_exists: true,
            diff_stats: OnceCell::new(),
            state: FinalizedDiffState::Resolved(ResolvedFinalized {
                new_buffer: buffer,
                multibuffer: self.multibuffer.clone(),
                _update_diff: update_diff,
                populated: Rc::new(Cell::new(true)),
                source,
                is_snippet_mode: Rc::new(Cell::new(false)),
            }),
        }
    }

    fn update_visible_ranges(&mut self, cx: &mut Context<Diff>) {
        let ranges = self.excerpt_ranges(cx);
        self.multibuffer.update(cx, |multibuffer, cx| {
            multibuffer.set_excerpts_for_path(
                PathKey::for_buffer(&self.new_buffer, cx),
                self.new_buffer.clone(),
                ranges,
                excerpt_context_lines(cx),
                cx,
            );
            let end = multibuffer.len(cx);
            Some(multibuffer.snapshot(cx).offset_to_point(end).row + 1)
        });
        cx.notify();
    }

    fn excerpt_ranges(&self, cx: &App) -> Vec<Range<Point>> {
        let buffer = self.new_buffer.read(cx);
        let mut ranges = self
            .diff
            .read(cx)
            .snapshot(cx)
            .hunks_intersecting_range(
                Anchor::min_for_buffer(buffer.remote_id())
                    ..Anchor::max_for_buffer(buffer.remote_id()),
                buffer,
            )
            .map(|diff_hunk| diff_hunk.buffer_range.to_point(buffer))
            .collect::<Vec<_>>();
        ranges.extend(
            self.revealed_ranges
                .iter()
                .map(|range| range.to_point(buffer)),
        );
        ranges.sort_unstable_by_key(|range| (range.start, Reverse(range.end)));

        // Merge adjacent ranges
        let mut ranges = ranges.into_iter().peekable();
        let mut merged_ranges = Vec::new();
        while let Some(mut range) = ranges.next() {
            while let Some(next_range) = ranges.peek() {
                if range.end >= next_range.start {
                    range.end = range.end.max(next_range.end);
                    ranges.next();
                } else {
                    break;
                }
            }

            merged_ranges.push(range);
        }
        merged_ranges
    }
}

pub struct FinalizedDiff {
    path: String,
    base_text: Arc<str>,
    base_text_exists: bool,
    diff_stats: OnceCell<(u32, u32)>,
    state: FinalizedDiffState,
}

enum FinalizedDiffState {
    Deferred(DeferredSource),
    Resolved(ResolvedFinalized),
}

#[derive(Clone)]
enum DeferredPayload {
    FullText(Arc<str>),
    Snippets(Arc<[DiffSnippet]>),
}

struct DeferredSource {
    payload: DeferredPayload,
    language_registry: Arc<LanguageRegistry>,
    has_changes: OnceCell<bool>,
}

struct ResolvedFinalized {
    new_buffer: Entity<Buffer>,
    multibuffer: Entity<MultiBuffer>,
    _update_diff: Task<Result<()>>,
    populated: Rc<Cell<bool>>,
    source: Option<DeferredSource>,
    is_snippet_mode: Rc<Cell<bool>>,
}

impl FinalizedDiff {
    fn with_resolved<T>(&mut self, cx: &mut App, read: impl FnOnce(&ResolvedFinalized) -> T) -> T {
        if let FinalizedDiffState::Resolved(resolved) = &self.state {
            return read(resolved);
        }

        let FinalizedDiffState::Deferred(deferred) = &self.state else {
            unreachable!()
        };
        let preserved_source = DeferredSource {
            payload: deferred.payload.clone(),
            language_registry: deferred.language_registry.clone(),
            has_changes: deferred.has_changes.clone(),
        };
        let resolved = build_finalized(
            self.path.clone(),
            self.base_text_exists,
            self.base_text.clone(),
            preserved_source,
            cx,
        );
        let result = read(&resolved);
        self.state = FinalizedDiffState::Resolved(resolved);
        result
    }

    fn release_resolved(&mut self) -> bool {
        let language_registry = match &self.state {
            FinalizedDiffState::Resolved(resolved) => match &resolved.source {
                Some(source) => source.language_registry.clone(),
                None => return false,
            },
            FinalizedDiffState::Deferred(_) => return false,
        };
        let placeholder = FinalizedDiffState::Deferred(DeferredSource {
            payload: DeferredPayload::FullText(Arc::from("")),
            language_registry,
            has_changes: OnceCell::new(),
        });
        let previous = std::mem::replace(&mut self.state, placeholder);
        if let FinalizedDiffState::Resolved(resolved) = previous
            && let Some(source) = resolved.source
        {
            self.state = FinalizedDiffState::Deferred(source);
            return true;
        }
        false
    }

    fn uses_snippet_mode(&self) -> bool {
        match &self.state {
            FinalizedDiffState::Deferred(deferred) => match &deferred.payload {
                DeferredPayload::Snippets(_) => true,
                DeferredPayload::FullText(new_text) => {
                    should_use_snippet_mode(self.base_text.as_ref(), new_text.as_ref())
                }
            },
            FinalizedDiffState::Resolved(resolved) => {
                if resolved.is_snippet_mode.get() {
                    true
                } else if let Some(source) = &resolved.source {
                    match &source.payload {
                        DeferredPayload::Snippets(_) => true,
                        DeferredPayload::FullText(new_text) => {
                            should_use_snippet_mode(self.base_text.as_ref(), new_text.as_ref())
                        }
                    }
                } else {
                    false
                }
            }
        }
    }

    fn line_diff_stats(&self, cx: &App) -> (u32, u32) {
        *self.diff_stats.get_or_init(|| {
            let new_text_owned: Option<String>;
            let new_text: &str = match &self.state {
                FinalizedDiffState::Deferred(deferred) => match &deferred.payload {
                    DeferredPayload::FullText(text) => text.as_ref(),
                    DeferredPayload::Snippets(snippets) => {
                        return compute_snippets_line_diff_stats(snippets, self.base_text_exists);
                    }
                },
                FinalizedDiffState::Resolved(resolved) => {
                    if let Some(source) = &resolved.source {
                        match &source.payload {
                            DeferredPayload::FullText(text) => text.as_ref(),
                            DeferredPayload::Snippets(snippets) => {
                                return compute_snippets_line_diff_stats(
                                    snippets,
                                    self.base_text_exists,
                                );
                            }
                        }
                    } else {
                        new_text_owned = Some(resolved.new_buffer.read(cx).text());
                        new_text_owned.as_deref().unwrap_or("")
                    }
                }
            };
            compute_line_diff_stats(self.base_text.as_ref(), self.base_text_exists, new_text)
        })
    }

    fn deferred_has_changes(&self, deferred: &DeferredSource) -> bool {
        match &deferred.payload {
            DeferredPayload::FullText(new_text) => {
                self.normalized_changed_text(new_text.as_ref()).is_some()
            }
            DeferredPayload::Snippets(snippets) => !self.base_text_exists || !snippets.is_empty(),
        }
    }

    fn export_deferred(&self, deferred: &DeferredSource) -> String {
        match &deferred.payload {
            DeferredPayload::FullText(new_text) => self
                .normalized_changed_text(new_text.as_ref())
                .unwrap_or_default(),
            DeferredPayload::Snippets(snippets) => snippets
                .iter()
                .map(|snippet| snippet.new_text.as_str())
                .join("\n"),
        }
    }

    fn resolved_has_changes(&self, resolved: &ResolvedFinalized, cx: &App) -> bool {
        if let Some(source) = &resolved.source {
            return *source
                .has_changes
                .get_or_init(|| self.deferred_has_changes(source));
        }
        if resolved.populated.get() {
            return !resolved.multibuffer.read(cx).is_empty();
        }
        self.normalized_changed_text(resolved.new_buffer.read(cx).text().as_str())
            .is_some()
    }

    fn export_resolved(&self, resolved: &ResolvedFinalized, cx: &App) -> String {
        if let Some(source) = &resolved.source {
            return self.export_deferred(source);
        }
        if resolved.populated.get() {
            return resolved
                .multibuffer
                .read(cx)
                .all_buffers()
                .iter()
                .map(|buffer| buffer.read(cx).text())
                .join("\n");
        }
        self.normalized_changed_text(resolved.new_buffer.read(cx).text().as_str())
            .unwrap_or_default()
    }

    fn normalized_changed_text(&self, new_text: &str) -> Option<String> {
        let base_text = LineEnding::normalize_arc(self.base_text.clone());
        let mut normalized_new = new_text.to_string();
        LineEnding::normalize(&mut normalized_new);
        (!self.base_text_exists || normalized_new.as_str() != base_text.as_ref())
            .then_some(normalized_new)
    }
}

pub fn should_use_snippet_mode(base_text: &str, new_text: &str) -> bool {
    if base_text.len() > SNIPPET_BYTE_THRESHOLD || new_text.len() > SNIPPET_BYTE_THRESHOLD {
        return true;
    }
    let count_exceeds = |text: &str| {
        text.as_bytes()
            .iter()
            .filter(|&&byte| byte == b'\n')
            .take(SNIPPET_LINE_THRESHOLD + 1)
            .count()
            > SNIPPET_LINE_THRESHOLD
    };
    count_exceeds(base_text) || count_exceeds(new_text)
}

fn should_enable_syntax_highlighting(text: &str) -> bool {
    let mut line_count = 0usize;
    for line in text.split('\n') {
        line_count += 1;
        if line_count > SYNTAX_HIGHLIGHT_MAX_LINES || line.len() > SYNTAX_HIGHLIGHT_MAX_LINE_BYTES {
            return false;
        }
    }
    true
}

pub fn compute_line_diff_stats(
    base_text: &str,
    base_text_exists: bool,
    new_text: &str,
) -> (u32, u32) {
    let base_normalized = normalize_lf_cow(base_text);
    let new_normalized = normalize_lf_cow(new_text);

    if !base_text_exists {
        if new_normalized.is_empty() {
            return (0, 0);
        }
        let added = split_lines_preserve_trailing(&new_normalized).len() as u32;
        return (added, 0);
    }

    if base_normalized.as_ref() == new_normalized.as_ref() {
        return (0, 0);
    }

    let mut added = 0u32;
    let mut removed = 0u32;
    for (old_rows, new_rows) in language::line_diff(&base_normalized, &new_normalized) {
        removed = removed.saturating_add(old_rows.end.saturating_sub(old_rows.start));
        added = added.saturating_add(new_rows.end.saturating_sub(new_rows.start));
    }
    (added, removed)
}

fn compute_snippets_line_diff_stats(snippets: &[DiffSnippet], base_text_exists: bool) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for snippet in snippets {
        let (snippet_added, snippet_removed) = compute_line_diff_stats(
            &snippet.old_text,
            base_text_exists,
            &snippet.new_text,
        );
        added = added.saturating_add(snippet_added);
        removed = removed.saturating_add(snippet_removed);
    }
    (added, removed)
}

pub fn compute_snippet_bundle(
    base_text: &str,
    base_text_exists: bool,
    new_text: &str,
    context_lines: u32,
) -> (Vec<DiffSnippet>, (u32, u32), bool) {
    let base_normalized = normalize_lf_cow(base_text);
    let new_normalized = normalize_lf_cow(new_text);

    if !base_text_exists {
        let added = if new_normalized.is_empty() {
            0
        } else {
            split_lines_preserve_trailing(&new_normalized).len() as u32
        };
        let snippets = vec![DiffSnippet {
            old_text: String::new(),
            new_text: new_normalized.into_owned(),
            new_start_row: 0,
        }];
        return (snippets, (added, 0), true);
    }

    if base_normalized.as_ref() == new_normalized.as_ref() {
        return (Vec::new(), (0, 0), false);
    }

    let edits = language::line_diff(&base_normalized, &new_normalized);
    if edits.is_empty() {
        return (Vec::new(), (0, 0), false);
    }

    let mut added = 0u32;
    let mut removed = 0u32;
    for (old_rows, new_rows) in &edits {
        removed = removed.saturating_add(old_rows.end.saturating_sub(old_rows.start));
        added = added.saturating_add(new_rows.end.saturating_sub(new_rows.start));
    }

    let snippets = build_snippets_from_edits(
        &base_normalized,
        &new_normalized,
        edits,
        context_lines,
    );
    (snippets, (added, removed), true)
}

fn normalize_lf_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        let mut owned = text.to_string();
        LineEnding::normalize(&mut owned);
        std::borrow::Cow::Owned(owned)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

fn split_lines_preserve_trailing(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

pub fn compute_hunk_snippets(
    base_text: &str,
    base_text_exists: bool,
    new_text: &str,
    context_lines: u32,
) -> Vec<DiffSnippet> {
    let base_normalized = normalize_lf_cow(base_text);
    let new_normalized = normalize_lf_cow(new_text);

    if !base_text_exists {
        return vec![DiffSnippet {
            old_text: String::new(),
            new_text: new_normalized.into_owned(),
            new_start_row: 0,
        }];
    }

    if base_normalized.as_ref() == new_normalized.as_ref() {
        return Vec::new();
    }

    let edits = language::line_diff(&base_normalized, &new_normalized);
    if edits.is_empty() {
        return Vec::new();
    }

    build_snippets_from_edits(&base_normalized, &new_normalized, edits, context_lines)
}

fn build_snippets_from_edits(
    base_normalized: &str,
    new_normalized: &str,
    edits: Vec<(Range<u32>, Range<u32>)>,
    context_lines: u32,
) -> Vec<DiffSnippet> {
    let old_lines = split_lines_preserve_trailing(base_normalized);
    let new_lines = split_lines_preserve_trailing(new_normalized);
    let old_len = old_lines.len() as u32;
    let new_len = new_lines.len() as u32;

    let mut groups: Vec<(Range<u32>, Range<u32>)> = Vec::new();
    for (old_range, new_range) in edits {
        let expanded_old_start = old_range.start.saturating_sub(context_lines);
        let expanded_old_end = old_range.end.saturating_add(context_lines).min(old_len);
        let expanded_new_start = new_range.start.saturating_sub(context_lines);
        let expanded_new_end = new_range.end.saturating_add(context_lines).min(new_len);

        if let Some((last_old, last_new)) = groups.last_mut()
            && expanded_old_start <= last_old.end
            && expanded_new_start <= last_new.end
        {
            last_old.end = last_old.end.max(expanded_old_end);
            last_new.end = last_new.end.max(expanded_new_end);
        } else {
            groups.push((
                expanded_old_start..expanded_old_end,
                expanded_new_start..expanded_new_end,
            ));
        }
    }

    let slice_joined = |lines: &[&str], range: Range<u32>, trailing_newline: bool| -> String {
        let start = (range.start as usize).min(lines.len());
        let end = (range.end as usize).min(lines.len());
        if start >= end {
            return String::new();
        }
        let mut out = lines[start..end].join("\n");
        if end < lines.len() || trailing_newline {
            out.push('\n');
        }
        out
    };

    let old_trailing_newline = base_normalized.ends_with('\n');
    let new_trailing_newline = new_normalized.ends_with('\n');

    groups
        .into_iter()
        .map(|(old_range, new_range)| DiffSnippet {
            old_text: slice_joined(&old_lines, old_range, old_trailing_newline),
            new_text: slice_joined(&new_lines, new_range.clone(), new_trailing_newline),
            new_start_row: new_range.start,
        })
        .collect()
}

fn build_finalized(
    path: String,
    base_text_exists: bool,
    base_text: Arc<str>,
    source: DeferredSource,
    cx: &mut App,
) -> ResolvedFinalized {
    let multibuffer = cx.new(|_| MultiBuffer::without_headers(Capability::ReadOnly));
    let populated = Rc::new(Cell::new(false));
    let payload = source.payload.clone();
    let use_snippets = match &payload {
        DeferredPayload::Snippets(_) => true,
        DeferredPayload::FullText(new_text) => {
            should_use_snippet_mode(base_text.as_ref(), new_text.as_ref())
        }
    };
    let is_snippet_mode = Rc::new(Cell::new(use_snippets));
    let language_registry = source.language_registry.clone();
    let context_lines = excerpt_context_lines(cx);

    let new_buffer = match &payload {
        DeferredPayload::FullText(new_text) if !use_snippets => {
            cx.new(|cx| Buffer::local(new_text.as_ref(), cx))
        }
        _ => cx.new(|cx| Buffer::local("", cx)),
    };

    let task = cx.spawn({
        let multibuffer = multibuffer.clone();
        let buffer = new_buffer.clone();
        let populated = populated.clone();
        async move |cx| {
            let language = language_registry
                .load_language_for_file_path(Path::new(&path))
                .await
                .log_err();

            if use_snippets {
                let snippets: Vec<DiffSnippet> = match payload {
                    DeferredPayload::Snippets(snippets) => snippets.to_vec(),
                    DeferredPayload::FullText(new_text) => {
                        cx.background_spawn({
                            let base_text = base_text.clone();
                            async move {
                                compute_hunk_snippets(
                                    base_text.as_ref(),
                                    base_text_exists,
                                    new_text.as_ref(),
                                    context_lines,
                                )
                            }
                        })
                        .await
                    }
                };

                let mut old_row_delta = 0i64;
                for (snippet_ix, snippet) in snippets.into_iter().enumerate() {
                    // Stored snippets have only a new-side position; gaps between snippets are unchanged.
                    let old_start_row = (i64::from(snippet.new_start_row) + old_row_delta)
                        .clamp(0, i64::from(u32::MAX)) as u32;
                    old_row_delta += snippet.old_text.lines().count() as i64
                        - snippet.new_text.lines().count() as i64;
                    let allow_syntax = should_enable_syntax_highlighting(&snippet.new_text)
                        && should_enable_syntax_highlighting(&snippet.old_text);
                    let snippet_language = if allow_syntax { language.clone() } else { None };
                    let snippet_buffer = cx.new(|cx| {
                        let mut buffer = Buffer::local(snippet.new_text, cx);
                        buffer.set_capability(Capability::ReadOnly, cx);
                        buffer.set_language(snippet_language, cx);
                        buffer
                    });
                    if allow_syntax {
                        snippet_buffer
                            .update(cx, |buffer, _| buffer.parsing_idle())
                            .await;
                    }

                    let diff = build_buffer_diff(
                        Arc::from(snippet.old_text),
                        base_text_exists,
                        &snippet_buffer,
                        cx,
                    )
                    .await?;

                    multibuffer.update(cx, |multibuffer, cx| {
                        let snapshot = snippet_buffer.read(cx).snapshot();
                        multibuffer.set_source_start_row(&snapshot, snippet.new_start_row);
                        multibuffer.set_source_start_row(&diff.read(cx).base_text(cx), old_start_row);
                        let max_point = snapshot.max_point();
                        let path_key = PathKey::sorted(snippet_ix as u64);
                        multibuffer.set_excerpts_for_path(
                            path_key,
                            snippet_buffer.clone(),
                            [Point::new(0, 0)..max_point],
                            0,
                            cx,
                        );
                        multibuffer.add_diff(diff, cx);
                    });
                }

                populated.set(true);
                return anyhow::Ok(());
            }

            let DeferredPayload::FullText(new_text) = payload else {
                unreachable!()
            };
            let allow_syntax = should_enable_syntax_highlighting(new_text.as_ref())
                && should_enable_syntax_highlighting(base_text.as_ref());
            if allow_syntax {
                buffer.update(cx, |buffer, cx| buffer.set_language(language, cx));
                buffer.update(cx, |buffer, _| buffer.parsing_idle()).await;
            }

            let diff = build_buffer_diff(base_text, base_text_exists, &buffer, cx).await?;

            multibuffer.update(cx, |multibuffer, cx| {
                let hunk_ranges = {
                    let buffer = buffer.read(cx);
                    diff.read(cx)
                        .snapshot(cx)
                        .hunks_intersecting_range(
                            Anchor::min_for_buffer(buffer.remote_id())
                                ..Anchor::max_for_buffer(buffer.remote_id()),
                            buffer,
                        )
                        .map(|diff_hunk| diff_hunk.buffer_range.to_point(buffer))
                        .collect::<Vec<_>>()
                };

                multibuffer.set_excerpts_for_path(
                    PathKey::for_buffer(&buffer, cx),
                    buffer.clone(),
                    hunk_ranges,
                    context_lines,
                    cx,
                );
                multibuffer.add_diff(diff, cx);
            });

            populated.set(true);
            anyhow::Ok(())
        }
    });

    ResolvedFinalized {
        new_buffer,
        multibuffer,
        _update_diff: task,
        populated,
        source: Some(source),
        is_snippet_mode,
    }
}

async fn build_buffer_diff(
    old_text: Arc<str>,
    base_text_exists: bool,
    buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<Entity<BufferDiff>> {
    let language = cx.update(|cx| buffer.read(cx).language().cloned());
    let language_registry = cx.update(|cx| buffer.read(cx).language_registry());
    let buffer = cx.update(|cx| buffer.read(cx).snapshot());
    let base_text = base_text_exists.then(|| old_text);

    let diff = cx.new(|cx| {
        let mut diff = BufferDiff::new(&buffer, language, language_registry, cx);
        diff.set_operations(Arc::new(buffer_diff::RestoreDiffOperations));
        diff
    });
    diff.update(cx, |diff, cx| {
        diff.set_base_text(base_text, buffer.text, cx)
    })
    .await;
    Ok(diff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use indoc::indoc;
    use language::Buffer;
    use serde_json::json;

    use crate::Diff;

    fn source(patch: &str, changes: serde_json::Value) -> acp_v2::Diff {
        serde_json::from_value(json!({
            "changes": changes,
            "patch": {"format": "git_patch", "text": patch}
        }))
        .expect("差异测试数据")
    }

    #[test]
    fn test_patch_file_association() {
        let bare = "@@ -10 +10 @@\n-before\n+after\n";
        let single = json!([{"operation": "modify", "path": "/one"}]);
        let parsed = DiffPatch::parse(&source(bare, single.clone())).expect("唯一的无文件名代码块");
        assert_eq!(parsed[0].0, 0);
        assert_eq!(parsed[0].1.new_path.as_deref(), Some("/one"));
        assert!(
            DiffPatch::parse(&source(
                bare,
                json!([
                    {"operation": "modify", "path": "/one"},
                    {"operation": "modify", "path": "/two"}
                ])
            ))
            .is_err(),
            "无文件名的代码块不得猜测文件"
        );
        let unified = "--- /one\n+++ /one\n@@ -10 +10 @@\n-before\n+after\n";
        assert!(DiffPatch::parse(&source(unified, single)).is_ok());
        assert!(
            DiffPatch::parse(&source(
                unified,
                json!([
                    {"operation": "modify", "path": "/two"}
                ])
            ))
            .is_err(),
            "路径不匹配时必须回退"
        );
        assert!(
            DiffPatch::parse(&source(
                unified,
                json!([
                    {"operation": "modify", "path": "/one", "fileType": "binary"}
                ])
            ))
            .is_err(),
            "非文本文件不能以文本差异渲染"
        );
        assert!(
            DiffPatch::parse(&source(
                bare,
                json!([
                    {"operation": "add", "path": "/one"}
                ])
            ))
            .is_err(),
            "新增文件不能包含已删除的内容"
        );
        let rename = "--- /old\n+++ /new\n@@ -1 +1 @@\n-before\n+after\n";
        assert!(
            DiffPatch::parse(&source(
                rename,
                json!([
                    {"operation": "move", "oldPath": "/old", "path": "/new"}
                ])
            ))
            .is_ok()
        );
        for (patch, changes, expected) in [
            (
                "--- a/src/one.rs\n+++ b/src/one.rs\n@@ -1 +1 @@\n-old\n+new\n",
                json!([
                    {"operation": "modify", "path": "/project/src/one.rs"},
                    {"operation": "modify", "path": "/project/src/two.rs"}
                ]),
                Some((0, Some("/project/src/one.rs"), Some("/project/src/one.rs"))),
            ),
            (
                "--- old.rs\n+++ new.rs\n@@ -1 +1 @@\n-old\n+new\n",
                json!([
                    {"operation": "move", "oldPath": "/project/old.rs", "path": "/project/new.rs"},
                    {"operation": "move", "oldPath": "/other/old.rs", "path": "/other/different.rs"}
                ]),
                Some((0, Some("/project/old.rs"), Some("/project/new.rs"))),
            ),
            (
                "--- /dev/null\n+++ b/added.rs\n@@ -0,0 +1 @@\n+new\n",
                json!([{"operation": "add", "path": "/project/added.rs"}]),
                Some((0, None, Some("/project/added.rs"))),
            ),
            (
                "--- a/deleted.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n",
                json!([{"operation": "delete", "path": "/project/deleted.rs"}]),
                Some((0, Some("/project/deleted.rs"), None)),
            ),
            (
                "--- one.rs\n+++ one.rs\n@@ -1 +1 @@\n-old\n+new\n",
                json!([
                    {"operation": "modify", "path": "/project/one.rs"},
                    {"operation": "modify", "path": "/other/one.rs"}
                ]),
                None,
            ),
            (
                "--- src/one.rs\n+++ src/one.rs\n@@ -1 +1 @@\n-old\n+new\n",
                json!([{"operation": "modify", "path": "/project/not-src/one.rs"}]),
                None,
            ),
            (
                "--- old.rs\n+++ wrong.rs\n@@ -1 +1 @@\n-old\n+new\n",
                json!([{"operation": "copy", "oldPath": "/project/old.rs", "path": "/project/new.rs"}]),
                None,
            ),
        ] {
            let parsed = DiffPatch::parse(&source(patch, changes));
            if let Some((index, old, new)) = expected {
                let parsed = parsed.expect("unique relative paths");
                assert_eq!(parsed.len(), 1);
                assert_eq!(parsed[0].0, index);
                assert_eq!(parsed[0].1.old_path.as_deref(), old);
                assert_eq!(parsed[0].1.new_path.as_deref(), new);
            } else {
                assert!(parsed.is_err(), "{patch}");
            }
        }
    }

    #[test]
    fn test_patch_file_association_rejects_ambiguity_and_unknown_types() {
        let patch = "diff --git /one /one\n--- /one\n+++ /one\n@@ -1 +1 @@\n-old\n+new\n";
        assert!(
            DiffPatch::parse(&source(
                patch,
                json!([
                    {"operation": "modify", "path": "/one"},
                    {"operation": "modify", "path": "/one"}
                ])
            ))
            .is_err(),
            "重复声明的路径存在歧义"
        );
        assert!(
            DiffPatch::parse(&source(
                &patch.repeat(2),
                json!([
                    {"operation": "modify", "path": "/one"}
                ])
            ))
            .is_err(),
            "重复的补丁区块不得相互覆盖"
        );
        for file_type in ["_future", "directory", "symlink"] {
            assert!(
                DiffPatch::parse(&source(
                    patch,
                    json!([
                        {"operation": "modify", "path": "/one", "fileType": file_type}
                    ])
                ))
                .is_err(),
                "{file_type} 不是未指定的文件类型"
            );
        }
        assert!(
            DiffPatch::parse(&source(
                patch,
                json!([
                    {"operation": "_future", "path": "/one"}
                ])
            ))
            .is_err()
        );
        assert!(
            DiffPatch::parse(&source(
                "--- /old\n+++ /new\n@@ -1 +1 @@\n-before\n+after\n",
                json!([{"operation": "copy", "oldPath": "/old", "path": "/new"}])
            ))
            .is_ok()
        );
    }

    #[test]
    fn test_patch_file_association_preserves_declared_order_for_large_patches() {
        let changes = (0..1_000)
            .map(|index| json!({"operation": "modify", "path": format!("/file-{index}")}))
            .collect::<Vec<_>>();
        let patch = (0..1_000)
            .rev()
            .map(|index| format!(
                "diff --git /file-{index} /file-{index}\n--- /file-{index}\n+++ /file-{index}\n@@ -1 +1 @@\n-old\n+new\n"
            ))
            .collect::<String>();
        let parsed = DiffPatch::parse(&source(&patch, json!(changes))).expect("大型补丁");
        assert_eq!(parsed.len(), 1_000);
        for ((change_index, file), expected) in parsed.iter().zip((0..1_000).rev()) {
            assert_eq!(*change_index, expected);
            assert_eq!(file.new_path.as_ref(), Some(&format!("/file-{expected}")));
        }
    }

    #[gpui::test]
    fn test_patch_fallback_retains_file_rows_and_raw_text(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let languages = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
            let mut source = source(
                "not a patch\n```",
                json!([
                    {"operation": "modify", "path": "/one"}
                ]),
            );
            let render = DiffPatch::new(&source, &languages, cx);
            assert_eq!(render.files.len(), 1);
            assert!(render.files[0].hunks.is_empty());
            let fallback = render.fallback.expect("格式错误的补丁回退");
            assert!(fallback.read(cx).source().contains("not a patch\n```"));
            source.patch = None;
            let render = DiffPatch::new(&source, &languages, cx);
            assert_eq!(render.files.len(), 1);
            assert!(render.files[0].hunks.is_empty());
            assert!(render.fallback.is_none());
            source.patch = Some(acp_v2::DiffPatch::new("opaque format\n``` nested"));
            source.patch.as_mut().expect("patch").format =
                acp_v2::DiffPatchFormat::Other("_future".into());
            let render = DiffPatch::new(&source, &languages, cx);
            assert_eq!(render.files.len(), 1);
            assert!(
                render.fallback.is_none(),
                "an unrecognized format renders from changes as if patch were omitted"
            );
            let content = crate::ToolCallContent::DiffPatch { source, render };
            assert!(
                content
                    .to_markdown(cx)
                    .contains("opaque format\n``` nested"),
                "即使格式不受支持,导出也必须保留提供的文本"
            );
        });
    }

    #[gpui::test]
    async fn test_pending_diff(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("hello!", cx));
        let diff = cx.new(|cx| Diff::new(buffer.clone(), cx));
        let multibuffer = diff.update(cx, |diff, cx| diff.multibuffer(cx));
        buffer.update(cx, |buffer, cx| {
            buffer.set_text("HELLO!", cx);
        });
        cx.run_until_parked();

        diff.update(cx, |diff, cx| diff.finalize(cx));
        assert_eq!(
            diff.update(cx, |diff, cx| diff.multibuffer(cx)),
            multibuffer
        );
        cx.run_until_parked();

        buffer.update(cx, |buffer, cx| buffer.set_text("later", cx));
        cx.run_until_parked();
        assert_eq!(
            multibuffer.read_with(cx, |multibuffer, cx| {
                multibuffer
                    .all_buffers()
                    .iter()
                    .map(|buffer| buffer.read(cx).text())
                    .collect::<Vec<_>>()
            }),
            ["HELLO!"]
        );
    }

    #[gpui::test]
    async fn test_finalized_diff_export_survives_resolution(cx: &mut TestAppContext) {
        let languages =
            cx.update(|cx| Arc::new(LanguageRegistry::test(cx.background_executor().clone())));
        for (old_text, new_text, expected_changes, expected_body) in [
            (Some("same"), "same", false, ""),
            (Some("before"), "after", true, "after"),
            (Some("a\r\nb"), "a\r\nb", false, ""),
            (Some("a\nb"), "a\r\nb", false, ""),
            (None, "added", true, "added"),
            (None, "", true, ""),
            (Some(""), "", false, ""),
            (Some("removed"), "", true, ""),
        ] {
            let diff = cx.new(|_| {
                Diff::finalized(
                    "test.rs".into(),
                    old_text.map(str::to_string),
                    new_text.to_string(),
                    languages.clone(),
                )
            });
            let exported_before = cx.update(|cx| diff.read(cx).to_markdown(cx));
            assert_eq!(
                exported_before,
                format!("Diff: test.rs\n```\n{expected_body}\n```\n")
            );
            assert!(diff.read_with(cx, |diff, _| matches!(
                diff,
                Diff::Finalized(FinalizedDiff {
                    state: FinalizedDiffState::Deferred(_),
                    ..
                })
            )));
            assert_eq!(
                cx.update(|cx| diff.read(cx).has_changes(cx)),
                expected_changes,
                "unexpected has_changes before resolving {old_text:?} -> {new_text:?}"
            );

            let multibuffer = diff.update(cx, |diff, cx| diff.multibuffer(cx));
            assert_eq!(
                diff.update(cx, |diff, cx| diff.multibuffer(cx)),
                multibuffer
            );

            assert_eq!(
                cx.update(|cx| diff.read(cx).has_changes(cx)),
                expected_changes,
                "has_changes must not wait for the async build {old_text:?} -> {new_text:?}"
            );
            assert_eq!(
                cx.update(|cx| diff.read(cx).to_markdown(cx)),
                exported_before,
                "export must not wait for the async build {old_text:?} -> {new_text:?}"
            );

            cx.run_until_parked();

            let exported_after = cx.update(|cx| diff.read(cx).to_markdown(cx));
            assert_eq!(
                cx.update(|cx| diff.read(cx).has_changes(cx)),
                expected_changes,
                "has_changes changed when resolving {old_text:?} -> {new_text:?}"
            );
            assert_eq!(
                exported_after, exported_before,
                "export changed when resolving {old_text:?} -> {new_text:?}"
            );
        }
    }

    #[gpui::test]
    async fn test_snippet_source_rows_after_an_earlier_insertion(cx: &mut TestAppContext) {
        let languages =
            cx.update(|cx| Arc::new(LanguageRegistry::test(cx.background_executor().clone())));
        let diff = cx.new(|_| {
            Diff::finalized_snippets(
                "test.rs".into(),
                true,
                vec![
                    DiffSnippet {
                        old_text: String::new(),
                        new_text: "extra\n".into(),
                        new_start_row: 40,
                    },
                    DiffSnippet {
                        old_text: "before\n".into(),
                        new_text: "after\n".into(),
                        new_start_row: 1000,
                    },
                ],
                (2, 1),
                true,
                languages,
            )
        });
        let multibuffer = diff.update(cx, |diff, cx| diff.multibuffer(cx));
        cx.run_until_parked();
        multibuffer.read_with(cx, |buffer, cx| {
            let snapshot = buffer.snapshot(cx);
            let hunk = snapshot.diff_hunks().last().expect("second snippet");
            let base = snapshot.diff_for_buffer_id(hunk.buffer_id).expect("diff").base_text();
            assert_eq!(snapshot.source_row(hunk.buffer_id, 0), 1000);
            assert_eq!(snapshot.source_row(base.remote_id(), 0), 999);
            assert!(snapshot.widest_line_number() >= 1001);
        });
    }

    #[gpui::test]
    async fn test_discard_partial_edit_resolves_deferred_diff(cx: &mut TestAppContext) {
        let languages =
            cx.update(|cx| Arc::new(LanguageRegistry::test(cx.background_executor().clone())));
        let diff = cx.new(|_| {
            Diff::finalized(
                "test.rs".into(),
                Some("before".into()),
                "after".into(),
                languages,
            )
        });

        assert!(
            diff.read_with(cx, |diff, cx| diff.has_changes(cx)),
            "deferred diff should report changes without resolution"
        );

        diff.update(cx, |diff, cx| diff.discard_partial_edit(cx));

        assert_eq!(
            diff.update(cx, |diff, cx| diff.buffer(cx).read(cx).text()),
            "before"
        );
        assert!(
            !diff.read_with(cx, |diff, cx| diff.has_changes(cx)),
            "discarding should clear has_changes before the async build completes"
        );
        cx.run_until_parked();
        assert!(!diff.read_with(cx, |diff, cx| diff.has_changes(cx)));
        assert_eq!(
            diff.read_with(cx, |diff, cx| diff.to_markdown(cx)),
            "Diff: test.rs\n```\n\n```\n"
        );
    }
}
