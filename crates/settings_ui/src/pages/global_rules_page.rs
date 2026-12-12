use std::collections::{BTreeSet, HashSet};

use agent_settings::{
    AgentSettings, GlobalRuleChange, RuleSnapshot, UserAgentsMd, UserAgentsMdState, model_family,
};
use anyhow::{Context as _, Result};
use editor::Editor;
use futures::channel::oneshot;
use gpui::{Entity, Focusable as _, PromptLevel, ReadGlobal as _, ScrollHandle, prelude::*};
use settings::{
    GlobalRuleContent, Settings as _, SettingsStore, SystemExtraRuleContent, SystemExtraRuleTarget,
};
use ui::{Chip, ContextMenu, Divider, PopoverMenu, Switch, ToggleState, Tooltip, prelude::*};
use util::ResultExt as _;

use super::llm_providers_page::configured_model_providers;
use super::subagents_page::{new_input, new_text_area, render_form_error, render_text_area_field};
use crate::SettingsWindow;

const SYSTEM_EXTRA_RULES_PATH: &str = "agent.system_extra_rules";

#[derive(Clone, Copy)]
enum RuleKind {
    User,
    System,
    Git,
}

impl RuleKind {
    fn title(self) -> &'static str {
        match self {
            Self::User => "用户全局规则",
            Self::System => "系统额外规则",
            Self::Git => "Git 提交信息提示词",
        }
    }

    fn settings_path(self) -> &'static str {
        match self {
            Self::User => "agent.global_rules",
            Self::System => SYSTEM_EXTRA_RULES_PATH,
            Self::Git => "agent.commit_message_system_prompt",
        }
    }
}

/// The rules shown and edited on the page. Before the user configures any
/// rule, an existing hand-written `AGENTS.md` is shown as a single enabled
/// rule, so the first change keeps its content instead of overwriting it.
fn effective_rules(snapshot: &RuleSnapshot) -> Vec<GlobalRuleContent> {
    if let Some(rules) = &snapshot.rules {
        return rules.clone();
    }
    snapshot
        .file
        .content()
        .map(|content| {
            vec![GlobalRuleContent {
                title: None,
                content: content.to_string(),
                enabled: true,
            }]
        })
        .unwrap_or_default()
}

fn snapshot(cx: &App) -> RuleSnapshot {
    UserAgentsMd::global(cx)
        .map(|md| md.snapshot().clone())
        .unwrap_or_default()
}

