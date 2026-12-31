use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, SecondsFormat, TimeZone as _, Utc};
pub use language_model::quota::{
    QuotaBucket as AntigravityQuotaBucket, QuotaGroup as AntigravityQuotaGroup,
    QuotaWindow as AntigravityQuotaWindow,
};
use project::agent_server_store::AgentServerCommand;
use std::{fs, io::Write, path::PathBuf, sync::Mutex};

const MAX_USAGE_JSON_BYTES: usize = 1024 * 1024;
const MAX_USAGE_GROUPS: usize = 64;
const MAX_USAGE_BUCKETS_PER_GROUP: usize = 64;

const AGENT: &str = "---
name: weft
description: Weft workspace agent
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
tools: []
---
Use only the tools supplied by the weft MCP server. The workspace roots are supplied by Weft, not the runtime working directory.
";

pub(crate) fn home() -> PathBuf {
    paths::ai_dir().join("antigravity")
}

// Don't let the CLI rediscover the project's .agents, rules, hooks or MCP servers.
pub(crate) fn workspace() -> PathBuf {
    home().join("workspace")
}

pub(crate) fn prepare_home() -> Result<()> {
    // The settings probe and the first conversation can start concurrently.
    static PREPARING: Mutex<()> = Mutex::new(());
    let _guard = PREPARING.lock().map_err(|_| anyhow::anyhow!("Antigravity 目录初始化中断"))?;
    let root = home();
    for path in [
        root.clone(),
        root.join("config"),
        root.join("config/agents"),
        root.join("config/agents/weft"),
        workspace(),
        root.join("antigravity-cli"),
    ] {
        fs::create_dir_all(&path)
            .with_context(|| format!("无法创建 Antigravity 独立目录 {}", path.display()))?;
        let metadata = fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            ensure!(metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "Antigravity 目录不能重定向：{}", path.display());
        }
        ensure!(metadata.is_dir(), "Antigravity 独立目录不能是链接：{}", path.display());
    }
    let path = root.join("config/agents/weft/agent.md");
    if path.try_exists()? {
        ensure!(fs::symlink_metadata(&path)?.is_file() && fs::read_to_string(&path)? == AGENT,
            "Weft 专用 Agent 定义已被修改，请移走 {} 后重试", path.display());
    } else {
        fs::File::create_new(&path)?.write_all(AGENT.as_bytes())?;
    }
    Ok(())
}

pub(crate) fn configure_command(command: &mut AgentServerCommand, login: bool) -> Result<()> {
    let root = home();
    let root = root.to_str().context("Antigravity 配置路径不是有效 UTF-8")?;
    let mut flags = vec![("--gemini-dir", root), ("--app-data-dir", "antigravity-cli")];
    if !login {
        flags.push(("--agent", "weft"));
    }
    let mut args = std::mem::take(&mut command.args).into_iter();
    if !login {
        ensure!(args.next().as_deref() == Some("acp"), "请使用支持 agy acp --agent 的官方 Antigravity CLI");
        command.args.extend(["acp".into(), "--process-per-session".into()]);
    }
    while let Some(arg) = args.next() {
        let (name, value) = arg.split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
        if let Some((_, expected)) = flags.iter().find(|(key, _)| *key == name) {
            let supplied = value.map(str::to_owned).or_else(|| args.next());
            ensure!(supplied.as_deref() == Some(*expected), "Antigravity 纯净模式不兼容参数 {name}");
        } else if !login && name == "--process-per-session" {
            ensure!(value.is_none_or(|v| v == "true"), "Antigravity 纯净模式需要 --process-per-session");
        } else {
            ensure!(login && !matches!(name, "--" | "--agent" | "--include-default-customizations" | "--add-dir" | "--remote-agent"),
                "Antigravity 纯净模式不兼容参数 {name}，请检查官方 CLI 的启动配置");
            command.args.push(arg);
        }
    }
    for (key, value) in flags {
        command.args.extend([key.to_owned(), value.to_owned()]);
    }
    command.env.get_or_insert_with(Default::default).insert("GEMINI_HOME".into(), root.to_owned());
    Ok(())
}

