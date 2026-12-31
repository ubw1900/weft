use crate::DEFAULT_THREAD_TITLE;
use crate::SendImmediately;
use crate::{
    completion_provider::{
        AgentContextSelection, AvailableCommand, AvailableSkill, ConfirmCallback,
        PromptCompletionProvider, PromptCompletionProviderDelegate, PromptContextType,
        SlashCommandCompletion,
    },
    mention_set::{LoadingContext, Mention, MentionImage, MentionSet, insert_crease_for_mention},
};
use acp_thread::{AgentDescriptionFormat, MentionUri};
use agent::ThreadStore;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow};
use base64::Engine as _;
use editor::{
    Addon, AnchorRangeExt, ContextMenuOptions, Editor, EditorElement, EditorEvent, EditorMode,
    EditorStyle, Inlay, MultiBuffer, MultiBufferOffset, MultiBufferSnapshot, ToOffset,
    actions::{Copy, Cut, Paste},
    display_map::{CreaseId, CreaseMetadata, CreaseSnapshot},
    scroll::Autoscroll,
};
use futures::{FutureExt as _, future::join_all};
use gpui::{
    AppContext, ClipboardEntry, ClipboardItem, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle,
    Focusable, Image, ImageFormat, KeyContext, ObjectFit, SharedString, StyledImage, Subscription,
    Task, TaskExt, TextStyle, WeakEntity,
};
use language::{Buffer, language_settings::InlayHintKind};
use parking_lot::RwLock;
use project::AgentId;
use project::lsp_store::CompletionDocumentation;
use project::{
    CompletionIntent, InlayHint, InlayHintLabel, InlayId, Project, ProjectPath, Worktree,
};
use rope::Point;
use settings::Settings;
use std::{cmp::min, fmt::Write, ops::Range, rc::Rc, sync::Arc};
use text::LineEnding;
use theme_settings::ThemeSettings;
use ui::{ContextMenu, Tooltip, prelude::*, right_click_menu};
use util::paths::PathStyle;
use util::{ResultExt, debug_panic};
use workspace::{ModalView, Workspace};
use zed_actions::agent::{Chat, PasteRaw};

#[derive(Default)]
pub struct SessionCapabilities {
    description_format: AgentDescriptionFormat,
    prompt_capabilities: acp_v2::PromptCapabilities,
    available_commands: Vec<acp_v2::AvailableCommand>,
    available_skills: Vec<AvailableSkill>,
}

impl SessionCapabilities {
    pub fn new(
        description_format: AgentDescriptionFormat,
        prompt_capabilities: acp_v2::PromptCapabilities,
        available_commands: Vec<acp_v2::AvailableCommand>,
        available_skills: Vec<AvailableSkill>,
    ) -> Self {
        Self {
            description_format,
            prompt_capabilities,
            available_commands: slash_commands(available_commands),
            available_skills,
        }
    }

    pub fn from_acp_commands(
        prompt_capabilities: acp_v2::PromptCapabilities,
        available_commands: Vec<acp_v2::AvailableCommand>,
    ) -> Self {
        Self::new(
            AgentDescriptionFormat::PlainText,
            prompt_capabilities,
            available_commands,
            Vec::new(),
        )
    }

    pub fn prompt_capabilities(&self) -> &acp_v2::PromptCapabilities {
        &self.prompt_capabilities
    }

    pub fn supports_images(&self) -> bool {
        self.prompt_capabilities.image.is_some()
    }

    pub fn supports_embedded_context(&self) -> bool {
        self.prompt_capabilities.embedded_context.is_some()
    }

    pub fn available_commands(&self) -> &[acp_v2::AvailableCommand] {
        &self.available_commands
    }

    pub fn available_skills(&self) -> &[AvailableSkill] {
        &self.available_skills
    }

    pub fn has_slash_completions(&self) -> bool {
        !self.available_commands.is_empty() || !self.available_skills.is_empty()
    }

    fn supported_modes(&self, has_thread_store: bool) -> Vec<PromptContextType> {
        let mut supported = vec![PromptContextType::File, PromptContextType::Symbol];
        if self.supports_embedded_context() {
            if has_thread_store {
                supported.push(PromptContextType::Thread);
            }
            supported.extend(&[
                PromptContextType::Diagnostics,
                PromptContextType::Fetch,
                PromptContextType::Skill,
                PromptContextType::BranchDiff,
            ]);
        }
        supported
    }

    pub fn completion_commands(&self) -> Vec<AvailableCommand> {
        self.available_commands
            .iter()
            .map(|command| AvailableCommand {
                name: command.name().to_owned().into(),
                documentation: match self.description_format {
                    AgentDescriptionFormat::PlainText => {
                        CompletionDocumentation::MultiLinePlainText(command.description().into())
                    }
                    AgentDescriptionFormat::Markdown => {
                        CompletionDocumentation::NonInteractiveMarkdown(
                            command.description().into(),
                        )
                    }
                },
                requires_argument: matches!(
                    command_input(command),
                    Some(acp_v2::AvailableCommandInput::Text(_))
                ),
                source: None,
                category: acp_thread::command_category_from_meta(command.meta()),
            })
            .collect()
    }

    pub fn completion_skills(&self) -> Vec<AvailableSkill> {
        self.available_skills.clone()
    }

    pub fn set_prompt_capabilities(&mut self, prompt_capabilities: acp_v2::PromptCapabilities) {
        self.prompt_capabilities = prompt_capabilities;
    }

    pub fn set_available_commands(&mut self, available_commands: Vec<acp_v2::AvailableCommand>) {
        self.available_commands = slash_commands(available_commands);
    }

    pub fn set_available_skills(&mut self, available_skills: Vec<AvailableSkill>) {
        self.available_skills = available_skills;
    }
}

pub type SharedSessionCapabilities = Arc<RwLock<SessionCapabilities>>;

struct MessageEditorCompletionDelegate {
    session_capabilities: SharedSessionCapabilities,
    has_thread_store: bool,
    message_editor: WeakEntity<MessageEditor>,
}

impl PromptCompletionProviderDelegate for MessageEditorCompletionDelegate {
    fn supports_images(&self, _cx: &App) -> bool {
        self.session_capabilities.read().supports_images()
    }

    fn supported_modes(&self, _cx: &App) -> Vec<PromptContextType> {
        self.session_capabilities
            .read()
            .supported_modes(self.has_thread_store)
    }

    fn image_picker(&self, cx: &App) -> Option<ConfirmCallback> {
        if !self.supports_images(cx) {
            return None;
        }
        let message_editor = self.message_editor.clone();
        Some(Arc::new(move |_, window, cx| {
            let message_editor = message_editor.clone();
            window.defer(cx, move |window, cx| {
                if let Some(message_editor) = message_editor.upgrade() {
                    message_editor.update(cx, |editor, cx| {
                        editor.add_images_from_picker(window, cx);
                    });
                }
            });
            false
        }))
    }

    fn available_commands(&self, _cx: &App) -> Vec<AvailableCommand> {
        self.session_capabilities.read().completion_commands()
    }

    fn available_skills(&self, _cx: &App) -> Vec<AvailableSkill> {
        self.session_capabilities.read().completion_skills()
    }

    fn slash_autocomplete_invoked(&self, cx: &mut App) {
        // This may be called synchronously from inside a `MessageEditor`
        // update (e.g. when pasting a slash command triggers completions),
        // so we defer the emit to avoid a reentrant update panic.
        let Some(editor) = self.message_editor.upgrade() else {
            return;
        };
        cx.defer(move |cx| {
            editor.update(cx, |_editor, cx| {
                cx.emit(MessageEditorEvent::SlashAutocompleteOpened);
            });
        });
    }

    fn confirm_command(&self, cx: &mut App) {
        let _ = self.message_editor.update(cx, |this, cx| this.send(cx));
    }
}

pub struct MessageEditor {
    mention_set: Entity<MentionSet>,
    editor: Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    session_capabilities: SharedSessionCapabilities,
    agent_id: AgentId,
    thread_store: Option<Entity<ThreadStore>>,
    _subscriptions: Vec<Subscription>,
    _parse_slash_command_task: Task<()>,
}

pub(crate) enum PromptPreviewPart {
    Text(String),
    Mention(CreaseMetadata),
}

#[derive(Clone, Debug)]
pub enum InputAttempt {
    Text(Arc<str>),
    Paste(ClipboardItem),
}

#[derive(Clone, Debug)]
pub enum MessageEditorEvent {
    Send,
    SendImmediately,
    Cancel,
    Focus,
    LostFocus,
    Edited,
    /// Emitted when the user opens slash-command autocomplete in this
    /// editor. Used by `ThreadView` to fire the global-skills scan
    /// trigger; see `NativeAgent::ensure_skills_scan_started`.
    SlashAutocompleteOpened,
    InputAttempted {
        attempt: InputAttempt,
        cursor_offset: usize,
    },
}

impl EventEmitter<MessageEditorEvent> for MessageEditor {}

/// Each command type defines how its entries are invoked, and only `command` entries are
/// invoked as `/name`. ACP forbids showing any other type as a slash command, including
/// types Zed doesn't know. `AcpThread` keeps the complete list.
fn slash_commands(commands: Vec<acp_v2::AvailableCommand>) -> Vec<acp_v2::AvailableCommand> {
    commands
        .into_iter()
        .filter(|command| matches!(command, acp_v2::AvailableCommand::Command(_)))
        .collect()
}

fn command_input(command: &acp_v2::AvailableCommand) -> Option<&acp_v2::AvailableCommandInput> {
    match command {
        acp_v2::AvailableCommand::Command(command) => command.input.as_ref(),
        _ => None,
    }
}

const COMMAND_HINT_INLAY_ID: InlayId = InlayId::Hint(0);

fn insert_mention_for_project_path(
    project_path: &ProjectPath,
    editor: &Entity<Editor>,
    mention_set: &Entity<MentionSet>,
    project: &Entity<Project>,
    workspace: &Entity<Workspace>,
    supports_images: bool,
    window: &mut Window,
    cx: &mut App,
) -> Option<Task<()>> {
    let (file_name, mention_uri) = {
        let project = project.read(cx);
        let path_style = project.path_style(cx);
        let entry = project.entry_for_path(project_path, cx)?;
        let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
        let abs_path = worktree.read(cx).absolutize(&project_path.path);
        let (file_name, _) = crate::completion_provider::extract_file_name_and_directory(
            &project_path.path,
            worktree.read(cx).root_name(),
            path_style,
        );
        let mention_uri = if entry.is_dir() {
            MentionUri::Directory { abs_path }
        } else {
            MentionUri::File { abs_path }
        };
        (file_name, mention_uri)
    };

    let mention_text = mention_uri.as_link().to_string();
    let content_len = mention_text.len();

    let text_anchor = editor.update(cx, |editor, cx| {
        let buffer = editor.buffer().read(cx);
        let snapshot = buffer.snapshot(cx);
        let buffer_snapshot = snapshot.as_singleton()?;
        let text_anchor = snapshot
            .anchor_to_buffer_anchor(editor.selections.newest_anchor().start)?
            .0
            .bias_left(&buffer_snapshot);

        editor.insert(&mention_text, window, cx);
        editor.insert(" ", window, cx);

        Some(text_anchor)
    })?;

    Some(mention_set.update(cx, |mention_set, cx| {
        mention_set.confirm_mention_completion(
            file_name,
            text_anchor,
            content_len,
            mention_uri,
            supports_images,
            editor.clone(),
            workspace,
            window,
            cx,
        )
    }))
}

enum ResolvedPastedContextItem {
    Image(gpui::Image, gpui::SharedString),
    ProjectPath(ProjectPath),
}

async fn resolve_pasted_context_items(
    project: Entity<Project>,
    project_is_local: bool,
    supports_images: bool,
    entries: Vec<ClipboardEntry>,
    cx: &mut gpui::AsyncWindowContext,
) -> (Vec<ResolvedPastedContextItem>, Vec<Entity<Worktree>>) {
    let mut items = Vec::new();
    let mut added_worktrees = Vec::new();
    let default_image_name: SharedString = "图片".into();
    // A bitmap and image files in the clipboard are usually the same image (e.g. a
    // screenshot saved to a temporary file), so skip image files when there's a bitmap.
    let has_clipboard_image = entries
        .iter()
        .any(|entry| matches!(entry, ClipboardEntry::Image(_)));

    for entry in entries {
        match entry {
            ClipboardEntry::String(_) => {}
            ClipboardEntry::Image(image) => {
                if supports_images {
                    items.push(ResolvedPastedContextItem::Image(
                        image,
                        default_image_name.clone(),
                    ));
                }
            }
            ClipboardEntry::ExternalPaths(paths) => {
                for path in paths.paths().iter() {
                    if let Some((image, name)) = cx
                        .background_spawn({
                            let path = path.clone();
                            let default_image_name = default_image_name.clone();
                            async move {
                                crate::mention_set::load_external_image_from_path(
                                    &path,
                                    &default_image_name,
                                )
                            }
                        })
                        .await
                    {
                        if supports_images && !has_clipboard_image {
                            items.push(ResolvedPastedContextItem::Image(image, name));
                        }
                        continue;
                    }

                    if !project_is_local {
                        continue;
                    }

                    let path = path.clone();
                    let Ok(resolve_task) = cx.update({
                        let project = project.clone();
                        move |_, cx| Workspace::project_path_for_path(project, &path, false, cx)
                    }) else {
                        continue;
                    };

                    if let Some((worktree, project_path)) = resolve_task.await.log_err() {
                        added_worktrees.push(worktree);
                        items.push(ResolvedPastedContextItem::ProjectPath(project_path));
                    }
                }
            }
        }
    }

    (items, added_worktrees)
}