fn update_global_rules(
    window: &mut Window,
    cx: &mut App,
    mutate: impl FnOnce(&mut Vec<GlobalRuleContent>),
) {
    let Some(md) = UserAgentsMd::global(cx) else {
        return;
    };
    let snapshot = md.snapshot();
    if !snapshot.editable() {
        return;
    }
    let mut rules = effective_rules(snapshot);
    mutate(&mut rules);
    let completion = md.change(snapshot.clone(), GlobalRuleChange::Edit(rules));
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = await_rule_save(completion).await {
                cx.prompt(
                    PromptLevel::Warning,
                    "无法保存用户全局规则",
                    Some(&format!("{error:#}")),
                    &["确定"],
                )
                .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn update_system_extra_rules(
    cx: &App,
    mutate: impl FnOnce(&mut Vec<SystemExtraRuleContent>) -> Result<()> + Send + 'static,
) -> oneshot::Receiver<Result<()>> {
    SettingsStore::global(cx).try_update_settings_file_with_completion(
        <dyn fs::Fs>::global(cx),
        move |settings, _| {
            mutate(
                settings
                    .agent
                    .get_or_insert_default()
                    .system_extra_rules
                    .get_or_insert_default(),
            )
        },
    )
}

async fn await_rule_save(completion: oneshot::Receiver<Result<()>>) -> Result<()> {
    completion.await.context("未收到设置保存结果")?
}

fn update_system_extra_rules_from_list(
    window: &mut Window,
    cx: &mut App,
    mutate: impl FnOnce(&mut Vec<SystemExtraRuleContent>) -> Result<()> + Send + 'static,
) {
    let completion = update_system_extra_rules(cx, mutate);
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = await_rule_save(completion).await {
                cx.prompt(
                    PromptLevel::Warning,
                    "无法保存系统额外规则",
                    Some(&format!("{error:#}")),
                    &["确定"],
                )
                .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn configured_model_families(cx: &App) -> BTreeSet<String> {
    configured_model_providers(cx)
        .into_iter()
        .flat_map(|provider| provider.provided_models(cx))
        .filter_map(|model| model_family(model.id.0.as_ref()))
        .collect()
}

fn model_family_label(family: &str, configured_families: &BTreeSet<String>) -> String {
    let label = match family {
        "gpt" => "GPT",
        "deepseek" => "DeepSeek",
        "claude" => "Claude",
        _ => family,
    };
    if configured_families.contains(family) {
        label.to_string()
    } else {
        format!("{label}（未配置）")
    }
}

fn next_default_rule_title<'a>(titles: impl Iterator<Item = Option<&'a str>>) -> String {
    let used_titles = titles
        .flatten()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .collect::<HashSet<_>>();
    (1usize..)
        .map(|number| format!("规则{number}"))
        .find(|candidate| !used_titles.contains(candidate.as_str()))
        .unwrap_or_else(|| "规则1".to_string())
}

fn rule_preview(content: &str) -> SharedString {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
        .into()
}

pub(crate) fn render_global_rules_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let snapshot = snapshot(cx);
    let locked = !snapshot.editable();
    let user_rows = effective_rules(&snapshot)
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            render_rule_row(
                RuleKind::User,
                index,
                rule.title.as_deref(),
                &rule.content,
                rule.enabled,
                locked,
                Vec::new(),
                cx,
            )
        })
        .collect::<Vec<_>>();
    let configured_families = configured_model_families(cx);
    let system_rows = AgentSettings::get_global(cx)
        .system_extra_rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            let model_chips = match &rule.target {
                SystemExtraRuleTarget::All => vec!["所有模型".to_string()],
                SystemExtraRuleTarget::Families(families) if families.is_empty() => {
                    vec!["未选择模型系列".to_string()]
                }
                SystemExtraRuleTarget::Families(families) => families
                    .iter()
                    .map(|family| model_family_label(family, &configured_families))
                    .collect(),
            };
            render_rule_row(
                RuleKind::System,
                index,
                rule.title.as_deref(),
                &rule.content,
                rule.enabled,
                false,
                model_chips,
                cx,
            )
        })
        .collect::<Vec<_>>();

    v_flex()
        .id("global-rules-page")
        .track_scroll(scroll_handle)
        .size_full()
        .pt_2p5()
        .pb_16()
        .overflow_y_scroll()
        .child(
            v_flex()
                .w_full()
                .px_8()
                .pt_4()
                .gap_2()
                .child(
                    v_flex().child(Label::new(RuleKind::User.title())).child(
                        Label::new(format!(
                            "在此编辑用户全局规则。启用的规则按顺序生成 {}，对所有项目生效。",
                            paths::GLOBAL_AGENTS_FILE_DISPLAY
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
                )
                .child(Divider::horizontal())
                .child(render_file_status(settings_window, &snapshot, cx))
                .when(!matches!(snapshot.file, UserAgentsMdState::Loading) && (snapshot.rules.is_some() || snapshot.file.error().is_none()), |this| this.child(render_rule_list(
                    user_rows,
                    "还没有用户全局规则，点击右上角“添加规则”创建。",
                )))
                .child(
                    v_flex()
                        .pt_4()
                        .child(Label::new("系统内置规则"))
                        .child(Label::new("Git 提交信息提示词始终生效，只能编辑正文。")
                            .size(LabelSize::Small)
                            .color(Color::Muted)),
                )
                .child(Divider::horizontal())
                .child(
                    h_flex()
                        .w_full()
                        .py_2()
                        .justify_between()
                        .child(v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(RuleKind::Git.title()))
                            .child(Label::new(rule_preview(&AgentSettings::get_global(cx).commit_message_system_prompt))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate()))
                        .child(IconButton::new("edit-git-prompt", IconName::Pencil)
                            .icon_size(IconSize::Small)
                            .tab_index(0isize)
                            .tooltip(Tooltip::text("编辑规则"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                open_global_rule_form(this, RuleKind::Git, Some(0), window, cx);
                            }))),
                )
                .child(
                    v_flex()
                        .pt_4()
                        .child(Label::new(RuleKind::System.title()))
                        .child(
                            Label::new("启用的规则会按模型系列添加到内置助手系统提示词的最前面，不写入全局 AGENTS.md。")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .child(Divider::horizontal())
                .child(render_rule_list(
                    system_rows,
                    "还没有系统额外规则，点击右上角“添加规则”创建。",
                )),
        )
        .into_any_element()
}

fn render_file_status(
    settings_window: &SettingsWindow,
    snapshot: &RuleSnapshot,
    cx: &Context<SettingsWindow>,
) -> AnyElement {
    let mut status = v_flex().gap_2();
    if matches!(snapshot.file, UserAgentsMdState::Loading) {
        return status
            .child(Label::new("正在读取 AGENTS.md…"))
            .into_any_element();
    }
    if let Some(error) = snapshot.file.error() {
        return status
            .child(render_form_error(
                format!("无法读取 AGENTS.md：{error}").into(),
            ))
            .into_any_element();
    }
    let Some(md) = UserAgentsMd::global(cx) else {
        return status.into_any_element();
    };
    if let Some(error) = &md.write_error {
        status = status.child(render_form_error(error.clone()));
    }
    if !snapshot.conflict() {
        return status.into_any_element();
    }
    let expanded = settings_window.global_rule_preview_expanded;
    let mut actions = h_flex().gap_2().flex_wrap();
    for (label, detail, adopt) in [
        (
            "采用文件内容",
            "原规则将全部保留并停用。非空文件正文将作为一条新规则启用；文件为空或已删除时不会创建新规则。",
            true,
        ),
        (
            "用规则列表覆盖文件",
            "将用已启用规则的正文替换 AGENTS.md。尚未保留的外部修改将丢失。",
            false,
        ),
    ] {
        let expected = snapshot.clone();
        actions = actions.child(Button::new(label, label).tab_index(0isize).on_click(
            move |_, window, cx| {
                let expected = expected.clone();
                let answer = window.prompt(
                    PromptLevel::Warning,
                    label,
                    Some(detail),
                    &["取消", label],
                    cx,
                );
                window
                    .spawn(cx, async move |cx| {
                        if answer.await? == 1 {
                            let completion = cx.update(|_, cx| {
                                UserAgentsMd::global(cx).context("规则尚未加载").map(|md| {
                                    md.change(
                                        expected,
                                        if adopt {
                                            GlobalRuleChange::AdoptFile
                                        } else {
                                            GlobalRuleChange::OverwriteFile
                                        },
                                    )
                                })
                            })??;
                            if let Err(error) = await_rule_save(completion).await {
                                cx.prompt(
                                    PromptLevel::Warning,
                                    "未能处理规则差异",
                                    Some(&format!("{error:#}")),
                                    &["确定"],
                                )
                                .await?;
                            }
                        }
                        anyhow::Ok(())
                    })
                    .detach_and_log_err(cx);
            },
        ));
    }
    status
        .child(
            Label::new(if md.external_change {
                "AGENTS.md 已在外部修改"
            } else {
                "AGENTS.md 与规则列表不一致"
            })
            .color(Color::Warning),
        )
        .child(Label::new(
            "助手下次读取全局规则时使用文件内容。下方是设置中保存的规则。",
        ))
        .child(
            Button::new(
                "toggle-file-preview",
                if expanded {
                    "收起文件正文"
                } else {
                    "查看当前文件正文"
                },
            )
            .tab_index(0isize)
            .on_click(cx.listener(|this, _, _, cx| {
                this.global_rule_preview_expanded = !this.global_rule_preview_expanded;
                cx.notify();
            })),
        )
        .when(expanded, |this| {
            this.child(match &snapshot.file {
                UserAgentsMdState::Loaded(text) => Label::new(text.clone()),
                UserAgentsMdState::Missing => Label::new("文件已删除或不存在。"),
                _ => Label::new("文件为空。"),
            })
        })
        .child(actions)
        .into_any_element()
}

fn render_rule_list(rows: Vec<AnyElement>, empty_message: &'static str) -> AnyElement {
    if rows.is_empty() {
        Label::new(empty_message)
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element()
    } else {
        v_flex()
            .w_full()
            .children(itertools::intersperse_with(rows.into_iter(), || {
                Divider::horizontal_dashed().into_any_element()
            }))
            .into_any_element()
    }
}

fn render_rule_row(
    kind: RuleKind,
    index: usize,
    title: Option<&str>,
    content: &str,
    enabled: bool,
    locked: bool,
    model_chips: Vec<String>,
    cx: &Context<SettingsWindow>,
) -> AnyElement {
    let path = kind.settings_path();
    let preview = rule_preview(content);
    let explicit_title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(|title| SharedString::from(title.to_string()));
    let (primary_title, secondary_preview) = match explicit_title {
        Some(title) => (title, (!preview.is_empty()).then_some(preview)),
        None => (preview, None),
    };
    h_flex()
        .id((path, index))
        .w_full()
        .py_2()
        .gap_4()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .items_center()
                        .child(div().min_w_0().child(Label::new(primary_title).truncate()))
                        .when(!model_chips.is_empty(), |this| {
                            this.child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .children(model_chips.into_iter().map(Chip::new)),
                            )
                        }),
                )
                .when_some(secondary_preview, |this, preview| {
                    this.child(
                        Label::new(preview)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                }),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_1()
                .child(
                    Switch::new("rule-switch", ToggleState::from(enabled))
                        .tab_index(0isize)
                        .disabled(locked)
                        .on_click(move |state, window, cx| {
                            let enabled = *state == ToggleState::Selected;
                            match kind {
                                RuleKind::User => update_global_rules(window, cx, move |rules| {
                                    if let Some(rule) = rules.get_mut(index) {
                                        rule.enabled = enabled;
                                    }
                                }),
                                RuleKind::Git => unreachable!(),
                                RuleKind::System => {
                                    update_system_extra_rules_from_list(window, cx, move |rules| {
                                        rules.get_mut(index).context("规则已不存在")?.enabled =
                                            enabled;
                                        Ok(())
                                    });
                                }
                            }
                        }),
                )
                .child(
                    IconButton::new("edit-rule", IconName::Pencil)
                        .icon_size(IconSize::Small)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text("编辑规则"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            open_global_rule_form(this, kind, Some(index), window, cx);
                        })),
                )
                .child(
                    IconButton::new("delete-rule", IconName::Trash)
                        .icon_size(IconSize::Small)
                        .tab_index(0isize)
                        .disabled(locked)
                        .tooltip(Tooltip::text("删除规则"))
                        .on_click(move |_, window, cx| match kind {
                            RuleKind::User => update_global_rules(window, cx, move |rules| {
                                if index < rules.len() {
                                    rules.remove(index);
                                }
                            }),
                            RuleKind::Git => unreachable!(),
                            RuleKind::System => {
                                update_system_extra_rules_from_list(window, cx, move |rules| {
                                    anyhow::ensure!(index < rules.len(), "规则已不存在");
                                    rules.remove(index);
                                    Ok(())
                                });
                            }
                        }),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_add_global_rule_button(cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    let settings_window = cx.weak_entity();
    PopoverMenu::new("add-global-rule-menu")
        .trigger(
            Button::new("add-global-rule", "添加规则")
                .tab_index(0_isize)
                .style(ButtonStyle::OutlinedGhost),
        )
        .anchor(gpui::Anchor::TopRight)
        .offset(gpui::Point {
            x: px(0.),
            y: px(2.),
        })
        .menu(move |window, cx| {
            let settings_window = settings_window.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _, cx| {
                for kind in [RuleKind::User, RuleKind::System] {
                    if matches!(kind, RuleKind::User) && !snapshot(cx).editable() {
                        continue;
                    }
                    let settings_window = settings_window.clone();
                    menu = menu.entry(kind.title(), None, move |window, cx| {
                        settings_window
                            .update(cx, |this, cx| {
                                open_global_rule_form(this, kind, None, window, cx);
                            })
                            .log_err();
                    });
                }
                menu
            }))
        })
}