pub(crate) fn configure_usage_cli_command(command: &mut AgentServerCommand) -> Result<()> {
    let root = home();
    let root = root.to_str().context("Antigravity 配置路径不是有效 UTF-8")?;
    ensure!(
        command.args.first().map(String::as_str) == Some("acp"),
        "请使用支持 agy usage --json 的官方 Antigravity CLI"
    );
    // The root CLI only accepts underscored flags, unlike the `acp` subcommand.
    command.args = vec![
        "--gemini_dir".into(),
        root.to_owned(),
        "--app_data_dir".into(),
        "antigravity-cli".into(),
        "usage".into(),
        "--json".into(),
    ];
    command
        .env
        .get_or_insert_with(Default::default)
        .insert("GEMINI_HOME".into(), root.to_owned());
    Ok(())
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AntigravityQuotaSnapshot {
    pub updated_at: String,
    pub summary_description: Option<String>,
    pub groups: Vec<AntigravityQuotaGroup>,
}

impl AntigravityQuotaSnapshot {
    pub fn group_for_model(&self, model_id: Option<&str>) -> Option<&AntigravityQuotaGroup> {
        if let Some(model_id) = model_id.map(str::trim).filter(|value| !value.is_empty()) {
            let lower = model_id.to_ascii_lowercase();
            if lower.contains("gemini") {
                if let Some(group) = self
                    .groups
                    .iter()
                    .find(|group| group.name.to_ascii_lowercase().contains("gemini"))
                {
                    return Some(group);
                }
            } else if lower.contains("claude")
                || lower.contains("gpt")
                || lower.contains("opus")
                || lower.contains("sonnet")
                || lower.contains("haiku")
                || lower.starts_with("o1")
                || lower.starts_with("o3")
                || lower.starts_with("o4")
            {
                if let Some(group) = self.groups.iter().find(|group| {
                    let group_lower = group.name.to_ascii_lowercase();
                    group_lower.contains("claude")
                        || group_lower.contains("gpt")
                        || group_lower.contains("third")
                        || group_lower.contains("assistant")
                }) {
                    return Some(group);
                }
            }
        }

        self.groups
            .iter()
            .min_by(|left, right| {
                let left_min = left.min_remaining_fraction().unwrap_or(1.0);
                let right_min = right.min_remaining_fraction().unwrap_or(1.0);
                left_min.total_cmp(&right_min)
            })
            .or_else(|| self.groups.first())
    }
}

pub fn format_quota_reset_time(reset_time: &str) -> Option<(String, String)> {
    format_quota_reset_time_at(reset_time, Utc::now())
}

fn format_quota_reset_time_at(reset_time: &str, now: DateTime<Utc>) -> Option<(String, String)> {
    let parsed = DateTime::parse_from_rfc3339(reset_time.trim())
        .ok()?
        .with_timezone(&Utc);
    let local_time = parsed
        .with_timezone(&Local)
        .format("%m/%d %H:%M")
        .to_string();
    let remaining_seconds = (parsed - now).num_seconds();
    if remaining_seconds <= 0 {
        return Some(("即将重置".to_owned(), local_time));
    }
    let total_minutes = (remaining_seconds + 59) / 60;
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes % (24 * 60)) / 60;
    let minutes = total_minutes % 60;
    let countdown = if days > 0 && hours > 0 {
        format!("{days}天{hours}小时后")
    } else if days > 0 {
        format!("{days}天后")
    } else if hours > 0 && minutes > 0 {
        format!("{hours}小时{minutes}分后")
    } else if hours > 0 {
        format!("{hours}小时后")
    } else {
        format!("{}分钟后", minutes.max(1))
    };
    Some((format!("{countdown}重置"), local_time))
}

pub fn format_quota_updated_at(updated_at: &str) -> Option<String> {
    let parsed = DateTime::parse_from_rfc3339(updated_at.trim()).ok()?;
    Some(format_quota_timestamp(parsed.into()))
}

pub fn format_quota_timestamp(updated_at: std::time::SystemTime) -> String {
    let parsed = DateTime::<Local>::from(updated_at);
    if parsed.date_naive() == Local::now().date_naive() {
        parsed.format("%H:%M:%S").to_string()
    } else {
        parsed.format("%m/%d %H:%M").to_string()
    }
}

fn sanitize_usage_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

