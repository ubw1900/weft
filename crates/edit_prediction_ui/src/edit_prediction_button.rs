use anyhow::Result;
use copilot::Status;
use edit_prediction::{EditPredictionStore, open_ai_compatible_model};
use editor::{
    Editor, MultiBufferOffset, SelectionEffects, actions::ShowEditPrediction, scroll::Autoscroll,
};
use fs::Fs;
use gpui::{
    Action, Anchor, App, AsyncWindowContext, Context, Entity, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, Subscription, TaskExt, WeakEntity, actions, div,
};
use indoc::indoc;
use language::{
    EditPredictionsMode, File, Language,
    language_settings::{
        AllLanguageSettings, EditPredictionProvider, LanguageSettings, all_language_settings,
    },
};
use project::{DisableAiSettings, Project};
use settings::{
    Settings, SettingsContent, SettingsStore, SplicingVec, find_value_range_in_json_text,
    update_settings_file,
};
use std::{ops::Range, sync::Arc};
use ui::{
    Clickable, ContextMenu, ContextMenuEntry, DocumentationSide, IconButton, IconName, PopoverMenu,
    PopoverMenuHandle, Tooltip, Window, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    HideStatusItem, StatusItemView, Toast, Workspace, create_and_open_local_file, item::ItemHandle,
    notifications::NotificationId,
};
use zed_actions::{OpenBrowser, OpenSettingsAt};

actions!(
    edit_prediction,
    [
        /// Toggles the edit prediction menu.
        ToggleMenu
    ]
);

const COPILOT_SETTINGS_PATH: &str = "/settings/copilot";
const COPILOT_SETTINGS_URL: &str = concat!("https://github.com", "/settings/copilot");
const PRIVACY_DOCS: &str = "https://zed.dev/docs/ai/privacy-and-security";

struct CopilotErrorToast;

pub struct EditPredictionButton {
    editor_subscription: Option<(Subscription, usize)>,
    editor_enabled: Option<bool>,
    editor_show_predictions: bool,
    editor_focus_handle: Option<FocusHandle>,
    language: Option<Arc<Language>>,
    file: Option<Arc<dyn File>>,
    store: Entity<EditPredictionStore>,
    fs: Arc<dyn Fs>,
    popover_menu_handle: PopoverMenuHandle<ContextMenu>,
    project: WeakEntity<Project>,
}