// === Add/edit form ===

/// Editor-backed state for the global rule add/edit form.
pub(crate) struct GlobalRuleForm {
    /// The index of the rule being edited, or `None` when adding a rule.
    index: Option<usize>,
    kind: RuleKind,
    original: Option<RuleSnapshot>,
    title: Entity<Editor>,
    content: Entity<Editor>,
    target: Option<SystemExtraRuleTarget>,
    error: Option<SharedString>,
    saving: bool,
}

fn open_global_rule_form(
    settings_window: &mut SettingsWindow,
    kind: RuleKind,
    index: Option<usize>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let original = matches!(kind, RuleKind::User).then(|| snapshot(cx));
    let (title, content, target) = match kind {
        RuleKind::Git => (
            RuleKind::Git.title().to_string(),
            Some(
                AgentSettings::get_global(cx)
                    .commit_message_system_prompt
                    .clone(),
            ),
            None,
        ),
        RuleKind::User => {
            let rules = effective_rules(&snapshot(cx));
            let rule = index.and_then(|index| rules.get(index));
            let initial_title = rule
                .and_then(|rule| rule.title.as_deref())
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    next_default_rule_title(rules.iter().map(|rule| rule.title.as_deref()))
                });
            (initial_title, rule.map(|rule| rule.content.clone()), None)
        }
        RuleKind::System => {
            let rules = &AgentSettings::get_global(cx).system_extra_rules;
            let rule = index.and_then(|index| rules.get(index));
            let initial_title = rule
                .and_then(|rule| rule.title.as_deref())
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    next_default_rule_title(rules.iter().map(|rule| rule.title.as_deref()))
                });
            (
                initial_title,
                rule.map(|rule| rule.content.clone()),
                Some(rule.map_or_else(
                    || SystemExtraRuleTarget::Families(Vec::new()),
                    |rule| rule.target.clone(),
                )),
            )
        }
    };

    settings_window.global_rule_form = Some(GlobalRuleForm {
        index,
        kind,
        original,
        title: new_input("例如：规则1", Some(&title), window, cx),
        content: new_text_area("使用 Markdown 编写规则内容", content.as_deref(), window, cx),
        target,
        error: None,
        saving: false,
    });

    let action = if index.is_some() { "编辑" } else { "添加" };
    settings_window.push_dynamic_sub_page(
        format!("{action}{}", kind.title()),
        "全局规则",
        Some(kind.settings_path()),
        false,
        render_global_rule_form_page,
        window,
        cx,
    );
}