fn canonical_bucket_id(group_name: &str, window: &AntigravityQuotaWindow) -> String {
    let lower = group_name.trim().to_ascii_lowercase();
    let prefix = if lower.contains("gemini") {
        "gemini"
    } else if lower.contains("claude")
        || lower.contains("gpt")
        || lower.contains("assistant")
        || lower.contains("third")
    {
        "3p"
    } else {
        "quota"
    };
    let slug = window.canonical_slug();
    if slug.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}-{slug}")
    }
}

fn timezone_abbreviation_offset_seconds(abbreviation: &str) -> Option<i32> {
    match abbreviation {
        "UTC" | "GMT" => Some(0),
        "PST" => Some(-8 * 3600),
        "PDT" | "MST" => Some(-7 * 3600),
        "MDT" => Some(-6 * 3600),
        "CDT" | "EST" => Some(-5 * 3600),
        "EDT" => Some(-4 * 3600),
        "CET" | "BST" => Some(3600),
        "CEST" => Some(2 * 3600),
        "IST" => Some(5 * 3600 + 30 * 60),
        "SGT" | "HKT" | "CST" => Some(8 * 3600),
        "JST" | "KST" => Some(9 * 3600),
        "AEST" => Some(10 * 3600),
        "AEDT" => Some(11 * 3600),
        _ => None,
    }
}

fn parse_naive_date_time(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S"))
        .ok()
}

fn parse_acp_usage_reset_time(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(
            parsed
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        );
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 3 {
        let datetime_part = format!("{} {}", parts[0], parts[1]);
        let naive = parse_naive_date_time(&datetime_part)?;
        let abbreviation = parts[2].to_ascii_uppercase();
        if let Some(offset_seconds) = timezone_abbreviation_offset_seconds(&abbreviation)
            && let Some(offset) = FixedOffset::east_opt(offset_seconds)
            && let Some(resolved) = offset.from_local_datetime(&naive).single()
        {
            return Some(
                resolved
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
            );
        }
        return Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|resolved| {
                resolved
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Secs, true)
            });
    }
    if parts.len() == 2 {
        let naive = parse_naive_date_time(trimmed)?;
        return Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|resolved| {
                resolved
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Secs, true)
            });
    }
    None
}

fn parse_reset_suffix(after_percent: &str) -> Option<String> {
    let trimmed = after_percent.trim();
    let inner = trimmed.strip_prefix('(')?.strip_suffix(')')?.trim();
    let lower = inner.to_ascii_lowercase();
    let rest = if lower.starts_with("resets") {
        inner.get(6..)?.trim()
    } else {
        return None;
    };
    parse_acp_usage_reset_time(rest)
}

pub(crate) fn parse_acp_usage_markdown(
    markdown: &str,
    now: DateTime<Utc>,
) -> Option<AntigravityQuotaSnapshot> {
    if markdown.trim().is_empty() {
        return None;
    }

    let mut in_quota = false;
    let mut groups: Vec<AntigravityQuotaGroup> = Vec::new();
    let mut current_group_index: Option<usize> = None;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim().to_ascii_lowercase();
            in_quota = heading == "quota" || heading.starts_with("quota ");
            current_group_index = None;
            continue;
        }
        if !in_quota {
            continue;
        }
        let Some(item) = trimmed.strip_prefix('-').map(str::trim) else {
            continue;
        };
        if let Some(group_name) = item
            .strip_prefix("**")
            .and_then(|value| value.strip_suffix("**"))
            .map(|value| sanitize_usage_text(value, 128))
            .filter(|value| !value.is_empty())
        {
            groups.push(AntigravityQuotaGroup {
                name: group_name,
                description: None,
                buckets: Vec::new(),
            });
            current_group_index = Some(groups.len() - 1);
            continue;
        }
        let Some(group_index) = current_group_index else {
            continue;
        };
        let Some((bucket_name_raw, value_raw)) = item.split_once(':') else {
            continue;
        };
        let Some((percent_raw, after_percent)) = value_raw.split_once('%') else {
            continue;
        };
        let Ok(percent) = percent_raw.trim().parse::<f64>() else {
            continue;
        };
        if !percent.is_finite() {
            continue;
        }
        let remaining = (percent / 100.0).clamp(0.0, 1.0);
        let used = (1.0 - remaining).max(0.0);
        let bucket_name = sanitize_usage_text(bucket_name_raw, 128);
        if bucket_name.is_empty() {
            continue;
        }
        let window = AntigravityQuotaWindow::parse(&bucket_name);
        let reset_time = parse_reset_suffix(after_percent);
        let group = &mut groups[group_index];
        let bucket_id = canonical_bucket_id(&group.name, &window);
        group.buckets.push(AntigravityQuotaBucket {
            id: bucket_id,
            name: bucket_name,
            window,
            remaining_fraction: remaining,
            used_fraction: used,
            reset_time,
        });
    }

    groups.retain(|group| !group.buckets.is_empty());
    if groups.is_empty() {
        return None;
    }

    Some(AntigravityQuotaSnapshot {
        updated_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        summary_description: None,
        groups,
    })
}