fn insert_project_path_as_context(
    project_path: ProjectPath,
    editor: Entity<Editor>,
    mention_set: Entity<MentionSet>,
    workspace: WeakEntity<Workspace>,
    supports_images: bool,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<Task<()>> {
    let workspace = workspace.upgrade()?;

    cx.update(move |window, cx| {
        let project = workspace.read(cx).project().clone();
        insert_mention_for_project_path(
            &project_path,
            &editor,
            &mention_set,
            &project,
            &workspace,
            supports_images,
            window,
            cx,
        )
    })
    .ok()
    .flatten()
}

async fn insert_resolved_pasted_context_items(
    items: Vec<ResolvedPastedContextItem>,
    added_worktrees: Vec<Entity<Worktree>>,
    editor: Entity<Editor>,
    mention_set: Entity<MentionSet>,
    workspace: WeakEntity<Workspace>,
    supports_images: bool,
    cx: &mut gpui::AsyncWindowContext,
) {
    let mut path_mention_tasks = Vec::new();

    for item in items {
        match item {
            ResolvedPastedContextItem::Image(image, name) => {
                crate::mention_set::insert_images_as_context(
                    vec![(image, name)],
                    editor.clone(),
                    mention_set.clone(),
                    workspace.clone(),
                    cx,
                )
                .await;
            }
            ResolvedPastedContextItem::ProjectPath(project_path) => {
                if let Some(task) = insert_project_path_as_context(
                    project_path,
                    editor.clone(),
                    mention_set.clone(),
                    workspace.clone(),
                    supports_images,
                    cx,
                ) {
                    path_mention_tasks.push(task);
                }
            }
        }
    }

    join_all(path_mention_tasks).await;
    drop(added_worktrees);
}

impl MessageEditor {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: WeakEntity<Project>,
        thread_store: Option<Entity<ThreadStore>>,
        session_capabilities: SharedSessionCapabilities,
        agent_id: AgentId,
        placeholder: &str,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language_registry = project
            .upgrade()
            .map(|project| project.read(cx).languages().clone());

        let editor = cx.new(|cx| {
            let buffer = cx.new(|cx| {
                let buffer = Buffer::local("", cx);
                if let Some(language_registry) = language_registry.as_ref() {
                    buffer.set_language_registry(language_registry.clone());
                }
                buffer
            });
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));

            let mut editor = Editor::new(mode, buffer, None, window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_completions_on_input(Some(true));
            editor.set_soft_wrap();
            editor.disable_mouse_wheel_zoom();
            editor.set_use_modal_editing(true);
            editor.set_context_menu_options(ContextMenuOptions {
                min_entries_visible: 12,
                max_entries_visible: 12,
                placement: None,
            });
            editor.register_addon(MessageEditorAddon::new());

            editor.set_custom_context_menu(|editor, _point, window, cx| {
                let has_selection = editor.has_non_empty_selection(&editor.display_snapshot(cx));

                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    menu.action("剪切", Box::new(editor::actions::Cut))
                        .action_disabled_when(
                            !has_selection,
                            "复制",
                            Box::new(editor::actions::Copy),
                        )
                        .action("粘贴", Box::new(editor::actions::Paste))
                        .action("粘贴为纯文本", Box::new(PasteRaw))
                }))
            });

            editor
        });
        let mention_set = cx.new(|_cx| {
            MentionSet::new(project, thread_store.clone()).with_image_attachments()
        });
        let completion_provider = Rc::new(PromptCompletionProvider::new(
            MessageEditorCompletionDelegate {
                session_capabilities: session_capabilities.clone(),
                has_thread_store: thread_store.is_some(),
                message_editor: cx.weak_entity(),
            },
            editor.downgrade(),
            mention_set.clone(),
            workspace.clone(),
        ));
        editor.update(cx, |editor, _cx| {
            editor.set_completion_provider(Some(completion_provider.clone()))
        });

        cx.on_focus_in(&editor.focus_handle(cx), window, |_, _, cx| {
            cx.emit(MessageEditorEvent::Focus)
        })
        .detach();
        cx.on_focus_out(&editor.focus_handle(cx), window, |_, _, _, cx| {
            cx.emit(MessageEditorEvent::LostFocus)
        })
        .detach();

        let mut has_hint = false;
        let mut subscriptions = Vec::new();

        // Re-render the image attachment row when image mentions change.
        subscriptions.push(cx.observe(&mention_set, |_, _, cx| cx.notify()));

        subscriptions.push(cx.subscribe_in(&editor, window, {
            move |this, editor, event, window, cx| {
                let input_attempted_text = match event {
                    EditorEvent::InputHandled { text, .. } => Some(text),
                    EditorEvent::InputIgnored { text } => Some(text),
                    _ => None,
                };
                if let Some(text) = input_attempted_text
                    && editor.read(cx).read_only(cx)
                    && !text.is_empty()
                {
                    let editor = editor.read(cx);
                    let cursor_anchor = editor.selections.newest_anchor().head();
                    let cursor_offset = cursor_anchor
                        .to_offset(&editor.buffer().read(cx).snapshot(cx))
                        .0;
                    cx.emit(MessageEditorEvent::InputAttempted {
                        attempt: InputAttempt::Text(text.clone()),
                        cursor_offset,
                    });
                }

                if let EditorEvent::Edited { .. } = event
                    && !editor.read(cx).read_only(cx)
                {
                    cx.emit(MessageEditorEvent::Edited);
                    editor.update(cx, |editor, cx| {
                        let snapshot = editor.snapshot(window, cx);
                        this.mention_set
                            .update(cx, |mention_set, cx| mention_set.remove_invalid(&snapshot, cx));

                        let new_hints = this
                            .command_hint(snapshot.buffer())
                            .into_iter()
                            .collect::<Vec<_>>();
                        let has_new_hint = !new_hints.is_empty();
                        editor.splice_inlays(
                            if has_hint {
                                &[COMMAND_HINT_INLAY_ID]
                            } else {
                                &[]
                            },
                            new_hints,
                            cx,
                        );
                        has_hint = has_new_hint;
                    });
                    cx.notify();
                }
            }
        }));

        if let Some(language_registry) = language_registry {
            let editor = editor.clone();
            cx.spawn(async move |_, cx| {
                let markdown = language_registry.language_for_name("Markdown").await?;
                editor.update(cx, |editor, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_language(Some(markdown), cx);
                        });
                    }
                });
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        }

        Self {
            editor,
            mention_set,
            workspace,
            session_capabilities,
            agent_id,
            thread_store,
            _subscriptions: subscriptions,
            _parse_slash_command_task: Task::ready(()),
        }
    }

    pub fn set_session_capabilities(
        &mut self,
        session_capabilities: SharedSessionCapabilities,
        _cx: &mut Context<Self>,
    ) {
        self.session_capabilities = session_capabilities;
    }

    fn command_hint(&self, snapshot: &MultiBufferSnapshot) -> Option<Inlay> {
        let session_capabilities = self.session_capabilities.read();
        let available_commands = session_capabilities.available_commands();
        if available_commands.is_empty() {
            return None;
        }

        let parsed_command = SlashCommandCompletion::try_parse(&snapshot.text(), 0)?;
        if parsed_command.argument.is_some() {
            return None;
        }

        let command_name = parsed_command.command?;
        let available_command = available_commands
            .iter()
            .find(|available_command| available_command.name() == command_name)?;

        let acp_v2::AvailableCommandInput::Text(input) = command_input(available_command)? else {
            return None;
        };
        let mut hint = input.hint.clone();

        let mut hint_pos = MultiBufferOffset(parsed_command.source_range.end) + 1usize;
        if hint_pos > snapshot.len() {
            hint_pos = snapshot.len();
            hint.insert(0, ' ');
        }

        let hint_pos = snapshot.anchor_after(hint_pos);

        Some(Inlay::hint(
            COMMAND_HINT_INLAY_ID,
            hint_pos,
            &InlayHint {
                position: snapshot.anchor_to_buffer_anchor(hint_pos)?.0,
                label: InlayHintLabel::String(hint),
                kind: Some(InlayHintKind::Parameter),
                padding_left: false,
                padding_right: false,
                tooltip: None,
                text_edits: None,
                resolve_state: project::ResolveState::Resolved,
            },
        ))
    }

    pub fn insert_thread_summary(
        &mut self,
        session_id: acp_v2::SessionId,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.thread_store.is_none() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let thread_title = title
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| SharedString::new_static(DEFAULT_THREAD_TITLE));
        let uri = MentionUri::Thread {
            id: session_id,
            name: thread_title.to_string(),
        };
        let content = format!("{}\n", uri.as_link());

        let content_len = content.len() - 1;

        let start = self.editor.update(cx, |editor, cx| {
            editor.set_text(content, window, cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            snapshot
                .anchor_to_buffer_anchor(snapshot.anchor_before(Point::zero()))
                .unwrap()
                .0
        });

        let supports_images = self.session_capabilities.read().supports_images();

        self.mention_set
            .update(cx, |mention_set, cx| {
                mention_set.confirm_mention_completion(
                    thread_title,
                    start,
                    content_len,
                    uri,
                    supports_images,
                    self.editor.clone(),
                    &workspace,
                    window,
                    cx,
                )
            })
            .detach();
    }

    pub(crate) fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.mention_set.read(cx).is_empty()
            && self
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .read(cx)
                .chars_at(MultiBufferOffset(0))
                .all(char::is_whitespace)
    }

    pub(crate) fn prompt_preview(&self, max_chars: usize, cx: &App) -> Vec<PromptPreviewPart> {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx).read(cx);
        let crease_snapshot = editor.display_map.read(cx).crease_snapshot();
        let mentions = crease_snapshot.creases().filter_map(|(_, crease)| {
            let metadata = crease.metadata()?;
            let range = crease.range().to_offset(&buffer);
            (!range.is_empty()).then_some((range, Some(metadata)))
        });

        let mut parts = Vec::new();
        let mut text = String::new();
        let mut pending_space = false;
        let mut offset = MultiBufferOffset(0);
        let mut remaining = max_chars;
        for (range, mention) in mentions.chain(std::iter::once((buffer.len()..buffer.len(), None))) {
            if range.start < offset {
                continue;
            }
            for character in buffer
                .text_for_range(offset..range.start)
                .flat_map(str::chars)
                .take(remaining)
            {
                remaining -= 1;
                if character.is_whitespace() {
                    pending_space = !text.is_empty() || !parts.is_empty();
                } else {
                    if std::mem::take(&mut pending_space) {
                        text.push(' ');
                    }
                    text.push(character);
                }
            }
            if remaining == 0 {
                break;
            }
            if let Some(mention) = mention {
                if std::mem::take(&mut pending_space) {
                    text.push(' ');
                }
                if !text.is_empty() {
                    parts.push(PromptPreviewPart::Text(std::mem::take(&mut text)));
                }
                parts.push(PromptPreviewPart::Mention(mention.clone()));
                // A long encoded URL should not consume the preview's text budget.
                remaining -= 1;
            }
            offset = range.end;
        }
        if !text.is_empty() {
            parts.push(PromptPreviewPart::Text(text));
        }
        parts
    }

    pub(crate) fn mention_set(&self) -> &Entity<MentionSet> {
        &self.mention_set
    }

    fn validate_slash_commands(
        text: &str,
        available_commands: &[acp_v2::AvailableCommand],
        available_skills: &[AvailableSkill],
        agent_id: &AgentId,
    ) -> Result<()> {
        if let Some(parsed_command) = SlashCommandCompletion::try_parse(text, 0) {
            if parsed_command.source_range.start != 0 {
                return Ok(());
            }
            if let Some(command_name) = parsed_command.command {
                // Two acceptance paths:
                //
                // 1. Direct name match. Covers bare slash commands
                //    (`/help`), MCP prompts that were prefixed at the
                //    agent because of a server-name collision
                //    (`/github.create_pr`), and skills (whose bare name
                //    is registered for the unqualified `/<name>` form).
                //
                // 2. Trusted native skill scope qualifier `/<scope>:<name>`. The popup
                //    inserts this colon-separated form to disambiguate
                //    same-named skills, so the validator splits on the
                //    LAST `:` to recover scope + bare name. Skill
                //    names are restricted to `[a-z0-9-]+` (no colons),
                //    so the rightmost colon is always the scope/name
                //    boundary — this lets scope labels (e.g. worktree
                //    root names) themselves contain colons. The
                //    scope is allowed to be empty: `/:<name>` is the
                //    qualified form for a global skill (see
                //    `SkillSource::scope_prefix`). The validator then
                //    checks the `available_skills` slice for an entry
                //    whose `skill.name` matches the bare name and
                //    whose `skill.source` equals the typed scope
                //    (including empty for globals). Without this
                //    branch, every autocomplete pick of a same-named
                //    skill would be rejected as "不支持"
                //    before reaching the resolver.
                let direct_match = available_commands
                    .iter()
                    .any(|available_command| available_command.name() == command_name)
                    || available_skills
                        .iter()
                        .any(|skill| skill.name.as_ref() == command_name);
                let scope_match = !direct_match
                    && command_name.rsplit_once(':').is_some_and(|(scope, bare)| {
                        !bare.is_empty()
                            && available_skills.iter().any(|skill| {
                                skill.name.as_ref() == bare && skill.source.as_ref() == scope
                            })
                    });

                if !direct_match && !scope_match {
                    return Err(anyhow!(indoc::formatdoc!(
                        "/{command_name} 不是 {agent_id} 中可识别的命令。以 `/` 开头的消息会被当作命令处理。

                         若要发送普通消息，请在 `/` 前加一个空格。

                         {agent_id} 的可用命令:{commands}",
                        commands =
                            Self::format_available_commands(available_commands, available_skills),
                    )));
                }
            }
        }
        Ok(())
    }

    /// Render the available-commands list for error messages. Trusted native skills
    /// are shown in their qualified `/<scope>:<name>` form so users
    /// see the exact text the popup would insert — otherwise the
    /// listing would contain confusing duplicates like `/foo, /foo`
    /// when both a global and a project-local skill share a name.
    /// Globals carry an empty scope and so render as `/:<name>`.
    fn format_available_commands(
        commands: &[acp_v2::AvailableCommand],
        skills: &[AvailableSkill],
    ) -> String {
        if commands.is_empty() && skills.is_empty() {
            return "无".to_string();
        }
        skills
            .iter()
            .map(|skill| format!("/{}:{}", skill.source, skill.name))
            .chain(
                commands
                    .iter()
                    .map(|command| format!("/{}", command.name())),
            )
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn contents(
        &self,
        full_mention_content: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        self.contents_with_policy(full_mention_content, None, cx)
    }

    pub(crate) fn contents_with_policy(
        &self,
        full_mention_content: bool,
        policy: Option<agent::collaboration::FilePolicy>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        let text = self.editor.read(cx).text(cx);
        let (available_commands, available_skills) = {
            let session_capabilities = self.session_capabilities.read();
            (
                session_capabilities.available_commands().to_vec(),
                session_capabilities.available_skills().to_vec(),
            )
        };
        let agent_id = self.agent_id.clone();
        let build_task = self.build_content_blocks(full_mention_content, policy, cx);

        cx.spawn(async move |_, _cx| {
            Self::validate_slash_commands(
                &text,
                &available_commands,
                &available_skills,
                &agent_id,
            )?;
            build_task.await
        })
    }

    pub fn draft_contents(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<acp_v2::ContentBlock>>> {
        let build_task = self.build_content_blocks(false, None, cx);
        cx.spawn(async move |_, _cx| {
            let (blocks, _tracked_buffers) = build_task.await?;
            Ok(blocks)
        })
    }

    fn build_content_blocks(
        &self,
        full_mention_content: bool,
        policy: Option<agent::collaboration::FilePolicy>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        let snapshot = |editor: &Editor, cx: &App| {
            (
                editor.display_map.read(cx).crease_snapshot(),
                editor.buffer().read(cx).snapshot(cx),
                editor.text(cx),
            )
        };
        // The collaboration composer stays editable while attachment contents resolve.
        let frozen = policy.is_some().then(|| snapshot(self.editor.read(cx), cx));
        let contents = self
            .mention_set
            .update(cx, |store, cx| store.contents_with_policy(full_mention_content, policy, cx));
        let editor = self.editor.clone();
        let image_attachment_ids = self
            .mention_set
            .read(cx)
            .image_attachments()
            .into_iter()
            .map(|(crease_id, _)| crease_id)
            .collect::<Vec<_>>();
        let supports_embedded_context =
            self.session_capabilities.read().supports_embedded_context();

        cx.spawn(async move |_, cx| {
            let mut contents = contents.await?;
            let (crease_snapshot, buffer_snapshot, text) =
                frozen.unwrap_or_else(|| editor.read_with(cx, snapshot));
            Ok(build_chunks_from_creases(
                &text,
                &crease_snapshot,
                &buffer_snapshot,
                &image_attachment_ids,
                supports_embedded_context,
                |crease_id| {
                    contents
                        .remove(crease_id)
                        .map(|(uri, mention)| (uri, Some(mention)))
                },
            ))
        })
    }

    /// Snapshots the editor's current draft into a list of `ContentBlock`s
    /// without awaiting any pending mention resolution.
    pub fn draft_content_blocks_snapshot(&self, cx: &App) -> Vec<acp_v2::ContentBlock> {
        let editor = self.editor.read(cx);
        let crease_snapshot = editor.display_map.read(cx).crease_snapshot();
        let buffer_snapshot = editor.buffer().read(cx).snapshot(cx);
        let text = editor.text(cx);
        let mention_set = self.mention_set.read(cx);
        let image_attachment_ids = mention_set
            .image_attachments()
            .into_iter()
            .map(|(crease_id, _)| crease_id)
            .collect::<Vec<_>>();
        let supports_embedded_context =
            self.session_capabilities.read().supports_embedded_context();
        let (chunks, _tracked_buffers) = build_chunks_from_creases(
            &text,
            &crease_snapshot,
            &buffer_snapshot,
            &image_attachment_ids,
            supports_embedded_context,
            |crease_id| mention_set.resolved_mention_for_crease(crease_id),
        );
        chunks
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.clear(window, cx);
        });
        self.clear_mentions(cx);
    }

    fn clear_mentions(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.remove_creases(
                self.mention_set.update(cx, |mention_set, _cx| {
                    mention_set
                        .clear()
                        .map(|(crease_id, _)| crease_id)
                        .collect::<Vec<_>>()
                }),
                cx,
            )
        });
        cx.notify();
    }

    pub fn send(&mut self, cx: &mut Context<Self>) {
        if !self.is_empty(cx) {
            self.editor.update(cx, |editor, cx| {
                editor.clear_inlay_hints(cx);
            });
        }
        cx.emit(MessageEditorEvent::Send)
    }

    fn chat(&mut self, _: &Chat, _: &mut Window, cx: &mut Context<Self>) {
        self.send(cx);
    }

    fn send_immediately(&mut self, _: &SendImmediately, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_empty(cx) {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            editor.clear_inlay_hints(cx);
        });

        cx.emit(MessageEditorEvent::SendImmediately)
    }

    fn cancel(&mut self, _: &editor::actions::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(MessageEditorEvent::Cancel)
    }

    pub fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if self.editor.read(cx).read_only(cx) {
            let editor = self.editor.read(cx);
            let cursor_offset = editor
                .selections
                .newest_anchor()
                .head()
                .to_offset(&editor.buffer().read(cx).snapshot(cx))
                .0;
            cx.emit(MessageEditorEvent::InputAttempted {
                attempt: InputAttempt::Paste(clipboard),
                cursor_offset,
            });
            cx.stop_propagation();
            return;
        }

        cx.stop_propagation();
        self.paste_item(&clipboard, window, cx);
    }

    pub fn paste_item(
        &mut self,
        clipboard: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let editor_clipboard_selections =
            clipboard.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::String(text) => {
                    text.metadata_json::<Vec<editor::ClipboardSelection>>()
                }
                _ => None,
            });

        // Insert creases for pasted clipboard selections that:
        // 1. Contain exactly one selection
        // 2. Have an associated file path
        // 3. Span multiple lines (not single-line selections)
        // 4. Belong to a file that exists in the current project
        let should_insert_creases = util::maybe!({
            let selections = editor_clipboard_selections.as_ref()?;
            if selections.len() > 1 {
                return Some(false);
            }
            let selection = selections.first()?;
            let file_path = selection.file_path.as_ref()?;
            let line_range = selection.line_range.as_ref()?;

            if line_range.start() == line_range.end() {
                return Some(false);
            }

            Some(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .project_path_for_absolute_path(file_path, cx)
                    .is_some(),
            )
        })
        .unwrap_or(false);

        if should_insert_creases && let Some(selections) = editor_clipboard_selections {
            let snapshot = self.editor.read(cx).buffer().read(cx).snapshot(cx);
            let (insertion_target, _) = snapshot
                .anchor_to_buffer_anchor(self.editor.read(cx).selections.newest_anchor().start)
                .unwrap();

            let project = workspace.read(cx).project().clone();
            for selection in selections {
                if let (Some(file_path), Some(line_range)) =
                    (selection.file_path, selection.line_range)
                {
                    let crease_text =
                        acp_thread::selection_name(Some(file_path.as_ref()), &line_range);

                    let mention_uri = MentionUri::Selection {
                        abs_path: Some(file_path.clone()),
                        line_range: line_range.clone(),
                        column: None,
                    };

                    let mention_text = mention_uri.as_link().to_string();
                    let (text_anchor, content_len) = self.editor.update(cx, |editor, cx| {
                        let buffer = editor.buffer().read(cx);
                        let snapshot = buffer.snapshot(cx);
                        let buffer_snapshot = snapshot.as_singleton().unwrap();
                        let text_anchor = insertion_target.bias_left(&buffer_snapshot);

                        editor.insert(&mention_text, window, cx);
                        editor.insert(" ", window, cx);

                        (text_anchor, mention_text.len())
                    });

                    let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                        text_anchor,
                        content_len,
                        crease_text.into(),
                        mention_uri.icon_path(cx),
                        mention_uri.tooltip_text(),
                        Some(mention_uri.clone()),
                        Some(self.workspace.clone()),
                        None,
                        self.editor.clone(),
                        window,
                        cx,
                    ) else {
                        continue;
                    };
                    drop(tx);

                    let mention_task = cx
                        .spawn({
                            let project = project.clone();
                            async move |_, cx| {
                                let project_path = project
                                    .update(cx, |project, cx| {
                                        project.project_path_for_absolute_path(&file_path, cx)
                                    })
                                    .ok_or_else(|| {
                                        format!(
                                            "未找到粘贴所选内容 {file_path:?} 的项目路径"
                                        )
                                    })?;

                                let buffer = project
                                    .update(cx, |project, cx| project.open_buffer(project_path, cx))
                                    .await
                                    .map_err(|e| e.to_string())?;

                                Ok(buffer.update(cx, |buffer, cx| {
                                    let start =
                                        Point::new(*line_range.start(), 0).min(buffer.max_point());
                                    let end = Point::new(*line_range.end() + 1, 0)
                                        .min(buffer.max_point());
                                    let content = buffer.text_for_range(start..end).collect();
                                    Mention::Text {
                                        content,
                                        tracked_buffers: vec![cx.entity()],
                                    }
                                }))
                            }
                        })
                        .shared();

                    self.mention_set.update(cx, |mention_set, cx| {
                        mention_set.insert_mention(
                            crease_id,
                            mention_uri.clone(),
                            mention_task,
                            crease_entity,
                            cx,
                        )
                    });
                }
            }
            return;
        }
        // Handle text paste with potential markdown mention links before
        // clipboard context entries so markdown text still pastes as text.
        let clipboard_text = clipboard.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::String(text) => Some(text.text().to_string()),
            _ => None,
        });
        if let Some(clipboard_text) = clipboard_text.as_deref() {
            if clipboard_text.contains("[@") {
                let selections_before = self.editor.update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    editor
                        .selections
                        .disjoint_anchors()
                        .iter()
                        .map(|selection| {
                            (
                                selection.start.bias_left(&snapshot),
                                selection.end.bias_right(&snapshot),
                            )
                        })
                        .collect::<Vec<_>>()
                });

                self.editor.update(cx, |editor, cx| {
                    editor.insert(clipboard_text, window, cx);
                });

                let snapshot = self.editor.read(cx).buffer().read(cx).snapshot(cx);
                let path_style = workspace.read(cx).project().read(cx).path_style(cx);

                let mut all_mentions = Vec::new();
                for (start_anchor, end_anchor) in selections_before {
                    let start_offset = start_anchor.to_offset(&snapshot);
                    let end_offset = end_anchor.to_offset(&snapshot);

                    // Get the actual inserted text from the buffer (may differ due to auto-indent)
                    let inserted_text: String =
                        snapshot.text_for_range(start_offset..end_offset).collect();

                    let parsed_mentions = parse_mention_links(&inserted_text, path_style);
                    for (range, mention_uri) in parsed_mentions {
                        let mention_start_offset = MultiBufferOffset(start_offset.0 + range.start);
                        let anchor = snapshot.anchor_before(mention_start_offset);
                        let content_len = range.end - range.start;
                        all_mentions.push((anchor, content_len, mention_uri));
                    }
                }

                if !all_mentions.is_empty() {
                    let supports_images = self.session_capabilities.read().supports_images();
                    let http_client = workspace.read(cx).client().http_client();

                    for (anchor, content_len, mention_uri) in all_mentions {
                        let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                            snapshot.anchor_to_buffer_anchor(anchor).unwrap().0,
                            content_len,
                            mention_uri.name().into(),
                            mention_uri.icon_path(cx),
                            mention_uri.tooltip_text(),
                            Some(mention_uri.clone()),
                            Some(self.workspace.clone()),
                            None,
                            self.editor.clone(),
                            window,
                            cx,
                        ) else {
                            continue;
                        };

                        // Create the confirmation task based on the mention URI type.
                        // This properly loads file content, fetches URLs, etc.
                        let task = self.mention_set.update(cx, |mention_set, cx| {
                            mention_set.confirm_mention_for_uri(
                                mention_uri.clone(),
                                supports_images,
                                http_client.clone(),
                                cx,
                            )
                        });
                        let task = cx
                            .spawn(async move |_, _| task.await.map_err(|e| e.to_string()))
                            .shared();

                        self.mention_set.update(cx, |mention_set, cx| {
                            mention_set.insert_mention(
                                crease_id,
                                mention_uri.clone(),
                                task.clone(),
                                crease_entity,
                                cx,
                            )
                        });

                        // Drop the tx after inserting to signal the crease is ready
                        drop(tx);
                    }
                    return;
                }
            }
        }

        if self.handle_pasted_context(clipboard, window, cx) {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            editor.paste_item(clipboard, window, cx);
        });
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some((text, _)) = self.serialize_selection_with_mentions(false, cx) else {
            cx.propagate();
            return;
        };

        cx.stop_propagation();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let Some((text, ranges)) = self.serialize_selection_with_mentions(true, cx) else {
            cx.propagate();
            return;
        };

        cx.stop_propagation();
        self.editor.update(cx, |editor, cx| {
            editor.transact(window, cx, |editor, window, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges(ranges);
                });
                editor.insert("", window, cx);
            });
        });
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn paste_raw(&mut self, _: &PasteRaw, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        window.defer(cx, move |window, cx| {
            editor.update(cx, |editor, cx| editor.paste(&Paste, window, cx));
        });
    }

    fn handle_pasted_context(
        &mut self,
        clipboard: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(
            clipboard.entries().first(),
            Some(ClipboardEntry::String(_)) | None
        ) {
            return false;
        }

        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let project = workspace.read(cx).project().clone();
        let project_is_local = project.read(cx).is_local();
        let supports_images = self.session_capabilities.read().supports_images();
        if !project_is_local && !supports_images {
            return false;
        }
        let editor = self.editor.clone();
        let mention_set = self.mention_set.clone();
        let workspace = self.workspace.clone();
        let entries = clipboard.clone().into_entries().collect::<Vec<_>>();

        window
            .spawn(cx, async move |mut cx| {
                let (items, added_worktrees) = resolve_pasted_context_items(
                    project,
                    project_is_local,
                    supports_images,
                    entries,
                    &mut cx,
                )
                .await;
                insert_resolved_pasted_context_items(
                    items,
                    added_worktrees,
                    editor,
                    mention_set,
                    workspace,
                    supports_images,
                    &mut cx,
                )
                .await;
                Ok::<(), anyhow::Error>(())
            })
            .detach_and_log_err(cx);

        true
    }

    pub fn insert_dragged_files(
        &mut self,
        paths: Vec<project::ProjectPath>,
        added_worktrees: Vec<Entity<Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let supports_images = self.session_capabilities.read().supports_images();
        let mut tasks = Vec::new();
        for path in paths {
            if let Some(task) = insert_mention_for_project_path(
                &path,
                &self.editor,
                &self.mention_set,
                &project,
                &workspace,
                supports_images,
                window,
                cx,
            ) {
                tasks.push(task);
            }
        }
        cx.spawn(async move |_, _| {
            join_all(tasks).await;
            drop(added_worktrees);
        })
        .detach();
    }

    pub(crate) fn insert_selections(
        &mut self,
        selection: AgentContextSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.editor.read(cx);
        let editor_buffer = editor.buffer().read(cx);
        let Some(buffer) = editor_buffer.as_singleton() else {
            return;
        };
        let cursor_anchor = editor.selections.newest_anchor().head();
        let cursor_offset = cursor_anchor.to_offset(&editor_buffer.snapshot(cx));
        let anchor = buffer.update(cx, |buffer, _cx| {
            buffer.anchor_before(cursor_offset.0.min(buffer.len()))
        });
        let completion =
            PromptCompletionProvider::<MessageEditorCompletionDelegate>::completion_for_selection(
                anchor..anchor,
                self.editor.downgrade(),
                self.mention_set.downgrade(),
                self.workspace.clone(),
                selection,
            );

        self.editor.update(cx, |message_editor, cx| {
            message_editor.edit([(cursor_anchor..cursor_anchor, completion.new_text)], cx);
            message_editor.request_autoscroll(Autoscroll::fit(), cx);
        });
        if let Some(confirm) = completion.confirm {
            confirm(CompletionIntent::Complete, window, cx);
        }
    }

    fn add_images_from_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.session_capabilities.read().supports_images() {
            return;
        }

        let editor = self.editor.clone();
        let mention_set = self.mention_set.clone();
        let workspace = self.workspace.clone();

        let paths_receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择图片".into()),
        });

        window
            .spawn(cx, async move |cx| {
                let paths = match paths_receiver.await {
                    Ok(Ok(Some(paths))) => paths,
                    _ => return Ok::<(), anyhow::Error>(()),
                };

                let default_image_name: SharedString = "图片".into();
                let images = cx
                    .background_spawn(async move {
                        paths
                            .into_iter()
                            .filter_map(|path| {
                                crate::mention_set::load_external_image_from_path(
                                    &path,
                                    &default_image_name,
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;

                crate::mention_set::insert_images_as_context(
                    images,
                    editor,
                    mention_set,
                    workspace,
                    cx,
                )
                .await;
                Ok(())
            })
            .detach_and_log_err(cx);
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.editor.update(cx, |message_editor, cx| {
            message_editor.set_read_only(read_only);
            cx.notify()
        })
    }

    pub fn set_mode(&mut self, mode: EditorMode, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if *editor.mode() != mode {
                editor.set_mode(mode);
                cx.notify()
            }
        });
    }

    pub fn set_message(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // This also replaces read-only transcript content; input actions such as
        // Editor::clear intentionally cannot modify those buffers.
        self.editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.clear_mentions(cx);
        self.insert_message_blocks(message, false, window, cx);
    }

    pub fn set_source_message(
        &mut self,
        source_blocks: Vec<acp_v2::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source_blocks
            .iter()
            .all(acp_thread::content::can_convert_to_v1)
        {
            self.set_message(source_blocks, window, cx);
            return;
        }

        let mut visible = Vec::new();
        for block in source_blocks {
            if acp_thread::content::can_convert_to_v1(&block)
                || matches!(&block, acp_v2::ContentBlock::Text(_))
            {
                visible.push(block);
            }
        }
        visible.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "\n[不支持的消息内容 — 此消息无法编辑或重新发送]",
        )));
        self.set_message(visible, window, cx);
    }

    pub fn append_message(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        separator: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if message.is_empty() {
            return;
        }

        if let Some(separator) = separator
            && !separator.is_empty()
            && !self.is_empty(cx)
        {
            self.editor.update(cx, |editor, cx| {
                editor.insert(separator, window, cx);
            });
        }

        self.insert_message_blocks(message, true, window, cx);
    }

    fn insert_message_blocks(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        append_to_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let path_style = workspace.read(cx).project().read(cx).path_style(cx);
        let mut text = String::new();
        let mut mentions = Vec::new();
        let append_normalized = |text: &mut String, mut segment: String| {
            LineEnding::normalize(&mut segment);
            text.push_str(&segment);
        };

        for chunk in message {
            match chunk {
                acp_v2::ContentBlock::Text(text_content) => {
                    append_normalized(&mut text, text_content.text);
                }
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) => {
                    let Some(mention_uri) = MentionUri::parse(&resource.uri, path_style).log_err()
                    else {
                        continue;
                    };
                    let start = text.len();
                    append_normalized(&mut text, mention_uri.as_link().to_string());
                    let end = text.len();
                    mentions.push((
                        start..end,
                        mention_uri,
                        Mention::Text {
                            content: resource.text,
                            tracked_buffers: Vec::new(),
                        },
                    ));
                }
                acp_v2::ContentBlock::ResourceLink(resource) => {
                    if let Some(mention_uri) =
                        MentionUri::parse(&resource.uri, path_style).log_err()
                    {
                        let start = text.len();
                        append_normalized(&mut text, mention_uri.as_link().to_string());
                        let end = text.len();
                        mentions.push((start..end, mention_uri, Mention::Link));
                    }
                }
                acp_v2::ContentBlock::Image(acp_v2::ImageContent {
                    uri,
                    data,
                    mime_type,
                    ..
                }) => {
                    let mention_uri = if let Some(uri) = uri {
                        MentionUri::parse(&uri, path_style)
                    } else {
                        Ok(MentionUri::PastedImage {
                            name: "图片".to_string(),
                        })
                    };
                    let Some(mention_uri) = mention_uri.log_err() else {
                        continue;
                    };
                    let Some(format) = ImageFormat::from_mime_type(&mime_type.0) else {
                        log::error!("无法解析图片的 MIME 类型:{mime_type:?}");
                        continue;
                    };
                    let start = text.len();
                    append_normalized(&mut text, mention_uri.as_link().to_string());
                    let end = text.len();
                    mentions.push((
                        start..end,
                        mention_uri,
                        Mention::Image(MentionImage {
                            data: data.into(),
                            format,
                        }),
                    ));
                }
                _ => {}
            }
        }

        if text.is_empty() && mentions.is_empty() {
            return;
        }

        let insertion_start = if append_to_existing {
            self.editor.read(cx).text(cx).len()
        } else {
            0
        };

        let snapshot = if append_to_existing {
            self.editor.update(cx, |editor, cx| {
                editor.insert(&text, window, cx);
                editor.buffer().read(cx).snapshot(cx)
            })
        } else {
            self.editor.update(cx, |editor, cx| {
                editor.set_text(text, window, cx);
                editor.buffer().read(cx).snapshot(cx)
            })
        };

        for (range, mention_uri, mention) in mentions {
            let adjusted_start = insertion_start + range.start;
            let anchor = snapshot.anchor_before(MultiBufferOffset(adjusted_start));
            let image_preview = image_preview_task_for_mention(&mention);
            let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                snapshot.anchor_to_buffer_anchor(anchor).unwrap().0,
                range.end - range.start,
                mention_uri.name().into(),
                mention_uri.icon_path(cx),
                mention_uri.tooltip_text(),
                Some(mention_uri.clone()),
                Some(self.workspace.clone()),
                image_preview,
                self.editor.clone(),
                window,
                cx,
            ) else {
                continue;
            };
            drop(tx);

            self.mention_set.update(cx, |mention_set, cx| {
                mention_set.insert_mention(
                    crease_id,
                    mention_uri.clone(),
                    Task::ready(Ok(mention)).shared(),
                    crease_entity,
                    cx,
                )
            });
        }

        cx.notify();
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }

    pub fn set_cursor_offset(
        &mut self,
        offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let offset = snapshot.clip_offset(MultiBufferOffset(offset), text::Bias::Left);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([offset..offset]);
            });
        });
    }

    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            editor.insert(text, window, cx);
        });
    }

    pub fn set_placeholder_text(
        &mut self,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(placeholder, window, cx);
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.set_text(text, window, cx);
        });
    }

    fn serialize_selection_with_mentions(
        &self,
        expand_empty_to_line: bool,
        cx: &mut App,
    ) -> Option<(String, Vec<Range<MultiBufferOffset>>)> {
        if self.mention_set.read(cx).is_empty() {
            return None;
        }

        let display_snapshot = self
            .editor
            .update(cx, |editor, cx| editor.display_snapshot(cx));
        let editor = self.editor.read(cx);
        if !expand_empty_to_line && !editor.has_non_empty_selection(&display_snapshot) {
            return None;
        }

        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let mention_set = self.mention_set.read(cx);
        let mention_ranges = display_snapshot
            .crease_snapshot
            .crease_items_with_offsets(&snapshot)
            .into_iter()
            .filter_map(|(crease_id, range)| {
                mention_set.mention_uri_for_crease(&crease_id).map(|uri| {
                    (
                        range.start.to_offset(&snapshot),
                        range.end.to_offset(&snapshot),
                        uri,
                    )
                })
            })
            .collect::<Vec<_>>();

        let line_mode = editor.selections.line_mode();
        let max_point = snapshot.max_point();
        let point_selections = editor.selections.all::<Point>(&display_snapshot);

        let mut text = String::new();
        let mut ranges = Vec::with_capacity(point_selections.len());
        let mut has_mentions = false;
        let mut is_first = true;
        let mut prev_was_entire_line = false;

        for mut selection in point_selections {
            let is_entire_line = (selection.is_empty() && expand_empty_to_line) || line_mode;
            if is_entire_line {
                selection.start = Point::new(selection.start.row, 0);
                if !selection.is_empty() && selection.end.column == 0 {
                    selection.end = min(max_point, selection.end);
                } else {
                    selection.end = min(max_point, Point::new(selection.end.row + 1, 0));
                }
            }
            let range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);

            if is_first {
                is_first = false;
            } else if !prev_was_entire_line {
                text.push('\n');
            }
            prev_was_entire_line = is_entire_line;

            let mut cursor = range.start;
            for (start, end, uri) in mention_ranges
                .iter()
                .filter(|(start, end, _)| *start < range.end && range.start < *end)
            {
                if cursor < *start {
                    text.extend(snapshot.text_for_range(cursor..*start));
                }
                write!(text, "{}", uri.as_link()).unwrap();
                cursor = *end;
                has_mentions = true;
            }
            if cursor < range.end {
                text.extend(snapshot.text_for_range(cursor..range.end));
            }

            ranges.push(range);
        }

        has_mentions.then_some((text, ranges))
    }
}