fn render_title_field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    v_flex()
        .w_full()
        .gap_2()
        .child(
            v_flex()
                .child(
                    h_flex()
                        .gap_0p5()
                        .child(Label::new("标题"))
                        .child(Label::new("*").color(Color::Error)),
                )
                .child(
                    Label::new("必填。用于在全局规则列表中标识这条规则，不会写入提示词正文。")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .min_h_9()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.editor_background)
                .track_focus(&focus_handle)
                .focus(|style| style.border_color(colors.border_focused))
                .child(editor.clone()),
        )
}

fn render_global_rule_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.global_rule_form.as_ref() else {
        return div().into_any_element();
    };

    let blocked = form.original.as_ref().is_some_and(|original| {
        !UserAgentsMd::global(cx)
            .is_some_and(|md| md.snapshot() == original && md.snapshot().editable())
    });
    v_flex()
        .id("global-rule-form-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(
            v_flex()
                .w_full()
                .gap_4()
                .when(!matches!(form.kind, RuleKind::Git), |this| {
                    this.child(render_title_field(&form.title, cx))
                })
                .when_some(form.target.as_ref(), |this, target| {
                    this.child(render_model_family_selection(target, form.saving, cx))
                })
                .child(render_text_area_field(
                    "正文",
                    if matches!(form.kind, RuleKind::Git) {
                        "必填。生成 Git 提交信息时始终使用这段提示词。"
                    } else if form.target.is_some() {
                        "必填。启用且匹配当前模型时，这段内容会添加到系统提示词的最前面。"
                    } else {
                        "必填。启用后，这段内容会合并写入全局 AGENTS.md。"
                    },
                    &form.content,
                    rems(24.),
                    cx,
                ))
                .when_some(form.error.clone(), |this, error| {
                    this.child(render_form_error(error))
                })
                .when(blocked, |this| {
                    this.child(Label::new(
                        "文件或规则状态已变化，暂不能保存。当前草稿已保留。",
                    ))
                })
                .child(render_form_actions(form.saving, blocked, cx)),
        )
        .into_any_element()
}