#[derive(serde::Deserialize)]
struct RawUsageOutput {
    #[serde(default)]
    status: String,
    #[serde(default)]
    command: RawUsageCommand,
}

#[derive(Default, serde::Deserialize)]
struct RawUsageCommand {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: RawUsageData,
}

#[derive(Default, serde::Deserialize)]
struct RawUsageData {
    #[serde(default)]
    description: String,
    #[serde(default)]
    groups: Vec<RawUsageGroup>,
}

#[derive(serde::Deserialize)]
struct RawUsageGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    buckets: Vec<RawUsageBucket>,
}

#[derive(serde::Deserialize)]
struct RawUsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    window: String,
    #[serde(default)]
    disabled: bool,
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: String,
}

pub(crate) fn parse_cli_usage_json(
    bytes: &[u8],
    now: DateTime<Utc>,
) -> Result<AntigravityQuotaSnapshot> {
    ensure!(!bytes.is_empty(), "Antigravity usage 输出为空");
    ensure!(
        bytes.len() <= MAX_USAGE_JSON_BYTES,
        "Antigravity usage 输出超过 {} 字节限制",
        MAX_USAGE_JSON_BYTES
    );

    let raw: RawUsageOutput =
        serde_json::from_slice(bytes).context("无法解析 Antigravity usage JSON 输出")?;
    let status = raw.status.trim();
    if !status.is_empty()
        && !status.eq_ignore_ascii_case("SUCCESS")
        && !status.eq_ignore_ascii_case("ok")
    {
        anyhow::bail!(
            "Antigravity usage 返回异常状态：{}",
            sanitize_usage_text(status, 64)
        );
    }
    let command_name = raw.command.name.trim();
    if !command_name.is_empty() && !command_name.eq_ignore_ascii_case("usage") {
        anyhow::bail!(
            "Antigravity usage 返回异常命令：{}",
            sanitize_usage_text(command_name, 64)
        );
    }
    ensure!(
        raw.command.data.groups.len() <= MAX_USAGE_GROUPS,
        "Antigravity usage 分组数量超出上限"
    );

    let mut groups = Vec::with_capacity(raw.command.data.groups.len());
    for raw_group in raw.command.data.groups {
        ensure!(
            raw_group.buckets.len() <= MAX_USAGE_BUCKETS_PER_GROUP,
            "Antigravity usage 分组配额桶数量超出上限"
        );
        let group_name = sanitize_usage_text(&raw_group.name, 128);
        if group_name.is_empty() {
            continue;
        }
        let group_description = {
            let description = sanitize_usage_text(&raw_group.description, 512);
            (!description.is_empty()).then_some(description)
        };
        let mut buckets = Vec::with_capacity(raw_group.buckets.len());
        for raw_bucket in raw_group.buckets {
            // Disabled or count-only buckets omit remaining_fraction; exhausted buckets report 0.0.
            if raw_bucket.disabled {
                continue;
            }
            let Some(remaining) = raw_bucket.remaining_fraction else {
                continue;
            };
            ensure!(
                remaining.is_finite() && (-1e-6..=1.0 + 1e-6).contains(&remaining),
                "Antigravity usage 返回无效的剩余比例：{remaining}"
            );
            let remaining = remaining.clamp(0.0, 1.0);
            let used = (1.0 - remaining).max(0.0);
            let window_source = if !raw_bucket.window.trim().is_empty() {
                raw_bucket.window.as_str()
            } else {
                raw_bucket.name.as_str()
            };
            let window = AntigravityQuotaWindow::parse(window_source);
            let bucket_name = {
                let name = sanitize_usage_text(&raw_bucket.name, 128);
                if name.is_empty() {
                    window.label().to_owned()
                } else {
                    name
                }
            };
            let bucket_id = {
                let id = sanitize_usage_text(&raw_bucket.id, 128);
                if id.is_empty() {
                    canonical_bucket_id(&group_name, &window)
                } else {
                    id
                }
            };
            let reset_time = {
                let reset = sanitize_usage_text(&raw_bucket.reset_time, 64);
                DateTime::parse_from_rfc3339(&reset).ok().map(|parsed| {
                    parsed
                        .with_timezone(&Utc)
                        .to_rfc3339_opts(SecondsFormat::Secs, true)
                })
            };
            buckets.push(AntigravityQuotaBucket {
                id: bucket_id,
                name: bucket_name,
                window,
                remaining_fraction: remaining,
                used_fraction: used,
                reset_time,
            });
        }
        if !buckets.is_empty() {
            groups.push(AntigravityQuotaGroup {
                name: group_name,
                description: group_description,
                buckets,
            });
        }
    }

    ensure!(!groups.is_empty(), "Antigravity 未返回有效配额数据");
    let summary_description = {
        let description = sanitize_usage_text(&raw.command.data.description, 512);
        (!description.is_empty()).then_some(description)
    };

    Ok(AntigravityQuotaSnapshot {
        updated_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        summary_description,
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_acp_usage_markdown_extracts_groups_buckets_and_reset_times() {
        let markdown = [
            "### Session",
            "- Context: 0 / 1048576 tokens (0%)",
            "- Total tokens: 0",
            "",
            "### Quota",
            "- **Gemini Models**",
            "  - Weekly Limit Remaining: 84% (resets 2026-12-27 06:04 CST)",
            "  - Five Hour Limit Remaining: 80% (resets 2026-12-21 12:41 CST)",
            "- **Claude and GPT models**",
            "  - Weekly Limit Remaining: 97% (resets 2026-12-25 16:42 CST)",
            "  - Five Hour Limit Remaining: 100%",
        ]
        .join("\n");
        let now = Utc.with_ymd_and_hms(2026, 12, 21, 3, 0, 0).single().expect("valid time");
        let snapshot = parse_acp_usage_markdown(&markdown, now).expect("valid quota markdown");

        assert_eq!(snapshot.updated_at, "2026-12-21T03:00:00Z");
        assert_eq!(snapshot.groups.len(), 2);

        let gemini = &snapshot.groups[0];
        assert_eq!(gemini.name, "Gemini Models");
        let gemini_weekly = gemini.weekly_bucket().expect("gemini weekly bucket");
        assert_eq!(gemini_weekly.id, "gemini-weekly");
        assert_eq!(gemini_weekly.remaining_percent(), 84);
        assert_eq!(gemini_weekly.used_percent(), 16);
        assert_eq!(
            gemini_weekly.reset_time.as_deref(),
            Some("2026-12-26T22:04:00Z")
        );
        let gemini_five_hour = gemini.five_hour_bucket().expect("gemini 5h bucket");
        assert_eq!(gemini_five_hour.id, "gemini-5h");
        assert_eq!(gemini_five_hour.remaining_percent(), 80);
        assert_eq!(gemini_five_hour.used_percent(), 20);
        assert_eq!(
            gemini_five_hour.reset_time.as_deref(),
            Some("2026-12-21T04:41:00Z")
        );

        let third_party = &snapshot.groups[1];
        assert_eq!(third_party.name, "Claude and GPT models");
        let third_party_five_hour = third_party.five_hour_bucket().expect("3p 5h bucket");
        assert_eq!(third_party_five_hour.id, "3p-5h");
        assert_eq!(third_party_five_hour.remaining_percent(), 100);
        assert_eq!(third_party_five_hour.used_percent(), 0);
        assert_eq!(third_party_five_hour.reset_time, None);

        assert!(parse_acp_usage_markdown("No quota section here", now).is_none());
    }

    #[test]
    fn parse_cli_usage_json_filters_disabled_and_validates_bounds() {
        let payload = br#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "description": "Google AI Ultra",
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id": "g-5h", "name": "5-hour", "window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-12-28T16:00:00+08:00"},
                                {"id": "g-wk", "name": "Weekly", "window": "weekly", "remaining_fraction": 1.0000001, "reset_time": "not-a-timestamp"},
                                {"id": "g-missing", "name": "Count only", "window": "5h"}
                            ]
                        },
                        {
                            "name": "Argon",
                            "buckets": [
                                {"id": "a-5h", "window": "5h", "disabled": true, "remaining_fraction": 0.5}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 1, 0, 0).single().expect("valid time");
        let snapshot = parse_cli_usage_json(payload, now).expect("valid usage json");

        assert_eq!(
            snapshot.summary_description.as_deref(),
            Some("Google AI Ultra")
        );
        assert_eq!(snapshot.groups.len(), 1);
        let gemini = &snapshot.groups[0];
        assert_eq!(gemini.buckets.len(), 2);
        let five_hour = gemini.five_hour_bucket().expect("5h bucket");
        assert_eq!(five_hour.used_percent(), 25);
        assert_eq!(five_hour.remaining_percent(), 75);
        assert_eq!(five_hour.reset_time.as_deref(), Some("2026-12-28T08:00:00Z"));
        let weekly = gemini.weekly_bucket().expect("weekly bucket");
        assert_eq!(weekly.remaining_fraction, 1.0);
        assert_eq!(weekly.reset_time, None);

        let bad_fraction = br#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini","buckets":[{"window":"5h","remaining_fraction":1.5}]}]}}}"#;
        assert!(parse_cli_usage_json(bad_fraction, now).is_err());

        let bad_status = br#"{"status":"ERROR","command":{"name":"usage","data":{"groups":[]}}}"#;
        assert!(parse_cli_usage_json(bad_status, now).is_err());
    }

    #[test]
    fn group_for_model_matches_provider_family_and_falls_back_to_lowest_remaining() {
        let now = Utc.with_ymd_and_hms(2026, 12, 21, 3, 0, 0).single().expect("valid time");
        let markdown = [
            "### Quota",
            "- **Gemini Models**",
            "  - Five Hour Limit Remaining: 80%",
            "  - Weekly Limit Remaining: 90%",
            "- **Claude and GPT models**",
            "  - Five Hour Limit Remaining: 35%",
            "  - Weekly Limit Remaining: 60%",
        ]
        .join("\n");
        let snapshot = parse_acp_usage_markdown(&markdown, now).expect("valid quota markdown");

        assert_eq!(
            snapshot.group_for_model(Some("gemini-4-neon")).map(|group| group.name.as_str()),
            Some("Gemini Models")
        );
        assert_eq!(
            snapshot.group_for_model(Some("claude-opus-5-5")).map(|group| group.name.as_str()),
            Some("Claude and GPT models")
        );
        assert_eq!(
            snapshot.group_for_model(Some("gpt-5")).map(|group| group.name.as_str()),
            Some("Claude and GPT models")
        );
        assert_eq!(
            snapshot.group_for_model(None).map(|group| group.name.as_str()),
            Some("Claude and GPT models")
        );
    }

    #[test]
    fn configure_usage_cli_command_uses_underscored_flags() {
        let mut command = AgentServerCommand {
            path: PathBuf::from("agy"),
            args: vec!["acp".into()],
            env: None,
        };
        configure_usage_cli_command(&mut command).expect("valid acp command");
        assert_eq!(command.args.first().map(String::as_str), Some("--gemini_dir"));
        assert_eq!(command.args.get(2).map(String::as_str), Some("--app_data_dir"));
        assert_eq!(command.args.get(3).map(String::as_str), Some("antigravity-cli"));
        assert_eq!(command.args.get(4).map(String::as_str), Some("usage"));
        assert_eq!(command.args.get(5).map(String::as_str), Some("--json"));
        assert!(command.env.as_ref().is_some_and(|env| env.contains_key("GEMINI_HOME")));

        let mut invalid = AgentServerCommand {
            path: PathBuf::from("agy"),
            args: vec!["serve".into()],
            env: None,
        };
        assert!(configure_usage_cli_command(&mut invalid).is_err());
    }
}