impl Render for EditPredictionButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if DisableAiSettings::get_global(cx).disable_ai {
            return div().hidden();
        }

        let language_settings = all_language_settings(None, cx);

        if !language_settings.edit_predictions.button {
            return div().hidden();
        }

        match language_settings.edit_predictions.provider {
            EditPredictionProvider::Copilot => {
                let Some(project) = self.project.upgrade() else {
                    return div().hidden();
                };
                let Some(copilot) = self.store.read(cx).copilot_for_project(&project) else {
                    return div().hidden();
                };
                let status = copilot.read(cx).status();
                let enabled = self.editor_enabled.unwrap_or(false);
                let icon = match status {
                    Status::Error(_) => IconName::CopilotError,
                    Status::Authorized => {
                        if enabled {
                            IconName::Copilot
                        } else {
                            IconName::CopilotDisabled
                        }
                    }
                    _ => IconName::CopilotInit,
                };

                if let Status::Error(e) = status {
                    return div().child(
                        IconButton::new("copilot-error", icon)
                            .icon_size(IconSize::Small)
                            .tab_index(0isize)
                            .aria_label("GitHub Copilot")
                            .on_click(cx.listener(move |_, _, window, cx| {
                                if let Some(workspace) = Workspace::for_window(window, cx) {
                                    workspace.update(cx, |workspace, cx| {
                                        let copilot = copilot.clone();
                                        workspace.show_toast(
                                            Toast::new(
                                                NotificationId::unique::<CopilotErrorToast>(),
                                                format!(
                                                    "无法启动 Copilot 自动补全:{}",
                                                    e
                                                ),
                                            )
                                            .on_click(
                                                "重新安装 Copilot 自动补全",
                                                move |window, cx| {
                                                    copilot_ui::reinstall_and_sign_in(
                                                        copilot.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            ),
                                            cx,
                                        );
                                    });
                                }
                            }))
                            .tooltip(|_window, cx| {
                                Tooltip::for_action(
                                    "GitHub Copilot 自动补全",
                                    &ToggleMenu,
                                    cx,
                                )
                            }),
                    );
                }

                let this = cx.weak_entity();
                let store = self.store.clone();
                let project = self.project.clone();
                div().child(
                    PopoverMenu::new("copilot")
                        .menu(move |window, cx| {
                            let current_status = store
                                .read(cx)
                                .copilot_for_project(&project.upgrade()?)?
                                .read(cx)
                                .status();
                            match current_status {
                                Status::Authorized => this.update(cx, |this, cx| {
                                    this.build_copilot_context_menu(window, cx)
                                }),
                                _ => this.update(cx, |this, cx| {
                                    this.build_copilot_start_menu(window, cx)
                                }),
                            }
                            .ok()
                        })
                        .anchor(Anchor::BottomRight)
                        .trigger_with_tooltip(
                            IconButton::new("copilot-icon", icon)
                                .tab_index(0isize)
                                .aria_label("GitHub Copilot"),
                            |_window, cx| {
                                Tooltip::for_action(
                                    "GitHub Copilot 自动补全",
                                    &ToggleMenu,
                                    cx,
                                )
                            },
                        )
                        .with_handle(self.popover_menu_handle.clone()),
                )
            }
            EditPredictionProvider::OpenAiCompatibleApi => {
                let model = open_ai_compatible_model(cx);
                let error = model
                    .as_ref()
                    .err()
                    .map(|error| error.to_string())
                    .or_else(|| {
                        self.store
                            .read(cx)
                            .open_ai_compatible_error()
                            .map(ToString::to_string)
                    });
                let icon = if error.is_some() {
                    IconName::ZedPredictError
                } else if self.editor_enabled.unwrap_or(false) && self.editor_show_predictions {
                    IconName::ZedPredict
                } else {
                    IconName::ZedPredictDisabled
                };
                let tooltip: SharedString = match error.as_ref() {
                    Some(error) => format!("OpenAI 兼容自动补全: {error}").into(),
                    None => model
                        .map(|model| format!("自动补全: {}", model.name.0).into())
                        .unwrap_or_else(|error| error.to_string().into()),
                };
                let this = cx.weak_entity();
                div().child(
                    PopoverMenu::new("open-ai-compatible-predictions")
                        .menu(move |window, cx| {
                            this.update(cx, |this, cx| {
                                ContextMenu::build(window, cx, |mut menu, window, cx| {
                                    if let Some(error) = error.as_ref() {
                                        menu = menu.item(
                                            ContextMenuEntry::new(error.clone()).disabled(true),
                                        );
                                    }
                                    let menu = this.build_language_settings_menu(menu, window, cx);
                                    this.add_configure_providers_item(menu)
                                })
                            })
                            .ok()
                        })
                        .anchor(Anchor::BottomRight)
                        .trigger_with_tooltip(
                            IconButton::new("open-ai-compatible-predictions-icon", icon)
                                .tab_index(0isize)
                                .aria_label("OpenAI 兼容自动补全"),
                            Tooltip::text(tooltip),
                        )
                        .with_handle(self.popover_menu_handle.clone()),
                )
            }
            EditPredictionProvider::None => div().hidden(),
        }
    }
}

impl EditPredictionButton {
    pub fn new(
        fs: Arc<dyn Fs>,
        popover_menu_handle: PopoverMenuHandle<ContextMenu>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = EditPredictionStore::global(cx);
        let copilot = store.update(cx, |this, cx| this.start_copilot_for_project(&project, cx));
        if let Some(copilot) = copilot {
            cx.observe(&copilot, |_, _, cx| cx.notify()).detach();
        }

        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();

        Self {
            editor_subscription: None,
            editor_enabled: None,
            editor_show_predictions: true,
            editor_focus_handle: None,
            language: None,
            file: None,
            store,
            popover_menu_handle,
            project: project.downgrade(),
            fs,
        }
    }