fn render_model_family_selection(
    target: &SystemExtraRuleTarget,
    saving: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let all = *target == SystemExtraRuleTarget::All;
    let selected = match target {
        SystemExtraRuleTarget::All => &[][..],
        SystemExtraRuleTarget::Families(families) => families.as_slice(),
    };
    let configured = configured_model_families(cx);
    let families = configured.iter().chain(selected).collect::<BTreeSet<_>>();
    let family_switches = families.into_iter().map(|family| {
        let label = model_family_label(family, &configured);
        let checked = selected.contains(family);
        let family = family.clone();
        Switch::new(format!("rule-family-{family}"), checked.into())
            .label(label.clone())
            .aria_label(label)
            .tab_index(0isize)
            .disabled(saving)
            .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                if let Some(form) = &mut this.global_rule_form
                    && let Some(target) = &mut form.target
                {
                    if *target == SystemExtraRuleTarget::All {
                        *target = SystemExtraRuleTarget::Families(Vec::new());
                    }
                    if let SystemExtraRuleTarget::Families(families) = target {
                        if *state == ToggleState::Selected {
                            if !families.contains(&family) {
                                families.push(family.clone());
                            }
                        } else {
                            families.retain(|selected| selected != &family);
                        }
                    }
                    form.error = None;
                    cx.notify();
                }
            }))
    });

    v_flex()
        .gap_1()
        .child(Label::new("适用模型"))
        .child(
            Label::new("选择所有模型，或从模型配置中选择一个或多个系列。")
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(
            h_flex()
                .gap_3()
                .flex_wrap()
                .child(
                    Switch::new("rule-all-models", all.into())
                        .label("所有模型")
                        .aria_label("所有模型")
                        .tab_index(0isize)
                        .disabled(saving)
                        .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                            if let Some(form) = &mut this.global_rule_form {
                                form.target = Some(if *state == ToggleState::Selected {
                                    SystemExtraRuleTarget::All
                                } else {
                                    SystemExtraRuleTarget::Families(Vec::new())
                                });
                                form.error = None;
                                cx.notify();
                            }
                        })),
                )
                .children(family_switches),
        )
}