impl Focusable for MessageEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl MessageEditor {
    fn render_image_attachment(
        &self,
        crease_id: CreaseId,
        loading_context: &Entity<LoadingContext>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let thumbnail = loading_context.read(cx).thumbnail();
        let entity_id = loading_context.entity_id();
        let group = SharedString::from(format!("image-attachment-{entity_id}"));

        let menu_image = thumbnail.clone();
        let attachment = div()
            .id(("image-attachment", entity_id))
            .group(group.clone())
            .relative()
            .flex_none()
            .size(px(32.))
            .child(
                // The thumbnail clips the image; the outer box doesn't, so the remove button can overhang the corner.
                div()
                    .id(("image-attachment-thumbnail", entity_id))
                    .size_full()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().element_background)
                    .overflow_hidden()
                    .map(|this| match thumbnail {
                        Some(image) => this
                            .cursor_pointer()
                            .on_click(cx.listener({
                                let image = image.clone();
                                move |this, _, window, cx| {
                                    this.preview_image_attachment(image.clone(), window, cx);
                                }
                            }))
                            .child(gpui::img(image).size_full().object_fit(ObjectFit::Cover)),
                        None => this.flex().items_center().justify_center().child(
                            Icon::new(IconName::Image)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        ),
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(-6.))
                    .right(px(-6.))
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().elevated_surface_background)
                    .visible_on_hover(group)
                    .child(
                        IconButton::new(("remove-image-attachment", entity_id), IconName::Close)
                            .size(ButtonSize::None)
                            .icon_size(IconSize::Small)
                            .style(ButtonStyle::Transparent)
                            .tooltip(Tooltip::text("移除图片"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_image_attachment(crease_id, cx);
                            })),
                    ),
            );

        right_click_menu::<ContextMenu>(("image-attachment-context-menu", entity_id))
            .trigger(move |_, _, _| attachment)
            .maybe_menu(move |window, cx| {
                let image = menu_image.clone()?;
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.entry("复制图片", None, move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_image(&image));
                    })
                }))
            })
            .into_any_element()
    }

    fn preview_image_attachment(
        &mut self,
        image: Arc<Image>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        preview_image_in_workspace(&self.workspace, image, window, cx);
    }

    fn remove_image_attachment(
        &mut self,
        crease_id: CreaseId,
        cx: &mut Context<Self>,
    ) {
        self.mention_set.update(cx, |mention_set, cx| {
            mention_set.remove_mention(&crease_id, cx);
        });
        cx.emit(MessageEditorEvent::Edited);
    }
}

