use agent_servers::{
    AntigravityModelCatalog, format_quota_reset_time, format_quota_timestamp,
    format_quota_updated_at,
};
use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, WeakEntity};
use language_model::quota::{ProviderQuota, QuotaBucket, QuotaGroup, QuotaRefresh};
use std::{rc::Rc, time::Duration};
use ui::{ButtonLike, CommonAnimationExt, Divider, Indicator, PopoverMenu, Tooltip, prelude::*};

use super::ThreadView;

#[derive(Clone)]
pub enum QuotaSource {
    Antigravity(Option<String>),
    ChatGpt(Entity<ProviderQuota>),
}

struct QuotaDisplay<'a> {
    title: &'static str,
    active: Option<&'a QuotaGroup>,
    groups: &'a [QuotaGroup],
    refreshing: bool,
    error: Option<&'a SharedString>,
}

impl QuotaSource {
    fn display<'a>(&self, cx: &'a App) -> Option<QuotaDisplay<'a>> {
        match self {
            Self::Antigravity(model) => {
                let catalog = AntigravityModelCatalog::try_global(cx)?;
                if !catalog.is_authenticated() {
                    return None;
                }
                let snapshot = catalog.quota();
                Some(QuotaDisplay {
                    title: "Antigravity 配额",
                    active: snapshot.and_then(|quota| quota.group_for_model(model.as_deref())),
                    groups: snapshot.map_or(&[], |quota| quota.groups.as_slice()),
                    refreshing: catalog.is_refreshing_quota(),
                    error: catalog.quota_error(),
                })
            }
            Self::ChatGpt(quota) => {
                let quota = quota.read(cx);
                Some(QuotaDisplay {
                    title: "ChatGPT 配额",
                    active: quota.group(),
                    groups: quota.group().map_or(&[], std::slice::from_ref),
                    refreshing: quota.is_refreshing(),
                    error: quota.error(),
                })
            }
        }
    }

    pub fn settings_menu(
        self,
        can_refresh: bool,
        cx: &App,
        refresh: impl Fn(&mut App) + 'static,
    ) -> Option<AnyElement> {
        let id = match &self {
            Self::Antigravity(_) => ElementId::from("antigravity-settings-quota"),
            Self::ChatGpt(quota) => ("provider-settings-quota", quota.entity_id()).into(),
        };
        let display = self.display(cx)?;
        let (trigger, tooltip) = display.settings_trigger(id.clone());
        let refresh: Rc<dyn Fn(&mut App)> = Rc::new(refresh);
        Some(
            PopoverMenu::new(id)
                .anchor(gpui::Anchor::TopRight)
                .attach(gpui::Anchor::BottomRight)
                .offset(gpui::point(px(0.), px(3.)))
                .animated(true)
                .trigger_with_tooltip(trigger, Tooltip::text(tooltip))
                .menu(move |_, cx| {
                    Some(cx.new(|cx: &mut Context<QuotaPanel>| {
                        match &self {
                            Self::Antigravity(_) => {
                                let catalog = AntigravityModelCatalog::global(cx);
                                cx.observe(&catalog, |_, _, cx| cx.notify()).detach();
                            }
                            Self::ChatGpt(quota) => {
                                cx.observe(quota, |_, _, cx| cx.notify()).detach();
                            }
                        }
                        QuotaPanel {
                            owner: QuotaPanelOwner::Settings {
                                source: self.clone(),
                                refresh: can_refresh.then(|| refresh.clone()),
                            },
                            focus: cx.focus_handle(),
                        }
                    }))
                })
                .into_any_element(),
        )
    }

    fn updated_at(&self, cx: &App) -> Option<String> {
        match self {
            Self::Antigravity(_) => {
                let snapshot = AntigravityModelCatalog::try_global(cx)?.quota()?;
                format_quota_updated_at(&snapshot.updated_at)
            }
            Self::ChatGpt(quota) => quota.read(cx).updated_at().map(format_quota_timestamp),
        }
    }

    pub(super) fn can_refresh(&self, thread: &ThreadView, cx: &App) -> bool {
        match self {
            Self::Antigravity(_) => thread
                .project
                .upgrade()
                .is_some_and(|project| project.read(cx).is_local()),
            Self::ChatGpt(_) => true,
        }
    }

    pub(super) fn refresh_delay(&self, reason: QuotaRefresh, cx: &App) -> Option<Duration> {
        match self {
            Self::Antigravity(_) => {
                AntigravityModelCatalog::try_global(cx)?.quota_refresh_delay(reason)
            }
            Self::ChatGpt(quota) => quota.read(cx).refresh_delay(reason),
        }
    }

    pub(super) fn refresh(&self, thread: &ThreadView, reason: QuotaRefresh, cx: &mut App) {
        match self {
            Self::Antigravity(_) => thread.refresh_antigravity_quota(reason, cx),
            Self::ChatGpt(quota) => quota.update(cx, |quota, cx| quota.refresh(reason, cx)),
        }
    }
}