    pub fn build_copilot_start_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let fs = self.fs.clone();
        let project = self.project.clone();
        let store = self.store.clone();
        ContextMenu::build(window, cx, |menu, _, _| {
            menu.entry(
                "登录 Copilot 自动补全",
                None,
                move |window, cx| {
                    if let Some(copilot) = store.update(cx, |this, cx| {
                        this.start_copilot_for_project(&project.upgrade()?, cx)
                    }) {
                        copilot_ui::initiate_sign_in(copilot, window, cx);
                    }
                },
            )
            .entry(
                "禁用 Copilot 自动补全",
                None,
                move |_window, cx| hide_copilot(fs.clone(), cx),
            )
        })
    }

    pub fn build_language_settings_menu(
        &self,
        mut menu: ContextMenu,
        window: &Window,
        cx: &mut App,
    ) -> ContextMenu {
        let fs = self.fs.clone();
        menu = menu.header("Show Edit Predictions For");

        let language_state = self.language.as_ref().map(|language| {
            (
                language.clone(),
                LanguageSettings::resolve(None, Some(&language.name()), cx).show_edit_predictions,
            )
        });

        if let Some(editor_focus_handle) = self.editor_focus_handle.clone() {
            let entry = ContextMenuEntry::new("此缓冲区")
                .toggleable(IconPosition::Start, self.editor_show_predictions)
                .action(Box::new(editor::actions::ToggleEditPrediction))
                .handler(move |window, cx| {
                    editor_focus_handle.dispatch_action(
                        &editor::actions::ToggleEditPrediction,
                        window,
                        cx,
                    );
                });

            match language_state.clone() {
                Some((language, false)) => {
                    menu = menu.item(entry.disabled(true).documentation_aside(
                        DocumentationSide::Left,
                        move |_cx| {
                            Label::new(format!(
                                "已为 {} 禁用自动补全",
                                language.name()
                            ))
                            .into_any_element()
                        },
                    ));
                }
                Some(_) | None => menu = menu.item(entry),
            }
        }

        if let Some((language, language_enabled)) = language_state {
            let language_name = language.name();
            let language_fs = fs.clone();
            menu = menu.toggleable_entry(
                language_name.clone(),
                language_enabled,
                IconPosition::Start,
                None,
                move |_, cx| {
                    toggle_show_edit_predictions_for_language(
                        language.clone(),
                        language_fs.clone(),
                        cx,
                    )
                },
            );
        }

        let settings = AllLanguageSettings::get_global(cx);
        let globally_enabled = settings.show_edit_predictions(None, cx);
        menu = menu.item(
            ContextMenuEntry::new("所有文件")
                .toggleable(IconPosition::Start, globally_enabled)
                .action(workspace::ToggleEditPrediction.boxed_clone())
                .handler(|window, cx| {
                    window.dispatch_action(workspace::ToggleEditPrediction.boxed_clone(), cx)
                }),
        );

        let current_mode = settings.edit_predictions_mode();
        let subtle_mode = matches!(current_mode, EditPredictionsMode::Subtle);
        let eager_mode = matches!(current_mode, EditPredictionsMode::Eager);
        menu = menu
            .separator()
            .header("Display Modes")
            .item(
                ContextMenuEntry::new("积极")
                    .toggleable(IconPosition::Start, eager_mode)
                    .documentation_aside(DocumentationSide::Left, move |_| {
                        Label::new("当没有可用的语言服务器补全时,在行内显示预测。").into_any_element()
                    })
                    .handler({
                        let fs = fs.clone();
                        move |_, cx| toggle_edit_prediction_mode(fs.clone(), EditPredictionsMode::Eager, cx)
                    }),
            )
            .item(
                ContextMenuEntry::new("淡雅")
                    .toggleable(IconPosition::Start, subtle_mode)
                    .documentation_aside(DocumentationSide::Left, move |_| {
                        Label::new(concat!(
                            "仅当按住修饰键时才内联显示预测(",
                            ui::alt_key_name!(),
                            "默认)。"
                        ))
                        .into_any_element()
                    })
                    .handler({
                        let fs = fs.clone();
                        move |_, cx| toggle_edit_prediction_mode(fs.clone(), EditPredictionsMode::Subtle, cx)
                    }),
            );

        menu = menu.item(
            ContextMenuEntry::new("配置排除文件")
                .icon(IconName::Lock)
                .icon_color(Color::Muted)
                .documentation_aside(DocumentationSide::Left, |_| {
                    Label::new(indoc! {
                        "Open your settings to add sensitive paths for which Weft will never predict edits."
                    })
                    .into_any_element()
                })
                .handler(move |window, cx| {
                    if let Some(workspace) = Workspace::for_window(window, cx) {
                        let workspace = workspace.downgrade();
                        window
                            .spawn(cx, async |cx| {
                                open_disabled_globs_setting_in_editor(workspace, cx).await
                            })
                            .detach_and_log_err(cx);
                    }
                }),
        )
        .item(
            ContextMenuEntry::new("查看文档")
                .icon(IconName::FileGeneric)
                .icon_color(Color::Muted)
                .handler(move |_, cx| cx.open_url(PRIVACY_DOCS)),
        );

        if !self.editor_enabled.unwrap_or(true) {
            menu = menu.item(
                ContextMenuEntry::new("此文件已排除。")
                    .disabled(true)
                    .icon(IconName::CopilotDisabled)
                    .icon_size(IconSize::Small),
            );
        }

        if let Some(editor_focus_handle) = self.editor_focus_handle.clone() {
            menu = menu
                .context(editor_focus_handle.clone())
                .separator()
                .header("Actions")
                .item(
                    ContextMenuEntry::new("在光标处预测编辑")
                        .action(Box::new(ShowEditPrediction))
                        .handler(move |window, cx| {
                            editor_focus_handle.dispatch_action(&ShowEditPrediction, window, cx);
                        }),
                );
        }

        menu
    }

    fn add_configure_providers_item(&self, menu: ContextMenu) -> ContextMenu {
        menu.separator().item(
            ContextMenuEntry::new("配置提供商")
                .icon(IconName::Settings)
                .icon_position(IconPosition::Start)
                .icon_color(Color::Muted)
                .handler(move |window, cx| {
                    window.dispatch_action(
                        OpenSettingsAt {
                            path: "edit_predictions.providers".to_string(),
                            target: None,
                        }
                        .boxed_clone(),
                        cx,
                    );
                }),
        )
    }

    fn build_copilot_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let settings_url = copilot_settings_url(
            settings::CopilotSettings::get_global(cx)
                .enterprise_uri
                .as_deref(),
        );
        ContextMenu::build(window, cx, |menu, window, cx| {
            let menu = self.build_language_settings_menu(menu, window, cx);
            let menu = self.add_configure_providers_item(menu);
            menu.separator()
                .link(
                    "前往 Copilot 设置",
                    OpenBrowser { url: settings_url }.boxed_clone(),
                )
                .entry("退出登录", None, |window, cx| {
                    if let Some(auth) = copilot::GlobalCopilotAuth::try_global(cx) {
                        copilot_ui::initiate_sign_out(auth.0.clone(), window, cx);
                    }
                })
        })
    }

    pub fn update_enabled(&mut self, editor: Entity<Editor>, cx: &mut Context<Self>) {
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let suggestion_anchor = editor.selections.newest_anchor().start;
        let language = snapshot.language_at(suggestion_anchor);
        let file = snapshot.file_at(suggestion_anchor).cloned();
        self.editor_enabled = {
            let file = file.as_ref();
            Some(
                file.map(|file| {
                    all_language_settings(Some(file), cx)
                        .edit_predictions_enabled_for_file(file, cx)
                })
                .unwrap_or(true),
            )
        };
        self.editor_show_predictions = editor.edit_predictions_enabled();
        self.language = language.cloned();
        self.file = file;
        self.editor_focus_handle = Some(editor.focus_handle(cx));
        cx.notify();
    }
}