fn render_form_actions(
    saving: bool,
    blocked: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .justify_end()
        .pt_2()
        .child(
            Button::new("global-rule-form-cancel", "取消")
                .style(ButtonStyle::Subtle)
                .disabled(saving)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.global_rule_form = None;
                    this.pop_sub_page(window, cx);
                })),
        )
        .child(
            Button::new(
                "global-rule-form-save",
                if saving { "保存中…" } else { "保存" },
            )
            .style(ButtonStyle::Filled)
            .disabled(saving || blocked)
            .on_click(cx.listener(|this, _, window, cx| {
                save_global_rule_form(this, window, cx);
            })),
        )
}

fn save_global_rule_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(form) = settings_window.global_rule_form.as_mut() else {
        return;
    };
    if form.saving {
        return;
    }
    let title = form.title.read(cx).text(cx).trim().to_string();
    if title.is_empty() {
        form.error = Some("标题不能为空。".into());
        cx.notify();
        return;
    }
    let content = form.content.read(cx).text(cx).trim().to_string();
    if content.is_empty() {
        form.error = Some("正文不能为空。".into());
        cx.notify();
        return;
    }
    let index = form.index;
    let completion = if matches!(form.kind, RuleKind::Git) {
        SettingsStore::global(cx).try_update_settings_file_with_completion(
            <dyn fs::Fs>::global(cx),
            move |settings, _| {
                settings
                    .agent
                    .get_or_insert_default()
                    .commit_message_system_prompt = Some(content);
                Ok(())
            },
        )
    } else if let Some(target) = form.target.clone() {
        if matches!(&target, SystemExtraRuleTarget::Families(families) if families.is_empty()) {
            form.error = Some("请选择至少一个模型系列，或选择所有模型。".into());
            cx.notify();
            return;
        }

        update_system_extra_rules(cx, move |rules| {
            if let Some(index) = index {
                let rule = rules.get_mut(index).context("规则已不存在")?;
                rule.title = Some(title);
                rule.content = content;
                rule.target = target;
            } else {
                rules.push(SystemExtraRuleContent {
                    title: Some(title),
                    content,
                    enabled: true,
                    target,
                });
            }
            Ok(())
        })
    } else {
        let Some(md) = UserAgentsMd::global(cx) else {
            return;
        };
        if !md.snapshot().editable() || form.original.as_ref() != Some(md.snapshot()) {
            form.error = Some("文件或规则列表已更改。请先核对最新规则；草稿尚未保存。".into());
            cx.notify();
            return;
        }
        let mut rules = effective_rules(md.snapshot());
        if let Some(index) = index {
            let Some(rule) = rules.get_mut(index) else {
                return;
            };
            rule.title = Some(title);
            rule.content = content;
        } else {
            rules.push(GlobalRuleContent {
                title: Some(title),
                content,
                enabled: true,
            });
        }
        md.change(md.snapshot().clone(), GlobalRuleChange::Edit(rules))
    };
    let path = form.kind.settings_path();
    form.error = None;
    form.saving = true;
    let editor = form.content.clone();
    cx.notify();
    cx.spawn_in(window, async move |this, cx| {
        let result = await_rule_save(completion).await;
        this.update_in(cx, |this, window, cx| {
            let still_open = this
                .sub_page_stack
                .last()
                .is_some_and(|page| page.link.json_path == Some(path));
            if !still_open {
                return;
            }
            let Some(form) = this
                .global_rule_form
                .as_mut()
                .filter(|form| form.content == editor)
            else {
                return;
            };
            match result {
                Ok(()) => {
                    this.global_rule_form = None;
                    this.pop_sub_page(window, cx);
                }
                Err(error) => {
                    form.error = Some(format!("无法保存规则：{error:#}").into());
                    form.saving = false;
                    cx.notify();
                }
            }
        })
        .log_err();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_text_is_only_a_list_entry_before_the_list_is_configured() {
        let mut snapshot = RuleSnapshot {
            file: UserAgentsMdState::Loaded("external".into()),
            rules: None,
        };
        let rows = effective_rules(&snapshot);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, "external");
        assert!(rows[0].enabled);
        let rules = vec![GlobalRuleContent {
            title: Some("规则1".into()),
            content: "original".into(),
            enabled: true,
        }];
        snapshot.rules = Some(rules.clone());
        assert!(snapshot.conflict());
        assert_eq!(effective_rules(&snapshot), rules);
        snapshot.rules = Some(Vec::new());
        assert!(effective_rules(&snapshot).is_empty());
    }

    #[test]
    fn test_next_default_rule_title_fills_first_available_number() {
        assert_eq!(next_default_rule_title(std::iter::empty()), "规则1");
        assert_eq!(
            next_default_rule_title([None, Some("   "), Some("自定义标题")].into_iter()),
            "规则1"
        );
        assert_eq!(
            next_default_rule_title([Some("规则1"), Some("规则2")].into_iter()),
            "规则3"
        );
        assert_eq!(
            next_default_rule_title([Some(" 规则2 "), Some("规则3")].into_iter()),
            "规则1"
        );
        assert_eq!(
            next_default_rule_title([Some("规则1"), Some("规则3")].into_iter()),
            "规则2"
        );
    }
}