impl QuotaDisplay<'_> {
    fn settings_trigger(&self, id: ElementId) -> (ButtonLike, String) {
        let mut tooltip = self.title.to_owned();
        if self.refreshing {
            tooltip.push_str(" · 正在刷新…");
        } else if self.error.is_some() {
            tooltip.push_str(" · 获取失败，点击查看详情");
        }
        let mut all_groups_exhausted = !self.groups.is_empty();
        let mut lowest_remaining = 1.0_f64;
        for group in self.groups {
            let remaining = group.min_remaining_fraction().unwrap_or(1.0);
            all_groups_exhausted &= remaining <= 0.0;
            lowest_remaining = lowest_remaining.min(remaining);
            let usage = group
                .ordered_buckets()
                .map(|bucket| format!("{} {}%", bucket.window.short_label(), bucket.used_percent()))
                .collect::<Vec<_>>()
                .join(" · ");
            tooltip.push_str(&format!("\n{} 已用：{usage}", group.name));
        }

        let warning = quota_warning(lowest_remaining).filter(|_| !all_groups_exhausted);
        let label = if all_groups_exhausted {
            Label::new("配额已耗尽").color(Color::Error)
        } else {
            Label::new("配额")
        };
        let icon = if self.refreshing {
            loading_icon(IconSize::XSmall)
        } else {
            let icon = if self.error.is_some() {
                Icon::new(IconName::Warning).color(Color::Warning)
            } else {
                Icon::new(IconName::Clock).color(Color::Muted)
            };
            icon.size(IconSize::XSmall).into_any_element()
        };
        let trigger = ButtonLike::new((id, "trigger"))
            .style(ButtonStyle::Subtle)
            .tab_index(0isize)
            .aria_label(tooltip.clone())
            .child(
                h_flex()
                    .gap_1()
                    .child(icon)
                    .child(label.size(LabelSize::Small))
                    .when_some(warning, |row, color| {
                        row.child(Indicator::dot().color(color))
                    }),
            );
        (trigger, tooltip)
    }
}

enum QuotaPanelOwner {
    Thread(WeakEntity<ThreadView>),
    Settings {
        source: QuotaSource,
        refresh: Option<Rc<dyn Fn(&mut App)>>,
    },
}

pub(super) struct QuotaPanel {
    owner: QuotaPanelOwner,
    focus: FocusHandle,
}

impl QuotaPanel {
    pub(super) fn new(owner: WeakEntity<ThreadView>, cx: &mut Context<Self>) -> Self {
        Self {
            owner: QuotaPanelOwner::Thread(owner),
            focus: cx.focus_handle(),
        }
    }

    fn source(&self, cx: &App) -> Option<(QuotaSource, bool)> {
        match &self.owner {
            QuotaPanelOwner::Thread(owner) => {
                let owner = owner.upgrade()?;
                let thread = owner.read(cx);
                let source = thread.active_quota_source(cx)?;
                let can_refresh = source.can_refresh(thread, cx);
                Some((source, can_refresh))
            }
            QuotaPanelOwner::Settings { source, refresh } => {
                Some((source.clone(), refresh.is_some()))
            }
        }
    }

    fn refresh(&self, cx: &mut App) {
        match &self.owner {
            QuotaPanelOwner::Thread(owner) => {
                if let Some(owner) = owner.upgrade() {
                    owner.update(cx, |thread, cx| {
                        if let Some(source) = thread.active_quota_source(cx) {
                            source.refresh(thread, QuotaRefresh::Manual, cx);
                        }
                    });
                }
            }
            QuotaPanelOwner::Settings { refresh, .. } => {
                if let Some(refresh) = refresh {
                    refresh(cx);
                }
            }
        }
    }

    pub(super) fn trigger(
        source: &QuotaSource,
        expanded: bool,
        cx: &App,
    ) -> Option<(ButtonLike, String)> {
        let display = source.display(cx)?;
        let title = display.title;
        let group = display.active;
        let primary = group.and_then(primary_bucket);
        let weekly = group.and_then(QuotaGroup::weekly_bucket);

        let button = ButtonLike::new("subscription-quota-trigger")
            .tab_index(0_isize)
            .style(ButtonStyle::Subtle)
            .size(ButtonSize::None)
            .height(rems_from_px(24.).into())
            .toggle_state(expanded)
            .aria_expanded(expanded);

        let Some(bucket) = primary else {
            let text = if display.refreshing {
                "获取配额…"
            } else {
                "配额"
            };
            let tooltip = if display.refreshing {
                format!("正在获取 {title}…")
            } else {
                format!("查看 {title}")
            };
            return Some((
                button.aria_label(title).child(
                    h_flex()
                        .id("subscription-quota-pill")
                        .px_1p5()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(IconName::Clock)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(text)
                                .size(LabelSize::Small)
                                .line_height_style(LineHeightStyle::UiLabel)
                                .color(Color::Muted),
                        ),
                ),
                tooltip,
            ));
        };