impl StatusItemView for EditPredictionButton {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = item.and_then(|item| item.act_as::<Editor>(cx)) {
            self.editor_subscription = Some((
                cx.observe(&editor, Self::update_enabled),
                editor.entity_id().as_u64() as usize,
            ));
            self.update_enabled(editor, cx);
        } else {
            self.language = None;
            self.editor_subscription = None;
            self.editor_enabled = None;
        }
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .project
                .all_languages
                .edit_predictions
                .get_or_insert_default()
                .button = Some(false);
        }))
    }
}

fn initialize_disabled_globs_setting(file: &mut SettingsContent) {
    file.project
        .all_languages
        .edit_predictions
        .get_or_insert_with(Default::default)
        .disabled_globs
        .get_or_insert_with(|| SplicingVec::from(vec![SplicingVec::REST.to_string()]));
}

fn disabled_globs_content_range(text: &str) -> Option<Range<usize>> {
    let array_range = find_value_range_in_json_text(text, &["edit_predictions", "disabled_globs"])?;
    let content = text
        .get(array_range.clone())?
        .strip_prefix('[')?
        .strip_suffix(']')?;
    let start = array_range.start + 1 + (content.len() - content.trim_start().len());
    Some(start..start + content.trim().len())
}

async fn open_disabled_globs_setting_in_editor(
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let settings_editor = workspace
        .update_in(cx, |_, window, cx| {
            create_and_open_local_file(paths::settings_file(), window, cx, || {
                settings::initial_user_settings_content().as_ref().into()
            })
        })?
        .await?
        .downcast::<Editor>()
        .unwrap();

    settings_editor
        .downgrade()
        .update_in(cx, |item, window, cx| {
            let text = item.buffer().read(cx).snapshot(cx).text();
            let settings = cx.global::<SettingsStore>();
            let Some(edits) = settings
                .edits_for_update(&text, initialize_disabled_globs_setting)
                .log_err()
            else {
                return;
            };
            if !edits.is_empty() {
                item.edit(
                    edits
                        .into_iter()
                        .map(|(r, s)| (MultiBufferOffset(r.start)..MultiBufferOffset(r.end), s)),
                    cx,
                );
            }

            let text = item.buffer().read(cx).snapshot(cx).text();
            if let Some(range) = disabled_globs_content_range(&text) {
                let range = MultiBufferOffset(range.start)..MultiBufferOffset(range.end);
                item.change_selections(
                    SelectionEffects::scroll(Autoscroll::newest()),
                    window,
                    cx,
                    |selections| selections.select_ranges(vec![range]),
                );
            }
        })?;
    anyhow::Ok(())
}