pub(crate) fn preview_image_in_workspace(
    workspace: &WeakEntity<Workspace>,
    image: Arc<Image>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |_, cx| ImagePreviewModal {
            image,
            zoom: 1.0,
            focus_handle: cx.focus_handle(),
        });
    });
}

struct ImagePreviewModal {
    image: Arc<Image>,
    zoom: f32,
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for ImagePreviewModal {}

impl Focusable for ImagePreviewModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ImagePreviewModal {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Render for ImagePreviewModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let preview = self.image.clone().use_render_image(window, cx).map(|image| {
            let size = image.size(0).to_pixels(1.0);
            let fit = (viewport.width * 0.8 / size.width)
                .min(viewport.height * 0.8 / size.height)
                .min(1.0);
            let scale = fit * self.zoom;

            div().flex_none().p_1p5().elevation_3(cx).child(
                right_click_menu::<ContextMenu>("image-preview-context-menu")
                    .trigger(move |_, _, _| {
                        gpui::img(image)
                            .w(size.width * scale)
                            .h(size.height * scale)
                            .object_fit(ObjectFit::Contain)
                            .rounded_sm()
                    })
                    .menu({
                        let image = self.image.clone();
                        move |window, cx| {
                            let image = image.clone();
                            ContextMenu::build(window, cx, move |menu, _, _| {
                                menu.entry("复制图片", None, move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_image(&image));
                                })
                            })
                        }
                    }),
            )
        });

        // Anchor to the window instead of inheriting the modal layer's top offset.
        gpui::anchored().position(Default::default()).child(
            h_flex()
                .id("image-preview-modal")
                .key_context("ImagePreviewModal")
                .track_focus(&self.focus_handle)
                .flex_none()
                .w(viewport.width)
                .h(viewport.height)
                .justify_center()
                .overflow_hidden()
                .occlude()
                .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
                .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                    cx.stop_propagation();
                    let lines = event.delta.pixel_delta(px(20.)).y / px(20.);
                    if lines != 0.0 {
                        this.zoom = (this.zoom * 1.1_f32.powf(lines)).clamp(0.1, 20.0);
                        cx.notify();
                    }
                }))
                .children(preview),
        )
    }
}

impl Render for MessageEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let image_attachments = self.mention_set.read(cx).image_attachments();

        v_flex()
            .key_context("MessageEditor")
            .on_action(cx.listener(Self::chat))
            .on_action(cx.listener(Self::send_immediately))
            .on_action(cx.listener(Self::cancel))
            .capture_action(cx.listener(Self::copy))
            .capture_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste_raw))
            .capture_action(cx.listener(Self::paste))
            .flex_1()
            .min_h_0()
            .when(!image_attachments.is_empty(), |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .flex_wrap()
                        .gap_1p5()
                        .pb_2()
                        .children(image_attachments.into_iter().map(
                            |(crease_id, loading_context)| {
                                self.render_image_attachment(crease_id, &loading_context, cx)
                            },
                        )),
                )
            })
            .child(div().flex_1().min_h_0().child({
                let settings = ThemeSettings::get_global(cx);

                // Composer and sent prompts share the agent UI font so text keeps its size after sending.
                let text_style = TextStyle {
                    color: cx.theme().colors().text,
                    font_family: settings.agent_ui_font.family.clone(),
                    font_fallbacks: settings.agent_ui_font.fallbacks.clone(),
                    font_features: settings.agent_ui_font.features.clone(),
                    font_size: settings.agent_ui_font_size(cx).into(),
                    font_weight: settings.agent_ui_font.weight,
                    line_height: relative(1.5),
                    ..Default::default()
                };

                EditorElement::new(
                    &self.editor,
                    EditorStyle {
                        background: cx.theme().system().transparent,
                        local_player: cx.theme().players().local(),
                        text: text_style,
                        syntax: cx.theme().syntax().clone(),
                        inlay_hints_style: editor::make_inlay_hints_style(cx),
                        ..Default::default()
                    },
                )
            }))
    }
}

pub struct MessageEditorAddon {}

impl MessageEditorAddon {
    pub fn new() -> Self {
        Self {}
    }
}

impl Addon for MessageEditorAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn extend_key_context(&self, key_context: &mut KeyContext, cx: &App) {
        let settings = agent_settings::AgentSettings::get_global(cx);
        if settings.use_modifier_to_send {
            key_context.add("use_modifier_to_send");
        }
    }
}

/// Walks the editor's creases in order, interleaving plain-text chunks from
/// `text` with mention blocks produced from `resolve`.
fn build_chunks_from_creases(
    text: &str,
    crease_snapshot: &CreaseSnapshot,
    buffer_snapshot: &MultiBufferSnapshot,
    image_attachment_ids: &[CreaseId],
    supports_embedded_context: bool,
    mut resolve: impl FnMut(&CreaseId) -> Option<(MentionUri, Option<Mention>)>,
) -> (Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>) {
    let mut ix = text
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map_or(text.len(), |(i, _)| i);
    let mut chunks = Vec::new();
    let mut tracked_buffers = Vec::new();

    for crease_id in image_attachment_ids {
        if let Some((uri, mention)) = resolve(crease_id) {
            chunks.push(mention_to_content_block(
                &uri,
                mention.as_ref(),
                supports_embedded_context,
                &mut tracked_buffers,
            ));
        }
    }

    for (crease_id, crease) in crease_snapshot.creases() {
        let Some((uri, mention)) = resolve(&crease_id) else {
            continue;
        };
        let crease_range = crease.range().to_offset(buffer_snapshot);
        if crease_range.start.0 > ix {
            chunks.push(text[ix..crease_range.start.0].into());
        }
        chunks.push(mention_to_content_block(
            &uri,
            mention.as_ref(),
            supports_embedded_context,
            &mut tracked_buffers,
        ));
        ix = crease_range.end.0;
    }

    if ix < text.len() {
        let last_chunk = text[ix..].trim_end().to_owned();
        if !last_chunk.is_empty() {
            chunks.push(last_chunk.into());
        }
    }
    (chunks, tracked_buffers)
}

fn image_preview_task_for_mention(
    mention: &Mention,
) -> Option<futures::future::Shared<Task<Result<Arc<Image>, String>>>> {
    let Mention::Image(mention_image) = mention else {
        return None;
    };

    let bytes =
        match base64::engine::general_purpose::STANDARD.decode(mention_image.data.as_bytes()) {
            Ok(bytes) => bytes,
            Err(error) => {
                log::error!("无法解码图片提及:{error}");
                return None;
            }
        };

    Some(
        Task::ready(Ok::<Arc<Image>, String>(Arc::new(Image::from_bytes(
            mention_image.format,
            bytes,
        ))))
        .shared(),
    )
}

fn mention_to_content_block(
    uri: &MentionUri,
    mention: Option<&Mention>,
    supports_embedded_context: bool,
    tracked_buffers: &mut Vec<Entity<Buffer>>,
) -> acp_v2::ContentBlock {
    match mention {
        Some(Mention::Text {
            content,
            tracked_buffers: mention_tracked_buffers,
        }) => {
            tracked_buffers.extend(mention_tracked_buffers.iter().cloned());
            if supports_embedded_context {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(
                            content.clone(),
                            uri.to_uri().to_string(),
                        ),
                    ),
                ))
            } else {
                acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                    uri.name(),
                    uri.to_uri().to_string(),
                ))
            }
        }
        Some(Mention::Image(mention_image)) => acp_v2::ContentBlock::Image(
            acp_v2::ImageContent::new(mention_image.data.clone(), mention_image.format.mime_type())
                .uri(match uri {
                    MentionUri::File { .. } | MentionUri::PastedImage { .. } => {
                        Some(uri.to_uri().to_string())
                    }
                    other => {
                        debug_panic!("图片的提及 URI 意外:{:?}", other);
                        None
                    }
                }),
        ),
        _ => acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
            uri.name(),
            uri.to_uri().to_string(),
        )),
    }
}

/// Parses markdown mention links in the format `[@name](uri)` from text.
/// Returns a vector of (range, MentionUri) pairs where range is the byte range in the text.
fn parse_mention_links(text: &str, path_style: PathStyle) -> Vec<(Range<usize>, MentionUri)> {
    let mut mentions = Vec::new();
    let mut search_start = 0;

    while let Some(link_start) = text[search_start..].find("[@") {
        let absolute_start = search_start + link_start;

        // Find the matching closing bracket for the name, handling nested brackets.
        // Start at the '[' character so find_matching_bracket can track depth correctly.
        let Some(name_end) = find_matching_bracket(&text[absolute_start..], '[', ']') else {
            search_start = absolute_start + 2;
            continue;
        };
        let name_end = absolute_start + name_end;

        // Check for opening parenthesis immediately after
        if text.get(name_end + 1..name_end + 2) != Some("(") {
            search_start = name_end + 1;
            continue;
        }

        // Find the matching closing parenthesis for the URI, handling nested parens
        let uri_start = name_end + 2;
        let Some(uri_end_relative) = find_matching_bracket(&text[name_end + 1..], '(', ')') else {
            search_start = uri_start;
            continue;
        };
        let uri_end = name_end + 1 + uri_end_relative;
        let link_end = uri_end + 1;

        let uri_str = &text[uri_start..uri_end];

        // Try to parse the URI as a MentionUri
        if let Ok(mention_uri) = MentionUri::parse(uri_str, path_style) {
            mentions.push((absolute_start..link_end, mention_uri));
        }

        search_start = link_end;
    }

    mentions
}