        let percent = format!("{}%", bucket.used_percent());
        let weekly_warning = weekly
            .filter(|weekly_bucket| weekly_bucket.window != bucket.window)
            .and_then(|weekly_bucket| quota_warning(weekly_bucket.remaining_fraction))
            .map(|color| color.color(cx));

        let mut summary = format!("{}已用 {percent}", bucket.window.label());
        if let Some(weekly_bucket) =
            weekly.filter(|weekly_bucket| weekly_bucket.window != bucket.window)
        {
            summary.push_str(&format!(
                " · {}已用 {}%",
                weekly_bucket.window.label(),
                weekly_bucket.used_percent()
            ));
        }
        let aria_label = format!("{title}，{summary}");
        let tooltip = format!("{title} · {summary}");

        let meter = h_flex()
            .id("subscription-quota-pill")
            .px_1p5()
            .gap_1()
            .items_center()
            .child(
                Icon::new(IconName::Clock)
                    .size(IconSize::XSmall)
                    .color(quota_color(bucket, Color::Muted)),
            )
            .child(
                h_flex()
                    .gap(px(3.))
                    .items_center()
                    .child(
                        Label::new(bucket.window.short_label().to_owned())
                            .size(LabelSize::Small)
                            .line_height_style(LineHeightStyle::UiLabel)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(percent)
                            .size(LabelSize::Small)
                            .line_height_style(LineHeightStyle::UiLabel)
                            .color(quota_color(bucket, Color::Default)),
                    ),
            )
            .when_some(weekly_warning, |row, warning_color| {
                row.child(div().size(px(4.)).rounded_full().bg(warning_color))
            });

        Some((button.aria_label(aria_label).child(meter), tooltip))
    }
}

impl Focusable for QuotaPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for QuotaPanel {}

fn primary_bucket(group: &QuotaGroup) -> Option<&QuotaBucket> {
    group
        .five_hour_bucket()
        .or_else(|| group.weekly_bucket())
        .or_else(|| group.buckets.first())
}

fn quota_warning(remaining: f64) -> Option<Color> {
    if remaining <= 0.05 {
        Some(Color::Error)
    } else if remaining <= 0.20 {
        Some(Color::Warning)
    } else {
        None
    }
}

fn quota_color(bucket: &QuotaBucket, normal: Color) -> Color {
    quota_warning(bucket.remaining_fraction).unwrap_or(normal)
}

fn loading_icon(size: IconSize) -> AnyElement {
    Icon::new(IconName::LoadCircle)
        .size(size)
        .color(Color::Muted)
        .with_rotate_animation(2)
        .into_any_element()
}

fn usage_bar(bucket: &QuotaBucket, height: Pixels, cx: &App) -> Div {
    div()
        .w_full()
        .h(height)
        .flex_none()
        .rounded_full()
        .overflow_hidden()
        .bg(cx.theme().colors().text.opacity(0.12))
        .child(
            div()
                .h_full()
                .w(relative(bucket.used_fraction.clamp(0.0, 1.0) as f32))
                .rounded_full()
                .bg(quota_color(bucket, Color::Success).color(cx)),
        )
}

