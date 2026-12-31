use anyhow::Result;
use gpui::{App, Context, SharedString, Task};
use gpui_util::ResultExt as _;
use std::time::{Duration, Instant, SystemTime};

pub const QUOTA_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const QUOTA_TURN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QuotaRefresh {
    Manual,
    Visible,
    TurnCompleted,
}

impl QuotaRefresh {
    pub fn delay(self, cache_age: Option<Duration>, last_attempt: Option<Instant>) -> Duration {
        if self == Self::Manual {
            return Duration::ZERO;
        }
        // After a restart the persisted snapshot is the only record of the previous read.
        let cooldown = last_attempt
            .map(|time| time.elapsed())
            .or(cache_age)
            .map(|age| QUOTA_TURN_INTERVAL.saturating_sub(age))
            .unwrap_or_default();
        if self == Self::TurnCompleted {
            return cooldown;
        }
        let until_stale = cache_age
            .map(|age| QUOTA_REFRESH_INTERVAL.saturating_sub(age))
            .unwrap_or_default();
        until_stale.max(cooldown)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaWindow {
    FiveHour,
    Weekly,
    Other(String),
}

impl QuotaWindow {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("week")
            || lower.contains("7d")
            || lower.contains("7 day")
            || lower.contains("7-day")
        {
            Self::Weekly
        } else if lower.contains("five hour")
            || lower.contains("5 hour")
            || lower.contains("5-hour")
            || lower.contains("5h")
        {
            Self::FiveHour
        } else {
            Self::Other(trimmed.to_owned())
        }
    }

    pub fn is_five_hour(&self) -> bool {
        matches!(self, Self::FiveHour)
    }

    pub fn is_weekly(&self) -> bool {
        matches!(self, Self::Weekly)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::FiveHour => "5 小时",
            Self::Weekly => "7 天",
            Self::Other(label) => label.as_str(),
        }
    }

    pub fn short_label(&self) -> &str {
        match self {
            Self::FiveHour => "5h",
            Self::Weekly => "7d",
            Self::Other(label) => label.as_str(),
        }
    }

    pub fn canonical_slug(&self) -> &str {
        match self {
            Self::FiveHour => "5h",
            Self::Weekly => "weekly",
            Self::Other(label) => label.as_str(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QuotaBucket {
    pub id: String,
    pub name: String,
    pub window: QuotaWindow,
    pub remaining_fraction: f64,
    pub used_fraction: f64,
    pub reset_time: Option<String>,
}

impl QuotaBucket {
    pub fn remaining_percent(&self) -> u8 {
        (self.remaining_fraction.clamp(0.0, 1.0) * 100.0).round() as u8
    }

    pub fn used_percent(&self) -> u8 {
        (self.used_fraction.clamp(0.0, 1.0) * 100.0).round() as u8
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QuotaGroup {
    pub name: String,
    pub description: Option<String>,
    pub buckets: Vec<QuotaBucket>,
}

impl QuotaGroup {
    pub fn five_hour_bucket(&self) -> Option<&QuotaBucket> {
        self.buckets
            .iter()
            .find(|bucket| bucket.window.is_five_hour())
    }

    pub fn weekly_bucket(&self) -> Option<&QuotaBucket> {
        self.buckets.iter().find(|bucket| bucket.window.is_weekly())
    }

    pub fn ordered_buckets(&self) -> impl Iterator<Item = &QuotaBucket> {
        self.five_hour_bucket()
            .into_iter()
            .chain(self.weekly_bucket())
            .chain(
                self.buckets
                    .iter()
                    .filter(|bucket| !bucket.window.is_five_hour() && !bucket.window.is_weekly()),
            )
    }

    pub fn min_remaining_fraction(&self) -> Option<f64> {
        self.buckets
            .iter()
            .filter(|bucket| bucket.window.is_five_hour() || bucket.window.is_weekly())
            .map(|bucket| bucket.remaining_fraction)
            .chain(self.buckets.iter().map(|bucket| bucket.remaining_fraction))
            .fold(None, |current: Option<f64>, value| {
                Some(current.map_or(value, |existing| existing.min(value)))
            })
    }
}

pub struct ProviderQuota {
    fetch: Box<dyn Fn(&mut App) -> Task<Result<QuotaGroup>>>,
    snapshot: Option<(SystemTime, QuotaGroup)>,
    last_attempt: Option<Instant>,
    refresh_task: Option<Task<()>>,
    error: Option<SharedString>,
}

impl ProviderQuota {
    pub fn new(fetch: impl Fn(&mut App) -> Task<Result<QuotaGroup>> + 'static) -> Self {
        Self {
            fetch: Box::new(fetch),
            snapshot: None,
            last_attempt: None,
            refresh_task: None,
            error: None,
        }
    }

    pub fn group(&self) -> Option<&QuotaGroup> {
        self.snapshot.as_ref().map(|(_, group)| group)
    }

    pub fn updated_at(&self) -> Option<SystemTime> {
        self.snapshot.as_ref().map(|(time, _)| *time)
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn is_refreshing(&self) -> bool {
        self.refresh_task.is_some()
    }

    pub fn refresh_delay(&self, reason: QuotaRefresh) -> Option<Duration> {
        if self.is_refreshing() {
            return None;
        }
        if self.error.is_some() && reason != QuotaRefresh::Manual {
            return Some(QUOTA_REFRESH_INTERVAL.saturating_sub(self.last_attempt?.elapsed()));
        }
        let age = self.updated_at().and_then(|time| time.elapsed().ok());
        Some(reason.delay(age, self.last_attempt))
    }

    pub fn refresh(&mut self, reason: QuotaRefresh, cx: &mut Context<Self>) {
        if self.refresh_delay(reason) != Some(Duration::ZERO) {
            return;
        }
        self.last_attempt = Some(Instant::now());
        self.error = None;
        let request = (self.fetch)(cx);
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |quota, cx| {
                quota.refresh_task = None;
                match result {
                    Ok(group) => quota.snapshot = Some((SystemTime::now(), group)),
                    Err(error) => quota.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}