/// Finds the position of the matching closing bracket, handling nested brackets.
/// The input `text` should start with the opening bracket.
/// Returns the index of the matching closing bracket relative to `text`.
fn find_matching_bracket(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (index, character) in text.char_indices() {
        if character == open {
            depth += 1;
        } else if character == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, path::Path, path::PathBuf, rc::Rc, sync::Arc};

    use acp_thread::{AgentDescriptionFormat, MentionUri};
    use agent::{ThreadStore, outline};
    use agent_client_protocol::v2::schema as acp_v2;
    use base64::Engine as _;
    use editor::{
        AnchorRangeExt as _, Editor, EditorMode, MultiBufferOffset, SelectionEffects,
        actions::{Cut, Paste},
    };

    use fs::FakeFs;
    use futures::{FutureExt as _, StreamExt as _};
    use gpui::{
        AppContext, ClipboardEntry, ClipboardItem, Entity, EventEmitter, ExternalPaths,
        FocusHandle, Focusable, Task, TestAppContext, VisualContext, VisualTestContext,
    };
    use language_model::LanguageModelRegistry;
    use lsp::{CompletionContext, CompletionTriggerKind};
    use parking_lot::RwLock;
    use project::{AgentId, CompletionIntent, Project, ProjectPath};
    use serde_json::{Value, json};

    use text::Point;
    use ui::{App, Context, IntoElement, Render, SharedString, Window};
    use util::{path, paths::PathStyle, rel_path::rel_path};
    use workspace::{AppState, Item, MultiWorkspace, Workspace};

    use crate::completion_provider::{AgentContextSelection, AvailableSkill, PromptContextType};
    use crate::{
        conversation_view::tests::init_test,
        mention_set::insert_crease_for_mention,
        message_editor::{
            Mention, MessageEditor, MessageEditorEvent, PromptPreviewPart, SessionCapabilities,
            parse_mention_links,
        },
    };

    #[test]
    fn test_session_capabilities_keep_commands_and_skills_separate() {
        let skill_file_path = PathBuf::from("/tmp/SKILL.md");
        let skill = AvailableSkill {
            name: "deploy".into(),
            description: "部署应用".into(),
            source: "".into(),
            skill_file_path: skill_file_path.clone(),
            warning: None,
        };
        let session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::PlainText,
            acp_v2::PromptCapabilities::default(),
            vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                "help", "Get help",
            ))],
            vec![skill],
        );

        assert_eq!(session_capabilities.completion_commands().len(), 1);
        let skills = session_capabilities.completion_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name.as_ref(), "deploy");
        assert_eq!(skills[0].skill_file_path, skill_file_path);
    }

    #[test]
    fn replaced_command_descriptions_keep_the_connections_format() {
        use project::lsp_store::CompletionDocumentation;

        for format in [
            AgentDescriptionFormat::PlainText,
            AgentDescriptionFormat::Markdown,
        ] {
            let mut capabilities =
                SessionCapabilities::new(format, Default::default(), vec![], vec![]);
            let source = "**Read** [docs](https://example.org)";
            capabilities.set_available_commands(vec![acp_v2::AvailableCommand::Command(
                acp_v2::Command::new("read", source),
            )]);
            let commands = capabilities.completion_commands();
            let [command] = commands.as_slice() else {
                panic!("one command")
            };
            match (format, &command.documentation) {
                (
                    AgentDescriptionFormat::Markdown,
                    CompletionDocumentation::NonInteractiveMarkdown(text),
                )
                | (
                    AgentDescriptionFormat::PlainText,
                    CompletionDocumentation::MultiLinePlainText(text),
                ) => assert_eq!(text, source),
                _ => panic!("incorrect completion documentation format"),
            }
        }
    }

    #[test]
    fn test_completion_commands_derive_category_from_meta() {
        let session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::PlainText,
            acp_v2::PromptCapabilities::default(),
            vec![
                acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("compact", "Built-in").meta(
                        acp_thread::meta_with_command_category(acp_thread::CommandCategory::Native),
                    ),
                ),
                acp_v2::AvailableCommand::Command(acp_v2::Command::new("deploy", "MCP").meta(
                    acp_thread::meta_with_command_category(acp_thread::CommandCategory::Mcp),
                )),
                // No category meta: this is how external ACP agents' commands
                // arrive, and they should group on their own.
                acp_v2::AvailableCommand::Command(acp_v2::Command::new("help", "External")),
            ],
            Vec::new(),
        );

        let commands = session_capabilities.completion_commands();
        let category = |name: &str| {
            commands
                .iter()
                .find(|command| command.name.as_ref() == name)
                .unwrap()
                .category
        };
        assert_eq!(
            category("compact"),
            Some(acp_thread::CommandCategory::Native)
        );
        assert_eq!(category("deploy"), Some(acp_thread::CommandCategory::Mcp));
        assert_eq!(category("help"), None);
    }

    #[test]
    fn test_only_command_entries_are_slash_commands() {
        let commands: Vec<acp_v2::AvailableCommand> = serde_json::from_value(json!([
            {"type": "command", "name": "help", "description": "Get help"},
            {"type": "_future_kind", "name": "future", "description": "Future command",
                "input": {"type": "text", "hint": "not a known input"}},
            {"type": "skill", "name": "pdf", "description": "Read PDFs"},
        ]))
        .expect("unknown command kinds parse");
        let mut session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::Markdown,
            acp_v2::PromptCapabilities::default(),
            commands.clone(),
            Vec::new(),
        );

        let [command] = session_capabilities
            .completion_commands()
            .try_into()
            .unwrap_or_else(|commands: Vec<_>| {
                panic!("expected one command, got {}", commands.len())
            });
        assert_eq!(command.name.as_ref(), "help");

        session_capabilities.set_available_commands(commands[1..].to_vec());
        assert!(session_capabilities.completion_commands().is_empty());
        assert!(!session_capabilities.has_slash_completions());
        MessageEditor::validate_slash_commands(
            "/future",
            session_capabilities.available_commands(),
            session_capabilities.available_skills(),
            &AgentId::from("Zed"),
        )
        .expect_err("other command kinds are not invoked as slash commands");
    }

    #[test]
    fn test_validate_slash_commands_accepts_scope_qualified_skill() {
        let agent_id = AgentId::from("Zed");
        let make_skill = |name: &str, source: &str| AvailableSkill {
            name: name.into(),
            description: "desc".into(),
            source: source.into(),
            skill_file_path: PathBuf::from(format!("/tmp/{source}-{name}/SKILL.md")),
            warning: None,
        };

        // Global skills carry an empty scope (so the popup inserts
        // `/:<name>`); project-local skills carry their worktree root
        // name. The empty-scope encoding means a worktree literally
        // named `global` no longer collides with the global source.
        let commands = vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
            "help", "Get help",
        ))];
        let skills = vec![make_skill("deploy", ""), make_skill("deploy", "zed")];
        let no_skills = Vec::new();

        // Bare name still works (current behavior — the resolver
        // applies project-overrides-global for unqualified commands).
        MessageEditor::validate_slash_commands("/deploy", &commands, &skills, &agent_id)
            .expect("当存在名为 `deploy` 的技能时,裸 /deploy 应通过验证");
        MessageEditor::validate_slash_commands("/zed:deploy", &commands, &no_skills, &agent_id)
            .expect_err("带作用域限定的技能应要求存在一流的可用技能");

        // Scope-qualified forms both validate, each pointing at the
        // matching source. `/:<name>` is the qualified form for a
        // global skill; `/<worktree>:<name>` is the qualified form
        // for a project-local skill.
        MessageEditor::validate_slash_commands("/:deploy", &commands, &skills, &agent_id)
            .expect("当存在名为 `deploy` 的全局技能时,/:deploy 应通过验证");
        MessageEditor::validate_slash_commands("/zed:deploy", &commands, &skills, &agent_id).expect(
            "当 `zed` 工作树中存在名为 `deploy` 的项目技能时,/zed:deploy 应通过验证",
        );

        // Hand-typed `/global:<name>` is NOT an alias for `/:<name>`.
        // It looks for a project-local skill from a worktree named
        // `global`, and fails when no such worktree skill exists.
        MessageEditor::validate_slash_commands("/global:deploy", &commands, &skills, &agent_id)
            .expect_err(
                "当没有名为 `global` 的工作树包含 `deploy` 技能时,/global:deploy 应失败",
            );

        // The `:` separator is what distinguishes a skill scope from
        // an MCP server prefix — the dotted form `/zed.deploy` is an
        // MCP-style lookup, which doesn't match here.
        MessageEditor::validate_slash_commands("/zed.deploy", &commands, &skills, &agent_id)
            .expect_err("/zed.deploy(点号形式)应被视为 MCP 风格前缀并失败");

        // Wrong scope is rejected so the resolver doesn't silently
        // fall through when the user meant a skill. `zed:help` looks
        // like a skill scope qualifier but no skill named `help`
        // exists in the `zed` worktree (it's an MCP command).
        let err =
            MessageEditor::validate_slash_commands("/zed:help", &commands, &skills, &agent_id)
                .expect_err(
                    "/zed:help 应失败 — `help` 是 MCP 命令,不是工作树技能",
                );
        let err_message = err.to_string();
        assert!(
            err_message.contains("/zed:help"),
            "错误信息应提及输入的命令:{err_message}"
        );
        // Error listing shows qualified forms for skills so users see
        // the exact text the popup would have inserted. Globals
        // render with an empty scope as `/:<name>`.
        assert!(
            err_message.contains("/:deploy"),
            "错误列表应显示限定的全局形式:{err_message}"
        );
        assert!(
            err_message.contains("/zed:deploy"),
            "错误列表应显示限定的工作树形式:{err_message}"
        );
        assert!(
            err_message.contains("/help"),
            "错误列表仍应显示裸 MCP 命令:{err_message}"
        );

        // Slashes that appear mid-text (paths, URLs, pasted logs)
        // should NOT be validated as commands.
        MessageEditor::validate_slash_commands(
            "check /docs for info",
            &commands,
            &skills,
            &agent_id,
        )
        .expect("文本中间的 /docs 不应被视为斜杠命令");

        MessageEditor::validate_slash_commands(
            "see /usr/local/bin/foo",
            &commands,
            &skills,
            &agent_id,
        )
        .expect("包含斜杠的文件路径不应触发验证");
    }

    #[test]
    fn test_parse_mention_links() {
        // Single file mention
        let text = "[@bundle-mac](file:///Users/test/zed/script/bundle-mac)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0, 0..text.len());
        assert!(matches!(mentions[0].1, MentionUri::File { .. }));

        // Multiple mentions
        let text = "Check [@file1](file:///path/to/file1) and [@file2](file:///path/to/file2)!";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 2);

        // Text without mentions
        let text = "Just some regular text without mentions";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Malformed mentions (should be skipped)
        let text = "[@incomplete](invalid://uri) and [@missing](";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Mixed content with valid mention
        let text = "Before [@valid](file:///path/to/file) after";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0.start, 7);

        // HTTP URL mention (Fetch)
        let text = "Check out [@docs](https://example.com/docs) for more info";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert!(matches!(mentions[0].1, MentionUri::Fetch { .. }));

        // Directory mention (trailing slash)
        let text = "[@src](file:///path/to/src/)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert!(matches!(mentions[0].1, MentionUri::Directory { .. }));

        // Multiple different mention types
        let text = "File [@f](file:///a) and URL [@u](https://b.com) and dir [@d](file:///c/)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 3);
        assert!(matches!(mentions[0].1, MentionUri::File { .. }));
        assert!(matches!(mentions[1].1, MentionUri::Fetch { .. }));
        assert!(matches!(mentions[2].1, MentionUri::Directory { .. }));

        // Adjacent mentions without separator
        let text = "[@a](file:///a)[@b](file:///b)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 2);

        // Regular markdown link (not a mention) should be ignored
        let text = "[regular link](https://example.com)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Incomplete mention link patterns
        let text = "[@name] without url and [@name( malformed";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Nested brackets in name portion
        let text = "[@name [with brackets]](file:///path/to/file)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0, 0..text.len());

        // Deeply nested brackets
        let text = "[@outer [inner [deep]]](file:///path)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);

        // Unbalanced brackets should fail gracefully
        let text = "[@unbalanced [bracket](file:///path)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Nested parentheses in URI (common in URLs with query params)
        let text = "[@wiki](https://en.wikipedia.org/wiki/Rust_(programming_language))";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        if let MentionUri::Fetch { url } = &mentions[0].1 {
            assert!(url.as_str().contains("Rust_(programming_language)"));
        } else {
            panic!("应为 Fetch URI");
        }
    }

    #[gpui::test]
    async fn test_at_mention_removal(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        cx.run_until_parked();

        let completions = editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello @file ", window, cx);
            let buffer = editor.buffer().read(cx).as_singleton().unwrap();
            let completion_provider = editor.completion_provider().unwrap();
            completion_provider.completions(
                &buffer,
                text::Anchor::max_for_buffer(buffer.read(cx).remote_id()),
                CompletionContext {
                    trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
                    trigger_character: Some("@".into()),
                },
                window,
                cx,
            )
        });
        let [_, completion]: [_; 2] = completions
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let range = snapshot
                .buffer_anchor_range_to_anchor_range(completion.replace_range)
                .unwrap();
            editor.edit([(range, completion.new_text)], cx);
            (completion.confirm.unwrap())(CompletionIntent::Complete, window, cx);
        });

        cx.run_until_parked();

        // Backspace over the inserted crease (and the following space).
        editor.update_in(cx, |editor, window, cx| {
            editor.backspace(&Default::default(), window, cx);
            editor.backspace(&Default::default(), window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        // We don't send a resource link for the deleted crease.
        pretty_assertions::assert_matches!(content.as_slice(), [acp_v2::ContentBlock::Text { .. }]);
    }

    #[gpui::test]
    async fn test_slash_command_validation(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/test",
            json!({
                ".weft": {
                    "tasks.json": r#"[{"label": "test", "command": "echo"}]"#
                },
                "src": {
                    "main.rs": "fn main() {}",
                },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/test".as_ref()], cx).await;
        let thread_store = None;
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![],
        )));

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_handle = workspace.downgrade();
        let message_editor = workspace.update_in(cx, |_, window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle.clone(),
                    project.downgrade(),
                    thread_store.clone(),
                    session_capabilities.clone(),
                    "Claude Agent".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        // Test that slash commands fail when no available_commands are set (empty list means no commands supported)
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/file test.txt", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        // Should fail because available_commands is empty (no commands supported)
        assert!(contents_result.is_err());
        let error_message = contents_result.unwrap_err().to_string();
        assert!(error_message.contains("不是 Claude Agent 中可识别的命令"));
        assert!(error_message.contains("Claude Agent 的可用命令:无"));

        // Now simulate Claude providing its list of available commands (which doesn't include file)
        session_capabilities.write().set_available_commands(vec![
            acp_v2::AvailableCommand::Command(acp_v2::Command::new("help", "Get help")),
        ]);

        // Test that unsupported slash commands trigger an error when we have a list of available commands
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/file test.txt", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        assert!(contents_result.is_err());
        let error_message = contents_result.unwrap_err().to_string();
        assert!(error_message.contains("不是 Claude Agent 中可识别的命令"));
        assert!(error_message.contains("/file"));
        assert!(error_message.contains("Claude Agent 的可用命令:/help"));

        // Test that supported commands work fine
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/help", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        // Should succeed because /help is in available_commands
        assert!(contents_result.is_ok());

        // Test that regular text works fine
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("你好,Claude!", window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content.len(), 1);
        if let acp_v2::ContentBlock::Text(text) = &content[0] {
            assert_eq!(text.text, "你好,Claude!");
        } else {
            panic!("应为 ContentBlock::Text");
        }

        // Test that @ mentions still work
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Check this @", window, cx);
        });

        // The @ mention functionality should not be affected
        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content.len(), 1);
        if let acp_v2::ContentBlock::Text(text) = &content[0] {
            assert_eq!(text.text, "Check this @");
        } else {
            panic!("应为 ContentBlock::Text");
        }
    }

    struct MessageEditorItem(Entity<MessageEditor>);

    impl Item for MessageEditorItem {
        type Event = ();

        fn include_in_nav_history() -> bool {
            false
        }

        fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
            "测试".into()
        }
    }

    impl EventEmitter<()> for MessageEditorItem {}

    impl Focusable for MessageEditorItem {
        fn focus_handle(&self, cx: &App) -> FocusHandle {
            self.0.read(cx).focus_handle(cx)
        }
    }

    impl Render for MessageEditorItem {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.0.clone().into_any_element()
        }
    }

    #[gpui::test]
    async fn test_completion_provider_commands(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = None;
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![
                acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                    "quick-math",
                    "2 + 2 = 4 - 1 = 3",
                )),
                acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("say-hello", "向你想要的人问好").input(
                        acp_v2::AvailableCommandInput::Text(acp_v2::TextCommandInput::new(
                            "<name>",
                        )),
                    ),
                ),
            ],
        )));

        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    session_capabilities.clone(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor.read(cx).editor().clone()
        });

        cx.simulate_input("/");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[
                    ("quick-math".into(), "2 + 2 = 4 - 1 = 3".into()),
                    ("say-hello".into(), "向你想要的人问好".into())
                ]
            );
            editor.set_text("", window, cx);
        });

        cx.simulate_input("/qui");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/qui");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[("quick-math".into(), "2 + 2 = 4 - 1 = 3".into())]
            );
            editor.set_text("", window, cx);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.display_text(cx), "/quick-math ");
            assert!(!editor.has_visible_completions_menu());
            editor.set_text("", window, cx);
        });

        cx.simulate_input("/say");

        editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.display_text(cx), "/say");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[("say-hello".into(), "向你想要的人问好".into())]
            );
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.text(cx), "/say-hello ");
            assert_eq!(editor.display_text(cx), "/say-hello <name>");
            assert!(!editor.has_visible_completions_menu());
        });

        cx.simulate_input("GPT5");

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/say-hello GPT5");
            assert_eq!(editor.display_text(cx), "/say-hello GPT5");
            assert!(!editor.has_visible_completions_menu());

            // Delete argument
            for _ in 0..5 {
                editor.backspace(&editor::actions::Backspace, window, cx);
            }
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/say-hello");
            // Hint is visible because argument was deleted
            assert_eq!(editor.display_text(cx), "/say-hello <name>");

            // Delete last command letter
            editor.backspace(&editor::actions::Backspace, window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, _window, cx| {
            // Hint goes away once command no longer matches an available one
            assert_eq!(editor.text(cx), "/say-hell");
            assert_eq!(editor.display_text(cx), "/say-hell");
            assert!(!editor.has_visible_completions_menu());
        });
    }

    /// Opening slash-command autocomplete must emit
    /// [`MessageEditorEvent::SlashAutocompleteOpened`]. `ThreadView`
    /// subscribes to that event to fire the global-skills scan trigger
    /// (see `NativeAgent::ensure_skills_scan_started`); without the
    /// event the trigger never runs and lazily-discovered skills never
    /// appear in autocomplete.
    #[gpui::test]
    async fn test_slash_autocomplete_emits_opened_event(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                "hello",
                "Say hello",
            ))],
        )));

        // Track every event emitted by the message editor across the
        // lifetime of the test. We expect to see Focus (from the focus
        // call below) and SlashAutocompleteOpened (from typing "/").
        let received_events: Arc<parking_lot::Mutex<Vec<MessageEditorEvent>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    None,
                    session_capabilities.clone(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });

            let received_events = received_events.clone();
            cx.subscribe(
                &message_editor,
                move |_editor: &mut Workspace, _, event: &MessageEditorEvent, _cx| {
                    received_events.lock().push(event.clone());
                },
            )
            .detach();

            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor.read(cx).editor().clone()
        });

        cx.simulate_input("/");

        editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.text(cx), "/");
            assert!(editor.has_visible_completions_menu());
        });

        let events = received_events.lock();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, MessageEditorEvent::SlashAutocompleteOpened)),
            "应已发出 SlashAutocompleteOpened 事件;实际看到的事件:{events:?}",
        );
    }

    #[gpui::test]
    async fn test_context_completion_provider_mentions(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "editor": "",
                    "a": {
                        "one.txt": "1",
                        "two.txt": "2",
                        "three.txt": "3",
                        "four.txt": "4"
                    },
                    "b": {
                        "five.txt": "5",
                        "six.txt": "6",
                        "seven.txt": "7",
                        "eight.txt": "8",
                    },
                    "x.png": "",
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let worktree = project.update(cx, |project, cx| {
            let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees.pop().unwrap()
        });
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let paths = vec![
            rel_path("a/one.txt"),
            rel_path("a/two.txt"),
            rel_path("a/three.txt"),
            rel_path("a/four.txt"),
            rel_path("b/five.txt"),
            rel_path("b/six.txt"),
            rel_path("b/seven.txt"),
            rel_path("b/eight.txt"),
        ];

        let slash = PathStyle::local().primary_separator();

        let mut opened_editors = Vec::new();
        for path in paths {
            let buffer = workspace
                .update_in(&mut cx, |workspace, window, cx| {
                    workspace.open_path(
                        ProjectPath {
                            worktree_id,
                            path: path.into(),
                        },
                        None,
                        false,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();
            opened_editors.push(buffer);
        }

        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![],
        )));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    session_capabilities.clone(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("Lorem @");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "Lorem @");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels(editor),
                &[
                    format!("eight.txt b{slash}"),
                    format!("seven.txt b{slash}"),
                    format!("six.txt b{slash}"),
                    format!("five.txt b{slash}"),
                    "文件和目录".into(),
                    "符号".into()
                ]
            );
            editor.set_text("", window, cx);
        });

        message_editor.update(&mut cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .image(acp_v2::PromptImageCapabilities::new())
                    .audio(acp_v2::PromptAudioCapabilities::new())
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        cx.simulate_input("Lorem ");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem ");
            assert!(!editor.has_visible_completions_menu());
        });

        cx.simulate_input("@");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @");
            assert!(editor.has_visible_completions_menu());
            assert_eq!(
                current_completion_labels(editor),
                &[
                    format!("eight.txt b{slash}"),
                    format!("seven.txt b{slash}"),
                    format!("six.txt b{slash}"),
                    format!("five.txt b{slash}"),
                    "文件和目录".into(),
                    "符号".into(),
                    "对话线程".into(),
                    "获取".into()
                ]
            );
        });

        // Select and confirm "文件"
        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @file ");
            assert!(editor.has_visible_completions_menu());
        });

        cx.simulate_input("one");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @file one");
            assert!(editor.has_visible_completions_menu());
            assert_eq!(
                current_completion_labels(editor),
                vec![format!("one.txt a{slash}")]
            );
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let url_one = MentionUri::File {
            abs_path: path!("/dir/a/one.txt").into(),
        }
        .to_uri()
        .to_string();
        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one}) "));
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        {
            let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("意外的提及");
            };
            pretty_assertions::assert_eq!(content, "1");
            pretty_assertions::assert_eq!(
                uri,
                &MentionUri::parse(&url_one, PathStyle::local()).unwrap()
            );
        }

        cx.simulate_input(" ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  "));
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        cx.simulate_input("Ipsum ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  Ipsum "),);
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        cx.simulate_input("@file ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  Ipsum @file "),);
            assert!(editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        let url_eight = MentionUri::File {
            abs_path: path!("/dir/b/eight.txt").into(),
        }
        .to_uri()
        .to_string();

        {
            let [_, (uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("意外的提及");
            };
            pretty_assertions::assert_eq!(content, "8");
            pretty_assertions::assert_eq!(
                uri,
                &MentionUri::parse(&url_eight, PathStyle::local()).unwrap()
            );
        }

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) ")
            );
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 2);
        });

        let plain_text_language = Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "纯文本".into(),
                matcher: (language::LanguageMatcher {
                    path_suffixes: vec!["txt".into()],
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            },
            None,
        ));

        // Register the language and fake LSP
        let language_registry = project.read_with(&cx, |project, _| project.languages().clone());
        language_registry.add(plain_text_language);

        let mut fake_language_servers = language_registry.register_fake_lsp(
            "纯文本",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        // Open the buffer to trigger LSP initialization
        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_local_buffer(path!("/dir/a/one.txt"), cx)
            })
            .await
            .unwrap();

        // Register the buffer with language servers
        let _handle = project.update(&mut cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });

        cx.run_until_parked();

        let fake_language_server = fake_language_servers.next().await.unwrap();
        fake_language_server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(
            move |_, _| async move {
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                    #[allow(deprecated)]
                    lsp::SymbolInformation {
                        name: "MySymbol".into(),
                        location: lsp::Location {
                            uri: lsp::Uri::from_file_path(path!("/dir/a/one.txt")).unwrap(),
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 1),
                            ),
                        },
                        kind: lsp::SymbolKind::CONSTANT,
                        tags: None,
                        container_name: None,
                        deprecated: None,
                    },
                ])))
            },
        );

        cx.simulate_input("@symbol ");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) @symbol ")
            );
            assert!(editor.has_visible_completions_menu());
            assert_eq!(current_completion_labels(editor), &["MySymbol one.txt L1"]);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let symbol = MentionUri::Symbol {
            abs_path: path!("/dir/a/one.txt").into(),
            name: "MySymbol".into(),
            line_range: 0..=0,
        };

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        {
            let [_, _, (uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("意外的提及");
            };
            pretty_assertions::assert_eq!(content, "1");
            pretty_assertions::assert_eq!(uri, &symbol);
        }

        cx.run_until_parked();

        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri(),
                )
            );
        });

        // Try to mention an "image" file that will fail to load
        cx.simulate_input("@file x.png");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) @file x.png", symbol.to_uri())
            );
            assert!(editor.has_visible_completions_menu());
            assert_eq!(current_completion_labels(editor), &["x.png "]);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        // Getting the message contents fails
        message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .expect_err("应无法加载 x.png");

        cx.run_until_parked();

        // Mention was removed
        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri()
                )
            );
        });

        // Once more
        cx.simulate_input("@file x.png");

        editor.update(&mut cx, |editor, cx| {
                    assert_eq!(
                        editor.text(cx),
                        format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) @file x.png", symbol.to_uri())
                    );
                    assert!(editor.has_visible_completions_menu());
                    assert_eq!(current_completion_labels(editor), &["x.png "]);
                });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        // This time don't immediately get the contents, just let the confirmed completion settle
        cx.run_until_parked();

        // Mention was removed
        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri()
                )
            );
        });

        // Now getting the contents succeeds, because the invalid mention was removed
        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap();
        assert_eq!(contents.len(), 3);
    }

    fn fold_ranges(editor: &Editor, cx: &mut App) -> Vec<Range<Point>> {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        editor.display_map.update(cx, |display_map, cx| {
            display_map
                .snapshot(cx)
                .folds_in_range(MultiBufferOffset(0)..snapshot.len())
                .map(|fold| fold.range.to_point(&snapshot))
                .collect()
        })
    }

    fn current_completion_labels(editor: &Editor) -> Vec<String> {
        let completions = editor.current_completions().expect("缺少补全");
        completions
            .into_iter()
            .map(|completion| completion.label.text)
            .collect::<Vec<_>>()
    }

    fn current_completion_labels_with_documentation(editor: &Editor) -> Vec<(String, String)> {
        let completions = editor.current_completions().expect("缺少补全");
        completions
            .into_iter()
            .map(|completion| {
                (
                    completion.label.text,
                    completion
                        .documentation
                        .map(|d| d.text().to_string())
                        .unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
    }

    #[gpui::test]
    async fn test_large_file_mention_fallback(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        // Create a large file that exceeds AUTO_OUTLINE_SIZE
        // Using plain text without a configured language, so no outline is available
        const LINE: &str = "This is a line of text in the file\n";
        let large_content = LINE.repeat(2 * (outline::AUTO_OUTLINE_SIZE / LINE.len()));
        assert!(large_content.len() > outline::AUTO_OUTLINE_SIZE);

        // Create a small file that doesn't exceed AUTO_OUTLINE_SIZE
        let small_content = "fn small_function() { /* small */ }\n";
        assert!(small_content.len() < outline::AUTO_OUTLINE_SIZE);

        fs.insert_tree(
            "/project",
            json!({
                "large_file.txt": large_content.clone(),
                "small_file.txt": small_content,
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                // Enable embedded context so files are actually included
                editor.session_capabilities.write().set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
                editor
            })
        });

        // Test large file mention
        // Get the absolute path using the project's worktree
        let large_file_abs_path = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree_root = worktree.read(cx).abs_path();
            worktree_root.join("large_file.txt")
        });
        let large_file_task = message_editor.update(cx, |editor, cx| {
            editor.mention_set().update(cx, |set, cx| {
                set.confirm_mention_for_file(large_file_abs_path, true, cx)
            })
        });

        let large_file_mention = large_file_task.await.unwrap();
        match large_file_mention {
            Mention::Text { content, .. } => {
                // Should contain some of the content but not all of it
                assert!(
                    content.contains(LINE),
                    "应包含部分文件内容"
                );
                assert!(
                    !content.contains(&LINE.repeat(100)),
                    "不应包含完整文件"
                );
                // Should be much smaller than original
                assert!(
                    content.len() < large_content.len() / 10,
                    "应被大幅截断"
                );
            }
            _ => panic!("大文件应生成文本提及"),
        }

        // Test small file mention
        // Get the absolute path using the project's worktree
        let small_file_abs_path = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree_root = worktree.read(cx).abs_path();
            worktree_root.join("small_file.txt")
        });
        let small_file_task = message_editor.update(cx, |editor, cx| {
            editor.mention_set().update(cx, |set, cx| {
                set.confirm_mention_for_file(small_file_abs_path, true, cx)
            })
        });

        let small_file_mention = small_file_task.await.unwrap();
        match small_file_mention {
            Mention::Text { content, .. } => {
                // Should contain the full actual content
                assert_eq!(content, small_content);
            }
            _ => panic!("小文件应生成文本提及"),
        }
    }

    #[gpui::test]
    async fn test_insert_thread_summary(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(LanguageModelRegistry::test);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let session_id = acp_v2::SessionId::new("thread-123");
        let title = Some("之前的对话".into());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                editor.insert_thread_summary(session_id.clone(), title.clone(), window, cx);
                editor
            })
        });

        // Construct expected values for verification
        let expected_uri = MentionUri::Thread {
            id: session_id.clone(),
            name: title.as_ref().unwrap().to_string(),
        };
        let expected_title = title.as_ref().unwrap();
        let expected_link = format!("[@{}]({})", expected_title, expected_uri.to_uri());

        message_editor.read_with(cx, |editor, cx| {
            let text = editor.text(cx);

            assert!(
                text.contains(&expected_link),
                "编辑器文本应包含对话线程提及链接。\n预期子字符串:{}\n实际文本:{}",
                expected_link,
                text
            );

            let mentions = editor.mention_set().read(cx).mentions();
            assert_eq!(
                mentions.len(),
                1,
                "插入对话线程摘要后应恰好有一个提及"
            );

            assert!(
                mentions.contains(&expected_uri),
                "提及应包含对话线程 URI"
            );
        });
    }

    #[gpui::test]
    async fn test_insert_thread_summary_skipped_for_external_agents(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(LanguageModelRegistry::test);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                editor.insert_thread_summary(
                    acp_v2::SessionId::new("thread-123"),
                    Some("之前的对话".into()),
                    window,
                    cx,
                );
                editor
            })
        });

        message_editor.read_with(cx, |editor, cx| {
            assert!(
                editor.text(cx).is_empty(),
                "外部代理应跳过对话线程摘要"
            );
            assert!(
                editor.mention_set().read(cx).mentions().is_empty(),
                "跳过对话线程摘要时不应有提及"
            );
        });
    }

    #[gpui::test]
    async fn test_thread_mode_hidden_when_disabled(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        let supported_modes = {
            let app = cx.app.borrow();
            let _ = &app;
            message_editor
                .read(&app)
                .session_capabilities
                .read()
                .supported_modes(false)
        };

        assert!(
            !supported_modes.contains(&PromptContextType::Thread),
            "禁用对话线程提及时应隐藏对话线程模式"
        );
    }

    #[gpui::test]
    async fn test_thread_mode_visible_when_enabled(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        let supported_modes = {
            let app = cx.app.borrow();
            let _ = &app;
            message_editor
                .read(&app)
                .session_capabilities
                .read()
                .supported_modes(true)
        };

        assert!(
            supported_modes.contains(&PromptContextType::Thread),
            "启用后对话线程模式应可见"
        );
    }

    #[gpui::test]
    async fn test_whitespace_trimming(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.rs": "fn main() {}"}))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        cx.run_until_parked();

        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("  \u{A0}してhello world  ", window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content, vec!["してhello world".into()]);
    }

    #[gpui::test]
    async fn test_editor_respects_embedded_context_capability(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let file_content = "fn main() { println!(\"Hello, world!\"); }\n";

        fs.insert_tree(
            "/project",
            json!({
                "src": {
                    "main.rs": file_content,
                }
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let (message_editor, editor) = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("文件 main 中有什么");

        editor.update_in(cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            assert_eq!(editor.text(cx), "文件 main 中有什么");
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let content = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .unwrap()
            .0;

        let main_rs_uri = if cfg!(windows) {
            "file:///C:/project/src/main.rs"
        } else {
            "file:///project/src/main.rs"
        };

        // When embedded context is `false` we should get a resource link
        pretty_assertions::assert_eq!(
            content,
            vec![
                "文件中有什么 ".into(),
                acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                    "main.rs",
                    main_rs_uri
                ))
            ]
        );

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            )
        });

        let content = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .unwrap()
            .0;

        // When embedded context is `true` we should get a resource
        pretty_assertions::assert_eq!(
            content,
            vec![
                "文件中有什么 ".into(),
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(file_content, main_rs_uri)
                    )
                ))
            ]
        );
    }

    #[gpui::test]
    async fn test_autoscroll_after_insert_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "test.txt": "line1\nline2\nline3\nline4\nline5\n",
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let worktree = project.update(cx, |project, cx| {
            let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees.pop().unwrap()
        });
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        // Open a regular editor with the created file, and select a portion of
        // the text that will be used for the selections that are meant to be
        // inserted in the agent panel.
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("test.txt").into(),
                    },
                    None,
                    false,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 5)]);
            });
        });

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        // Create a new `MessageEditor`. The `EditorMode::full()` has to be used
        // to ensure we have a fixed viewport, so we can eventually actually
        // place the cursor outside of the visible area.
        let message_editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::full(),
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });

            message_editor
        });

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                // Update the Agent Panel's Message Editor text to have 100
                // lines, ensuring that the cursor is set at line 90 and that we
                // then scroll all the way to the top, so the cursor's position
                // remains off screen.
                let mut lines = String::new();
                for _ in 1..=100 {
                    lines.push_str(&"Another line in the agent panel's message editor\n");
                }
                editor.set_text(lines.as_str(), window, cx);
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([Point::new(90, 0)..Point::new(90, 0)]);
                });
                editor.set_scroll_position(gpui::Point::new(0., 0.), window, cx);
            });
        });

        cx.run_until_parked();

        // Before proceeding, let's assert that the cursor is indeed off screen,
        // otherwise the rest of the test doesn't make sense.
        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor_row = editor.selections.newest::<Point>(&snapshot).head().row;
                let scroll_top = snapshot.scroll_position().y as u32;
                let visible_lines = editor.visible_line_count().unwrap() as u32;
                let visible_range = scroll_top..(scroll_top + visible_lines);

                assert!(!visible_range.contains(&cursor_row));
            })
        });

        let text_editor_selection = editor.update(&mut cx, |editor, cx| {
            let multibuffer = editor.buffer().read(cx);
            let buffer = multibuffer.as_singleton().unwrap();
            let buffer_snapshot = buffer.read(cx).snapshot();
            let start = buffer_snapshot.anchor_before(0);
            let end = buffer_snapshot.anchor_after(5);
            AgentContextSelection::Editor(vec![(buffer, start..end)])
        });

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.insert_selections(text_editor_selection, window, cx);
        });

        cx.run_until_parked();

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor_row = editor.selections.newest::<Point>(&snapshot).head().row;
                let scroll_top = snapshot.scroll_position().y as u32;
                let visible_lines = editor.visible_line_count().unwrap() as u32;
                let visible_range = scroll_top..(scroll_top + visible_lines);

                assert!(visible_range.contains(&cursor_row));
            })
        });
    }

    #[gpui::test]
    async fn test_at_mention_shows_image_picker_when_supported(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/dir"), json!({}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store.clone()),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        for supports_images in [false, true] {
            if supports_images {
                message_editor.update(&mut cx, |message_editor, _| {
                    message_editor
                        .session_capabilities
                        .write()
                        .set_prompt_capabilities(
                            acp_v2::PromptCapabilities::new()
                                .image(acp_v2::PromptImageCapabilities::new()),
                        );
                });
            }
            editor.update_in(&mut cx, |editor, window, cx| {
                editor.set_text("😄😄 ", window, cx);
            });
            cx.simulate_input("@");
            editor.update(&mut cx, |editor, cx| {
                assert_eq!(editor.text(cx), "😄😄 @");
                assert!(editor.has_visible_completions_menu());
                assert_eq!(
                    current_completion_labels(editor)
                        .iter()
                        .any(|label| label == "选择图片"),
                    supports_images,
                );
            });
        }
    }

    #[gpui::test]
    async fn test_paste_mention_link_with_multiple_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({"file.txt": "content"}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text(
                "AAAAAAAAAAAAAAAAAAAAAAAAA     AAAAAAAAAAAAAAAAAAAAAAAAA",
                window,
                cx,
            );
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.select_ranges([
                    MultiBufferOffset(0)..MultiBufferOffset(25), // First selection (large)
                    MultiBufferOffset(30)..MultiBufferOffset(55), // Second selection (newest)
                ]);
            });
        });

        let mention_link = "[@f](file:///test.txt)";
        cx.write_to_clipboard(ClipboardItem::new_string(mention_link.into()));

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });

        let text = editor.update(&mut cx, |editor, cx| editor.text(cx));
        assert!(
            text.contains("[@f](file:///test.txt)"),
            "预期粘贴提及链接,实际得到: {}",
            text
        );
    }

    #[gpui::test]
    async fn test_copy_with_selection_mentions_serializes_links(cx: &mut TestAppContext) {
        init_test(cx);

        let (source_message_editor, _source_editor, mut cx) = setup_paste_test_message_editor(
            json!({"file.rs": "line 1\nline 2\nline 3\nline 4\n"}),
            cx,
        )
        .await;

        let workspace = source_message_editor.read_with(&cx, |message_editor, _| {
            message_editor.workspace.upgrade().expect("workspace")
        });
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());

        let source_text = "所选内容需要修改\n所选内容看起来没问题";
        let first_range = 0..9;
        let second_start = "所选内容需要修改\n".len();
        let second_range = second_start..(second_start + "selection".len());
        let first_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 0..=1,
            column: None,
        };
        let second_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 2..=3,
            column: None,
        };

        source_message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.set_text(source_text, window, cx);

            let snapshot = message_editor
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx);
            for (range, uri, content) in [
                (
                    first_range.clone(),
                    first_uri.clone(),
                    "line 1\nline 2\n".to_string(),
                ),
                (
                    second_range.clone(),
                    second_uri.clone(),
                    "line 3\nline 4\n".to_string(),
                ),
            ] {
                let Some((crease_id, tx, _crease_entity)) = insert_crease_for_mention(
                    snapshot
                        .anchor_to_buffer_anchor(
                            snapshot.anchor_before(MultiBufferOffset(range.start)),
                        )
                        .expect("选择提及锚点应映射到缓冲区")
                        .0,
                    range.len(),
                    uri.name().into(),
                    uri.icon_path(cx),
                    uri.tooltip_text(),
                    Some(uri.clone()),
                    Some(message_editor.workspace.clone()),
                    None,
                    message_editor.editor.clone(),
                    window,
                    cx,
                ) else {
                    panic!("预期提及折痕插入失败");
                };
                drop(tx);

                message_editor.mention_set.update(cx, |mention_set, cx| {
                    mention_set.insert_mention(
                        crease_id,
                        uri,
                        Task::ready(Ok(Mention::Text {
                            content,
                            tracked_buffers: Vec::new(),
                        }))
                        .shared(),
                        None,
                        cx,
                    );
                });
            }

            let buffer_len = snapshot.len();
            message_editor.editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(0)..buffer_len]);
                });
            });
        });

        let copied_text = source_message_editor.update(&mut cx, |message_editor, cx| {
            message_editor
                .serialize_selection_with_mentions(false, cx)
                .map(|(text, _)| text)
                .expect("选择提及应该可以序列化")
        });
        let expected_text = format!(
            "{} 需要处理\n{} 看起来正常",
            first_uri.as_link(),
            second_uri.as_link()
        );
        assert_eq!(copied_text, expected_text);

        let target_message_editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let thread_store = cx.new(|cx| ThreadStore::new(cx));
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor
        });

        cx.write_to_clipboard(ClipboardItem::new_string(copied_text));
        target_message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();

        let target_text = target_message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(target_text, expected_text);

        let contents = mention_contents(&target_message_editor, &mut cx).await;
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|(uri, _)| uri == &first_uri));
        assert!(contents.iter().any(|(uri, _)| uri == &second_uri));
    }

    struct SelectionMentionFixture {
        message_editor: Entity<MessageEditor>,
        first_uri: MentionUri,
        first_range: Range<usize>,
        second_uri: MentionUri,
        second_range: Range<usize>,
        buffer_len: MultiBufferOffset,
    }

    async fn setup_selection_mention_fixture(
        cx: &mut TestAppContext,
    ) -> (SelectionMentionFixture, VisualTestContext) {
        let (message_editor, _source_editor, mut cx) = setup_paste_test_message_editor(
            json!({"file.rs": "line 1\nline 2\nline 3\nline 4\n"}),
            cx,
        )
        .await;

        let source_text = "所选内容需要修改\n所选内容看起来没问题";
        let first_range = 0..9;
        let second_start = "所选内容需要修改\n".len();
        let second_range = second_start..(second_start + "selection".len());
        let first_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 0..=1,
            column: None,
        };
        let second_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 2..=3,
            column: None,
        };

        let buffer_len = message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.set_text(source_text, window, cx);

            let snapshot = message_editor
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx);
            for (range, uri, content) in [
                (
                    first_range.clone(),
                    first_uri.clone(),
                    "line 1\nline 2\n".to_string(),
                ),
                (
                    second_range.clone(),
                    second_uri.clone(),
                    "line 3\nline 4\n".to_string(),
                ),
            ] {
                let Some((crease_id, tx, _crease_entity)) = insert_crease_for_mention(
                    snapshot
                        .anchor_to_buffer_anchor(
                            snapshot.anchor_before(MultiBufferOffset(range.start)),
                        )
                        .expect("选择提及锚点应映射到缓冲区")
                        .0,
                    range.len(),
                    uri.name().into(),
                    uri.icon_path(cx),
                    uri.tooltip_text(),
                    Some(uri.clone()),
                    Some(message_editor.workspace.clone()),
                    None,
                    message_editor.editor.clone(),
                    window,
                    cx,
                ) else {
                    panic!("预期提及折痕插入失败");
                };
                drop(tx);

                message_editor.mention_set.update(cx, |mention_set, cx| {
                    mention_set.insert_mention(
                        crease_id,
                        uri,
                        Task::ready(Ok(Mention::Text {
                            content,
                            tracked_buffers: Vec::new(),
                        }))
                        .shared(),
                        None,
                        cx,
                    );
                });
            }

            snapshot.len()
        });

        (
            SelectionMentionFixture {
                message_editor,
                first_uri,
                first_range,
                second_uri,
                second_range,
                buffer_len,
            },
            cx,
        )
    }

    #[gpui::test]
    async fn test_serialized_copy_text_selection_covers_only_mention(cx: &mut TestAppContext) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                let range = fixture.first_range.clone();
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(range.start)..MultiBufferOffset(range.end)
                        ]);
                    });
                });
            });

        let copied = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .serialize_selection_with_mentions(false, cx)
                    .map(|(text, _)| text)
            });

        assert_eq!(copied, Some(fixture.first_uri.as_link().to_string()));
    }

    #[gpui::test]
    async fn test_serialized_copy_text_returns_none_when_mentions_outside_selection(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let between_start = fixture.first_range.end;
        let between_end = fixture.second_range.start - 1;

        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(between_start)..MultiBufferOffset(between_end)
                        ]);
                    });
                });
            });

        let copied = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .serialize_selection_with_mentions(false, cx)
                    .map(|(text, _)| text)
            });

        assert_eq!(copied, None);
    }

    #[gpui::test]
    async fn test_draft_content_blocks_snapshot_preserves_selection_mentions(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let blocks = fixture.message_editor.update(&mut cx, |editor, cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
            editor.draft_content_blocks_snapshot(cx)
        });

        // Each selection mention must round-trip as a `Resource` block carrying
        // its URI and content, not as a `Text` block containing the fold
        // placeholder string.
        let resource_uris: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource:
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents { uri, .. },
                        ),
                    ..
                }) => Some(uri.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            resource_uris.len(),
            2,
            "快照应为每个选区提及生成一个 Resource 块;实际得到 {blocks:#?}"
        );
        assert!(resource_uris.contains(&fixture.first_uri.to_uri().to_string().as_str()));
        for block in &blocks {
            if let acp_v2::ContentBlock::Text(text) = block {
                assert!(
                    !text.text.split_whitespace().any(|word| word == "selection"),
                    "文本块不得包含裸折叠占位符: {:?}",
                    text.text
                );
            }
        }
    }

    #[gpui::test]
    async fn test_cut_with_selection_mentions_serializes_and_removes(cx: &mut TestAppContext) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let buffer_len = fixture.buffer_len;
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([MultiBufferOffset(0)..buffer_len]);
                    });
                });
                message_editor.cut(&Cut, window, cx);
            });

        let expected_text = format!(
            "{} 需要处理\n{} 看起来正常",
            fixture.first_uri.as_link(),
            fixture.second_uri.as_link()
        );

        let clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| match item.entries().first().cloned() {
                Some(ClipboardEntry::String(entry)) => Some(entry.text().to_string()),
                _ => None,
            })
            .expect("剪切应将序列化文本写入剪贴板");
        assert_eq!(clipboard_text, expected_text);

        let remaining_text = fixture.message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(remaining_text, "");
    }

    #[gpui::test]
    async fn test_cut_with_empty_cursor_on_mention_line_removes_whole_line(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let cursor_offset = MultiBufferOffset(fixture.first_range.end + 4);
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([cursor_offset..cursor_offset]);
                    });
                });
                message_editor.cut(&Cut, window, cx);
            });

        let clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| match item.entries().first().cloned() {
                Some(ClipboardEntry::String(entry)) => Some(entry.text().to_string()),
                _ => None,
            })
            .expect("剪切应将序列化文本写入剪贴板");
        assert_eq!(
            clipboard_text,
            format!("{} 需要修改\n", fixture.first_uri.as_link())
        );

        let remaining_text = fixture.message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(remaining_text, "选区看起来正常");
    }

    #[gpui::test]
    async fn test_serialized_cut_text_returns_none_when_mentions_outside_selection(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let between_start = fixture.first_range.end;
        let between_end = fixture.second_range.start - 1;
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(between_start)..MultiBufferOffset(between_end)
                        ]);
                    });
                });
            });

        let result = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor.serialize_selection_with_mentions(true, cx)
            });

        assert!(
            result.is_none(),
            "serialize_selection_with_mentions 应返回 None,以便执行默认编辑器剪切"
        );
    }

    #[gpui::test]
    async fn test_paste_mention_link_with_completion_trigger_does_not_panic(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({"file.txt": "content"}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (_message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("@");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "@");
            assert!(editor.has_visible_completions_menu());
        });

        cx.write_to_clipboard(ClipboardItem::new_string("[@f](file:///test.txt) @".into()));
        cx.dispatch_action(Paste);

        editor.update(&mut cx, |editor, cx| {
            assert!(editor.text(cx).contains("[@f](file:///test.txt)"));
        });
    }

    #[gpui::test]
    async fn test_paste_external_file_path_inserts_file_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/file.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@file.txt]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("意外的提及");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_file_path_with_line_breaks_in_name(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"a\r\nb.txt": "content"}), cx).await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/a\r\nb.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/a\r\nb.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@a\nb.txt]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;
        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("意外的提及");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/a\r\nb.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_directory_path_inserts_directory_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) = setup_paste_test_message_editor(
            json!({
                "src": {
                    "main.rs": "fn main() {}\n",
                }
            }),
            cx,
        )
        .await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/src"))],
            &mut cx,
        );

        let expected_uri = MentionUri::Directory {
            abs_path: path!("/project/src").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@src]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Link)] = contents.as_slice() else {
            panic!("意外的提及");
        };
        assert_eq!(
            uri,
            &MentionUri::Directory {
                abs_path: path!("/project/src").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_file_path_inserts_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("你好,世界", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/file.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("你好,[@file.txt]({expected_uri}) 世界")
            );
        });
    }

    #[gpui::test]
    async fn test_dragged_file_path_inserts_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("你好,世界", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        insert_dragged_project_paths(&message_editor, vec!["file.txt"], &mut cx);

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("你好,[@file.txt]({expected_uri}) 世界")
            );
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("意外的提及");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_dragged_file_paths_insert_in_order_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) = setup_paste_test_message_editor(
            json!({
                "one.txt": "one",
                "two.txt": "two",
            }),
            cx,
        )
        .await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("你好,世界", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        insert_dragged_project_paths(&message_editor, vec!["one.txt", "two.txt"], &mut cx);

        let first_uri = MentionUri::File {
            abs_path: path!("/project/one.txt").into(),
        }
        .to_uri()
        .to_string();
        let second_uri = MentionUri::File {
            abs_path: path!("/project/two.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("你好,[@one.txt]({first_uri}) [@two.txt]({second_uri}) 世界")
            );
        });
    }

    #[gpui::test]
    async fn test_paste_mixed_external_image_without_extension_and_file_path(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        message_editor.update(&mut cx, |message_editor, _cx| {
            message_editor
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
        });

        let temporary_image_path = write_test_png_file(None);
        paste_external_paths(
            &message_editor,
            vec![
                temporary_image_path.clone(),
                PathBuf::from(path!("/project/file.txt")),
            ],
            &mut cx,
        );

        std::fs::remove_file(&temporary_image_path).expect("删除临时 PNG");

        let expected_file_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("[@file.txt]({expected_file_uri}) ")
            );
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|(uri, mention)| {
            matches!(uri, MentionUri::PastedImage { .. }) && matches!(mention, Mention::Image(_))
        }));
        assert!(contents.iter().any(|(uri, mention)| {
            *uri == MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            } && matches!(
                mention,
                Mention::Text {
                    content,
                    tracked_buffers: _,
                } if content == "content"
            )
        }));
    }

    #[gpui::test]
    async fn test_paste_raw_image_takes_priority_over_image_files(cx: &mut TestAppContext) {
        init_test(cx);
        let directory = tempfile::tempdir().expect("create image directory");
        let (image, raw_image) = paste_test_image();
        let paths = ["first.png", "second.png"].map(|name| directory.path().join(name));
        for path in &paths {
            image
                .save_with_format(path, image::ImageFormat::Png)
                .expect("write png");
        }

        for inline in [false, true] {
            for raw_first in [false, true] {
                for image_count in [1, 2] {
                    let (message_editor, editor, mut cx) =
                        setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;
                    let image_paths = paths.iter().take(image_count).cloned().collect();
                    let mut entries = vec![
                        ClipboardEntry::ExternalPaths(ExternalPaths(image_paths)),
                        ClipboardEntry::Image(raw_image.clone()),
                    ];
                    if raw_first {
                        entries.reverse();
                    }
                    paste_image_context(&message_editor, entries, inline, &mut cx);

                    let image_uri = MentionUri::PastedImage {
                        name: "图片".into(),
                    };
                    editor.update(&mut cx, |editor, cx| {
                        assert_eq!(editor.text(cx), "");
                    });
                    let contents = mention_contents(&message_editor, &mut cx).await;
                    assert_eq!(contents.len(), 1);
                    assert!(matches!(
                        contents.first(),
                        Some((uri, Mention::Image(_))) if uri == &image_uri
                    ));
                }
            }
        }
    }

    #[gpui::test]
    async fn test_paste_raw_image_keeps_non_image_files(cx: &mut TestAppContext) {
        init_test(cx);
        let directory = tempfile::tempdir().expect("create clipboard directory");
        std::fs::write(directory.path().join("notes.txt"), "plain text")
            .expect("write non-image file");
        let (image, raw_image) = paste_test_image();

        let path = directory.path().join("notes.txt");

        for inline in [false, true] {
            let (message_editor, editor, mut cx) =
                setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;
            let fs = message_editor.read_with(&cx, |message_editor, cx| {
                message_editor
                    .workspace
                    .upgrade()
                    .expect("workspace")
                    .read(cx)
                    .project()
                    .read(cx)
                    .fs()
                    .clone()
            });
            fs.as_fake()
                .insert_tree(directory.path(), json!({"notes.txt": "plain text"}))
                .await;
            paste_image_context(
                &message_editor,
                vec![
                    ClipboardEntry::ExternalPaths(ExternalPaths(vec![path.clone()].into())),
                    ClipboardEntry::Image(raw_image.clone()),
                ],
                inline,
                &mut cx,
            );

            let image_uri = MentionUri::PastedImage {
                name: "图片".into(),
            };
            let contents = mention_contents(&message_editor, &mut cx).await;
            let Some((_, Mention::Image(pasted_image))) =
                contents.iter().find(|(uri, _)| uri == &image_uri)
            else {
                panic!("Expected raw image");
            };
            let bytes = base64::prelude::BASE64_STANDARD
                .decode(pasted_image.data.as_ref())
                .expect("decode pasted image");
            assert_eq!(
                image::load_from_memory(&bytes)
                    .expect("load pasted image")
                    .to_rgb8(),
                image.to_rgb8(),
            );

            // The inline prompt only handles images, so it ignores other files.
            let mut expected_text = String::new();
            if !inline {
                let file_uri = MentionUri::File {
                    abs_path: path.clone(),
                };
                expected_text.push_str(&format!("{} ", file_uri.as_link()));
                assert!(contents.iter().any(|(uri, mention)| {
                    uri == &file_uri
                        && matches!(mention, Mention::Text { content, .. } if content == "plain text")
                }));
            }
            assert_eq!(contents.len(), if inline { 1 } else { 2 });
            editor.update(&mut cx, |editor, cx| {
                assert_eq!(editor.text(cx), expected_text);
            });
        }
    }

    #[gpui::test]
    async fn test_image_attachment_survives_text_deletion(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({}), cx).await;
        let (_, image) = paste_test_image();
        paste_image_context(
            &message_editor,
            vec![ClipboardEntry::Image(image)],
            false,
            &mut cx,
        );

        message_editor.read_with(&cx, |message_editor, cx| {
            assert_eq!(message_editor.text(cx), "");
            assert!(!message_editor.is_empty(cx));
        });
        cx.simulate_input("打打");
        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "打打");
            assert_eq!(editor.display_text(cx), "打打");
            for _ in 0..4 {
                editor.backspace(&editor::actions::Backspace, window, cx);
            }
            assert_eq!(editor.text(cx), "");
        });
        cx.run_until_parked();

        let blocks = message_editor
            .update(&mut cx, |message_editor, cx| message_editor.draft_contents(cx))
            .await
            .expect("serialize image-only draft");
        assert!(matches!(blocks.as_slice(), [acp_v2::ContentBlock::Image(_)]));
        message_editor.read_with(&cx, |message_editor, cx| {
            assert!(!message_editor.is_empty(cx));
            assert_eq!(message_editor.draft_content_blocks_snapshot(cx), blocks);
        });

        cx.simulate_input("保留文字");
        let crease_id = message_editor.read_with(&cx, |message_editor, cx| {
            let attachments = message_editor.mention_set.read(cx).image_attachments();
            assert_eq!(attachments.len(), 1);
            attachments.first().expect("image attachment").0
        });
        message_editor.update(&mut cx, |message_editor, cx| {
            message_editor.remove_image_attachment(crease_id, cx);
            assert_eq!(message_editor.text(cx), "保留文字");
            assert!(message_editor.mention_set.read(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn test_restored_image_attachments_are_outside_editable_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({}), cx).await;
        let (_, image) = paste_test_image();
        paste_image_context(
            &message_editor,
            vec![ClipboardEntry::Image(image)],
            false,
            &mut cx,
        );
        let mut blocks = message_editor
            .update(&mut cx, |message_editor, cx| message_editor.draft_contents(cx))
            .await
            .expect("serialize image draft");
        blocks.push(blocks.first().expect("image block").clone());
        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new("正文")));
        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.set_message(blocks.clone(), window, cx);
            assert_eq!(message_editor.text(cx), "正文");
            assert_eq!(
                message_editor.mention_set.read(cx).image_attachments().len(),
                2
            );
        });
        cx.run_until_parked();
        let restored = message_editor
            .update(&mut cx, |message_editor, cx| message_editor.draft_contents(cx))
            .await
            .expect("serialize restored images");
        assert_eq!(restored, blocks);

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.backspace(&editor::actions::Backspace, window, cx);
            assert_eq!(editor.text(cx), "");
        });
        cx.run_until_parked();
        message_editor.read_with(&cx, |message_editor, cx| {
            assert_eq!(
                message_editor.mention_set.read(cx).image_attachments().len(),
                2
            );
            assert!(!message_editor.is_empty(cx));
        });
        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.clear(window, cx);
            assert!(message_editor.is_empty(cx));
            assert!(
                message_editor
                    .mention_set
                    .read(cx)
                    .image_attachments()
                    .is_empty()
            );
        });
    }

    fn paste_test_image() -> (image::DynamicImage, gpui::Image) {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([32, 96, 160]),
        ));
        let mut bitmap = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bitmap, image::ImageFormat::Bmp)
            .expect("encode clipboard bitmap");
        let raw_image = gpui::Image::from_bytes(gpui::ImageFormat::Bmp, bitmap.into_inner());
        (image, raw_image)
    }

    fn paste_image_context(
        message_editor: &Entity<MessageEditor>,
        entries: Vec<ClipboardEntry>,
        inline: bool,
        cx: &mut VisualTestContext,
    ) {
        cx.write_to_clipboard(ClipboardItem { entries });
        message_editor.update_in(cx, |message_editor, window, cx| {
            message_editor
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            if inline {
                crate::mention_set::paste_images_as_context(
                    message_editor.editor().clone(),
                    message_editor.mention_set().clone(),
                    message_editor.workspace.clone(),
                    window,
                    cx,
                )
                .expect("handle image clipboard")
                .detach();
            } else {
                message_editor.paste(&Paste, window, cx);
            }
        });
        cx.run_until_parked();
    }

    async fn setup_paste_test_message_editor(
        project_tree: Value,
        cx: &mut TestAppContext,
    ) -> (Entity<MessageEditor>, Entity<Editor>, VisualTestContext) {
        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), project_tree)
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        (message_editor, editor, cx)
    }

    fn paste_external_paths(
        message_editor: &Entity<MessageEditor>,
        paths: Vec<PathBuf>,
        cx: &mut VisualTestContext,
    ) {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(paths.into()))],
        });

        message_editor.update_in(cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();
    }

    fn insert_dragged_project_paths(
        message_editor: &Entity<MessageEditor>,
        paths: Vec<&str>,
        cx: &mut VisualTestContext,
    ) {
        message_editor.update_in(cx, |message_editor, window, cx| {
            let workspace = message_editor
                .workspace
                .upgrade()
                .expect("消息编辑器应保持工作区存活");
            let project = workspace.read(cx).project().clone();
            let worktree_id = project.update(cx, |project, cx| {
                let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
                assert_eq!(worktrees.len(), 1, "预期只有一个工作树");
                worktrees.pop().unwrap().read(cx).id()
            });

            let paths = paths
                .into_iter()
                .map(|path| ProjectPath {
                    worktree_id,
                    path: rel_path(path).into(),
                })
                .collect();

            message_editor.insert_dragged_files(paths, vec![], window, cx);
        });
        cx.run_until_parked();
    }

    async fn mention_contents(
        message_editor: &Entity<MessageEditor>,
        cx: &mut VisualTestContext,
    ) -> Vec<(MentionUri, Mention)> {
        message_editor
            .update(cx, |message_editor, cx| {
                message_editor
                    .mention_set()
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>()
    }

    fn write_test_png_file(extension: Option<&str>) -> PathBuf {
        let bytes = base64::prelude::BASE64_STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("解码 PNG");
        let file_name = match extension {
            Some(extension) => format!("zed-agent-ui-test-{}.{}", uuid::Uuid::new_v4(), extension),
            None => format!("zed-agent-ui-test-{}", uuid::Uuid::new_v4()),
        };
        let path = std::env::temp_dir().join(file_name);
        std::fs::write(&path, bytes).expect("写入临时 PNG");
        path
    }

    // Helper that creates a minimal MessageEditor inside a window, returning both
    // the entity and the underlying VisualTestContext so callers can drive updates.
    async fn setup_message_editor(
        cx: &mut TestAppContext,
    ) -> (Entity<MessageEditor>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.txt": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    None,
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();
        (message_editor, cx)
    }

    #[gpui::test]
    async fn test_set_message_plain_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "你好,世界".to_string(),
                ))],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "你好,世界");
        assert!(!message_editor.update(cx, |editor, cx| editor.is_empty(cx)));
    }

    #[gpui::test]
    async fn test_source_message_known_text_remains_editable(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_source_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "original",
                ))],
                window,
                cx,
            );
        });
        let workspace = message_editor.read_with(cx, |editor, _| {
            editor.workspace.upgrade().expect("message workspace")
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
        });
        cx.focus(&message_editor);
        cx.simulate_input("edited");
        assert!(
            message_editor
                .update(cx, |editor, cx| editor.text(cx))
                .contains("edited")
        );
    }

    #[gpui::test]
    async fn test_source_message_unknown_content_indicated_with_known_text(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_read_only(true, cx);
            editor.set_source_message(
                vec![
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("visible text")),
                    acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                        "_future",
                        Default::default(),
                    )),
                ],
                window,
                cx,
            );
            assert!(editor.text(cx).contains("visible text"));
            assert!(editor.text(cx).contains("不支持的消息内容"));
        });
    }

    #[gpui::test]
    async fn test_source_message_unknown_annotation_indicated_with_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_read_only(true, cx);
            editor.set_source_message(
                vec![acp_v2::ContentBlock::Text(
                    acp_v2::TextContent::new("annotated text").annotations(
                        acp_v2::Annotations::new()
                            .audience(vec![acp_v2::Role::Other("_future".into())]),
                    ),
                )],
                window,
                cx,
            );
            assert!(editor.text(cx).contains("annotated text"));
            assert!(editor.text(cx).contains("不支持的消息内容"));
        });
    }

    #[gpui::test]
    async fn test_set_message_normalizes_crlf_before_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("before\r\n".to_string())),
                    acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                        "file.txt",
                        "file:///project/file.txt",
                    )),
                ],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "before\n[@file.txt](file:///project/file.txt)");

        let mention_uris =
            message_editor.update(cx, |editor, cx| editor.mention_set.read(cx).mentions());
        assert_eq!(mention_uris.len(), 1);
    }

    #[gpui::test]
    async fn test_prompt_preview_preserves_file_selection_label(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        let mention = MentionUri::Selection {
            abs_path: Some(path!("/project/添加好友.txt").into()),
            line_range: 1161..=1197,
            column: None,
        };
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_read_only(true, cx);
            editor.set_message(
                vec![
                    " \n查阅\t ".into(),
                    acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                        "添加好友.txt",
                        mention.to_uri().to_string(),
                    )),
                    "\n  核对".into(),
                ],
                window,
                cx,
            );

            let parts = editor.prompt_preview(12, cx);
            assert!(matches!(
                parts.as_slice(),
                [PromptPreviewPart::Text(before), PromptPreviewPart::Mention(mention), PromptPreviewPart::Text(after)]
                    if before == "查阅 "
                        && mention.label.as_ref() == "添加好友.txt (1162:1198)"
                        && after == " 核对"
            ));
        });
    }

    #[gpui::test]
    async fn test_set_message_replaces_existing_content(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        // Set initial content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "旧内容".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Replace with new content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "新内容".to_string(),
                ))],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "新内容",
            "set_message 应替换旧内容"
        );
    }

    #[gpui::test]
    async fn test_append_message_to_empty_editor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "appended".to_string(),
                ))],
                Some("\n\n"),
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "appended",
            "编辑器为空时不应插入分隔符"
        );
    }

    #[gpui::test]
    async fn test_append_message_to_non_empty_editor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        // Seed initial content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "initial".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Append with separator.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "appended".to_string(),
                ))],
                Some("\n\n"),
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "initial\n\nappended",
            "分隔符应出现在现有内容和追加内容之间"
        );
    }

    #[gpui::test]
    async fn test_append_message_preserves_mention_offset(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.txt": "content"}))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    None,
                    Default::default(),
                    "测试代理".into(),
                    "测试",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        // Seed plain-text prefix so the editor is non-empty before appending.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "前缀文本".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Append a message that contains a ResourceLink mention.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::ResourceLink(
                    acp_v2::ResourceLink::new("file.txt", "file:///project/file.txt"),
                )],
                Some("\n\n"),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        // The mention should be registered in the mention_set so that contents()
        // will emit it as a structured block rather than plain text.
        let mention_uris =
            message_editor.update(cx, |editor, cx| editor.mention_set.read(cx).mentions());
        assert_eq!(
            mention_uris.len(),
            1,
            "追加后预期 mention_set 中恰好有一个提及,实际得到: {mention_uris:?}"
        );

        // The editor text should start with the prefix, then the separator, then
        // the mention placeholder — confirming the offset was computed correctly.
        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert!(
            text.starts_with("prefix text\n\n"),
            "文本应以 'prefix text\\n\\n' 开头,实际为:{text:?}"
        );
    }
}