fn bucket_row(bucket: &QuotaBucket, compact: bool, cx: &App) -> Div {
    let mut reset = bucket
        .reset_time
        .as_deref()
        .and_then(format_quota_reset_time)
        .map(|(countdown, local_time)| {
            h_flex()
                .id(format!("quota-reset-{}", bucket.id))
                .gap_1()
                .tooltip(Tooltip::text(format!("重置时间：{local_time}")))
                .child(
                    Icon::new(IconName::Clock)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(countdown)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        });
    let mut window_details = h_flex()
        .min_w_0()
        .child(Label::new(bucket.window.label().to_owned()).size(LabelSize::Small));
    if compact {
        window_details = window_details.flex_wrap().gap_1p5().children(reset.take());
    }

    let row = v_flex().w_full().child(
        h_flex()
            .justify_between()
            .gap_1()
            .child(window_details)
            .child(
                Label::new(format!("已用 {}%", bucket.used_percent()))
                    .size(LabelSize::Small)
                    .weight(FontWeight::MEDIUM)
                    .color(quota_color(bucket, Color::Default)),
            ),
    );
    if compact {
        row.gap(px(2.)).child(usage_bar(bucket, px(4.), cx))
    } else {
        row.gap_1()
            .child(usage_bar(bucket, px(6.), cx))
            .children(reset)
    }
}

fn group_section(group: &QuotaGroup, active: bool, compact: bool, cx: &App) -> Div {
    let buckets = group.ordered_buckets();
    let section = if compact {
        v_flex().gap_1p5()
    } else {
        v_flex().gap_2()
    };
    section
        .w_full()
        .flex_none()
        .child(
            h_flex()
                .gap_2()
                .child(Label::new(group.name.clone()).weight(FontWeight::SEMIBOLD))
                .when(active, |row| {
                    row.child(
                        div()
                            .rounded_full()
                            .px_1p5()
                            .bg(cx.theme().colors().text_accent.opacity(0.12))
                            .child(
                                Label::new("当前")
                                    .size(LabelSize::Small)
                                    .color(Color::Accent),
                            ),
                    )
                }),
        )
        .children(buckets.map(|bucket| bucket_row(bucket, compact, cx)))
}

impl Render for QuotaPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((source, can_refresh)) = self.source(cx) else {
            return div().into_any_element();
        };
        let Some(display) = source.display(cx) else {
            return div().into_any_element();
        };
        let refreshing = display.refreshing;
        let error = display.error;
        let updated = source.updated_at(cx);
        let compact = matches!(self.owner, QuotaPanelOwner::Settings { .. });
        let mut body = if compact {
            v_flex().w_full().gap_1p5()
        } else {
            v_flex().w_full().gap_3()
        };
        if let Some(error) = error {
            body = body.child(
                Label::new(error.clone())
                    .size(LabelSize::Small)
                    .color(Color::Error),
            );
        }
        let active = display.active.filter(|_| !compact);
        let mut groups = display
            .groups
            .iter()
            .filter(|group| active.is_none_or(|active| group.name != active.name));
        if let Some(first) = active.or_else(|| groups.next()) {
            body = body.child(group_section(first, active.is_some(), compact, cx));
            for group in groups {
                body = body
                    .child(Divider::horizontal())
                    .child(group_section(group, false, compact, cx));
            }
        } else if error.is_none() {
            let text = if refreshing {
                "正在获取配额…"
            } else if !can_refresh {
                "请在本地项目中登录 Antigravity 后刷新。"
            } else {
                "暂无配额数据，请点击右上角刷新。"
            };
            body = body.child(Label::new(text).size(LabelSize::Small).color(Color::Muted));
        }

        let header = h_flex()
            .gap_1()
            .flex_none()
            .child(Label::new(display.title).weight(FontWeight::SEMIBOLD))
            .child(div().flex_1())
            .child(
                ButtonLike::new("refresh-subscription-quota-panel")
                    .aria_label("刷新配额")
                    .tab_index(0isize)
                    .disabled(refreshing || !can_refresh)
                    .tooltip(Tooltip::text(if refreshing {
                        "正在刷新配额…"
                    } else if can_refresh {
                        "刷新配额"
                    } else {
                        "请在本地项目中登录 Antigravity 后刷新"
                    }))
                    .child(if refreshing {
                        loading_icon(IconSize::Small)
                    } else {
                        Icon::new(IconName::RotateCw)
                            .size(IconSize::Small)
                            .color(if can_refresh {
                                Color::Muted
                            } else {
                                Color::Disabled
                            })
                            .into_any_element()
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                IconButton::new("close-subscription-quota", IconName::Close)
                    .aria_label("关闭")
                    .tab_index(0isize)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("关闭"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            );
        let status = if refreshing {
            Some("正在刷新…".to_owned())
        } else {
            updated.map(|time| format!("更新于 {time}"))
        };

        let panel = if compact {
            v_flex().w(rems(18.)).p_2().gap_1p5()
        } else {
            v_flex().w(rems(23.)).p_3().gap_2p5()
        };
        panel
            .id("subscription-quota-panel")
            .occlude()
            .elevation_2(cx)
            .rounded(px(10.))
            .max_w(vw(0.95, window))
            .max_h(vh(0.8, window))
            .track_focus(&self.focus)
            .on_mouse_down_out(cx.listener(|_, _: &gpui::MouseDownEvent, _, cx| {
                cx.emit(DismissEvent);
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.stop_propagation();
                cx.emit(DismissEvent);
            }))
            .child(header)
            .child(Divider::horizontal())
            .child(body.id("quota-groups").min_h_0().overflow_y_scroll())
            .when_some(status, |panel, status| {
                panel.child(
                    h_flex().flex_none().child(
                        Label::new(status)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .into_any_element()
    }
}