pub fn set_completion_provider(fs: Arc<dyn Fs>, cx: &mut App, provider: EditPredictionProvider) {
    update_settings_file(fs, cx, move |settings, _| {
        settings
            .project
            .all_languages
            .edit_predictions
            .get_or_insert_default()
            .provider = Some(provider);
    });
}

fn toggle_show_edit_predictions_for_language(
    language: Arc<Language>,
    fs: Arc<dyn Fs>,
    cx: &mut App,
) {
    let show_edit_predictions =
        all_language_settings(None, cx).show_edit_predictions(Some(&language), cx);
    update_settings_file(fs, cx, move |settings, _| {
        settings
            .project
            .all_languages
            .languages
            .0
            .entry(language.name().0.to_string())
            .or_default()
            .show_edit_predictions = Some(!show_edit_predictions);
    });
}

fn hide_copilot(fs: Arc<dyn Fs>, cx: &mut App) {
    set_completion_provider(fs, cx, EditPredictionProvider::None);
}

fn toggle_edit_prediction_mode(fs: Arc<dyn Fs>, mode: EditPredictionsMode, cx: &mut App) {
    let settings = AllLanguageSettings::get_global(cx);
    let current_mode = settings.edit_predictions_mode();
    if current_mode != mode {
        update_settings_file(fs, cx, move |settings, _cx| {
            if let Some(edit_predictions) = settings.project.all_languages.edit_predictions.as_mut()
            {
                edit_predictions.mode = Some(mode);
            } else {
                settings.project.all_languages.edit_predictions =
                    Some(settings::EditPredictionSettingsContent {
                        mode: Some(mode),
                        ..Default::default()
                    });
            }
        });
    }
}

fn copilot_settings_url(enterprise_uri: Option<&str>) -> Arc<str> {
    match enterprise_uri {
        Some(uri) => format!("{}{}", uri.trim_end_matches('/'), COPILOT_SETTINGS_PATH).into(),
        None => COPILOT_SETTINGS_URL.into(),
    }
}
