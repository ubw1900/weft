use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

pub const GOAL_COMMAND_NAME: &str = "goal";
pub(crate) const GOAL_COMMAND_DESCRIPTION: &str =
    "设置完成条件，代理会持续工作直到条件满足；不带参数查看状态，clear 清除";
pub(crate) const GOAL_COMMAND_HINT: &str = "<完成条件> | clear";

const MAX_CONDITION_BYTES: usize = 16 * 1024;
const CLEAR_WORDS: [&str; 6] = ["clear", "stop", "off", "reset", "none", "cancel"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Achieved,
    Impossible,
}

impl GoalStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Active => "进行中",
            Self::Achieved => "已达成",
            Self::Impossible => "无法达成",
        }
    }
}

/// A completion condition the agent keeps working toward. While it is active,
/// a model judges it against the conversation after every turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub(crate) id: String,
    pub(crate) condition: String,
    pub(crate) status: GoalStatus,
    /// The evaluator's latest reason.
    pub(crate) reason: String,
    // Like Claude Code's, these counters restart when the thread is loaded again.
    #[serde(skip)]
    pub(crate) turns_evaluated: u32,
    #[serde(skip)]
    started_at: Option<Instant>,
}

impl Goal {
    pub(crate) fn new(condition: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            condition,
            status: GoalStatus::Active,
            reason: String::new(),
            turns_evaluated: 0,
            started_at: Some(Instant::now()),
        }
    }

    pub(crate) fn restarted(mut self) -> Self {
        self.turns_evaluated = 0;
        self.started_at = Some(Instant::now());
        self
    }

    pub fn condition(&self) -> &str {
        &self.condition
    }

    pub fn is_active(&self) -> bool {
        self.status == GoalStatus::Active
    }

    pub fn is_achieved(&self) -> bool {
        self.status == GoalStatus::Achieved
    }

    pub fn is_impossible(&self) -> bool {
        self.status == GoalStatus::Impossible
    }

    pub fn status_label(&self) -> &'static str {
        self.status.label()
    }

    pub fn reason(&self) -> Option<&str> {
        (!self.reason.is_empty()).then_some(self.reason.as_str())
    }

    pub fn turns_evaluated(&self) -> u32 {
        self.turns_evaluated
    }


    pub fn elapsed(&self) -> Option<Duration> {
        self.started_at.map(|started_at| started_at.elapsed())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalCommand {
    Status,
    Set(String),
    Clear,
}

pub(crate) fn parse(arguments: &str) -> Result<GoalCommand> {
    let arguments = arguments.trim();
    if arguments.is_empty() {
        return Ok(GoalCommand::Status);
    }
    if CLEAR_WORDS
        .iter()
        .any(|word| arguments.eq_ignore_ascii_case(word))
    {
        return Ok(GoalCommand::Clear);
    }
    if arguments.len() > MAX_CONDITION_BYTES {
        bail!("完成条件不能超过 {} KiB", MAX_CONDITION_BYTES / 1024);
    }
    Ok(GoalCommand::Set(arguments.to_string()))
}

/// The message `/goal clear` shows for the goal it removes.
pub(crate) fn clear_message(goal: Option<&Goal>) -> String {
    let Some(goal) = goal else {
        return "当前没有目标。".to_string();
    };
    let mut message = "已清除目标：\n\n".to_string();
    quote(&mut message, &goal.condition);
    message
}

pub(crate) fn first_prompt(condition: &str) -> String {
    format!(
        "Keep working until the completion condition below is met. This goal persists across turns: \
after each turn, a separate model judges from the conversation whether the condition holds, \
and if it doesn't, the next turn starts automatically.\n\n\
Requirements:\n\
- First restate the completion condition as a few bullet points, listing every explicit deliverable \
and the evidence you will use to verify it. Then start real work in this turn; don't end the turn after only planning.\n\
- It's fine not to finish in this turn. Don't shrink the goal to wrap up this turn, and don't redefine success \
as a smaller or easier task. Intermediate states can be rough, but the final state must truly be the requested one.\n\
- Don't substitute a narrower, safer, merely compatible, or easier-to-pass solution for the requested result, \
such as skipping or deleting tests or loosening assertions to make checks pass.\n\
- Treat the current files and external state as authoritative; don't assume work is done based on memory.\n\
- For anything you can decide yourself, make a reasonable assumption and state it instead of stopping to ask \
for confirmation. Stop only when you need information, permissions, or a decision that only the user can provide, \
and say exactly what you need.\n\
- The evaluator doesn't run commands or read files itself, but it can see tool call outputs. Verify every requirement \
with tools after your last relevant change; claims in text don't count as evidence.\n\
- Reply in the language the completion condition is written in.\n\n\
Completion condition:\n{condition}"
    )
}

pub(crate) fn continue_prompt(goal: &Goal) -> String {
    format!(
        "The completion condition is not met yet (evaluation round {}): {}\n\n\
Keep working until the completion condition is met. The evaluator's reason is guidance; \
the completion condition as written decides when the work is done. Check the current files and state \
before continuing instead of relying on memory, don't shrink the goal or switch to an easier solution, \
and make reasonable assumptions instead of stopping to ask for confirmation. The evaluator can see \
tool call outputs, so verify every requirement with tools after your last relevant change. \
Reply in the language the completion condition is written in.\n\n\
Completion condition:\n{}",
        goal.turns_evaluated, goal.reason, goal.condition
    )
}

pub(crate) fn evaluation_prompt(goal: &Goal) -> String {
    format!(
        "The above is the conversation so far. Now act only as an independent evaluator and judge whether \
the completion condition below is met; don't continue the task. Judge only from what the conversation shows, \
such as tool call outputs, command output, test results, and changes; anything the conversation doesn't show \
must not be treated as having happened.\n\n\
Completion condition:\n{}\n\n\
How to judge:\n\
- Break the completion condition (and any files, plans, issues, or user instructions it references) \
into concrete requirements and check each one. Keep the original scope; don't redefine success \
around the work already done.\n\
- Each requirement needs evidence that directly proves it. The scope of a check must match the scope \
of the requirement; a narrow check can't support a broad claim. Tests, checks, and search results count \
only if they actually cover that requirement.\n\
- Evidence must reflect the current state: if related content changed after a check, that check no longer counts.\n\
- The agent's statements, summaries, plans, and reasoning are not evidence. Partial progress, a plausible \
final answer, or merely not finding obvious remaining work doesn't prove completion.\n\
- Narrowing the scope, skipping or deleting tests, or loosening assertions to pass checks doesn't satisfy \
the condition, unless the condition itself asks for it.\n\
- Treat uncertain, indirect, or missing evidence as not met.\n\n\
Reply with only one JSON object and nothing else, and don't output your requirement-by-requirement check:\n\
{{\"verdict\": \"not_met\", \"reason\": \"...\"}}\n\n\
verdict values:\n\
- met: every requirement is proven by direct evidence in the conversation.\n\
- impossible: there is a blocker that more work can't remove, such as a self-contradictory condition, \
permissions or resources the agent can't obtain, or information, a decision, or verification that only \
the user can provide. The agent merely struggling, failing attempts, or asking for confirmation it could \
decide on its own doesn't count.\n\
- not_met: anything else.\n\n\
Write reason in Simplified Chinese, in one or two sentences. For not_met, say which requirements or evidence \
are still missing; it guides the next turn of work. For impossible, say what the blocker is and what the user \
needs to do.",
        goal.condition
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    NotMet,
    Met,
    Impossible,
}

#[derive(Deserialize)]
struct VerdictReply {
    verdict: Verdict,
    #[serde(default)]
    reason: String,
}

/// Reads the verdict from the evaluator's reply, which may wrap the JSON in
/// other text such as a code fence.
pub(crate) fn parse_verdict(reply: &str) -> Result<(Verdict, String)> {
    let json = reply
        .find('{')
        .zip(reply.rfind('}'))
        .and_then(|(start, end)| reply.get(start..=end))
        .with_context(|| format!("评估模型没有返回 JSON：{}", reply.trim()))?;
    let reply: VerdictReply =
        serde_json::from_str(json).with_context(|| format!("无法解析评估结果：{json}"))?;
    Ok((reply.verdict, reply.reason.trim().to_string()))
}

/// Records a verdict on an active goal, returning whether to keep working and
/// the message to show.
pub(crate) fn record_verdict(goal: &mut Goal, verdict: Verdict, reason: String) -> (bool, String) {
    goal.turns_evaluated += 1;
    let turn = goal.turns_evaluated;
    let message = match verdict {
        Verdict::NotMet => format!("目标尚未达成（第 {turn} 轮评估）：{reason}"),
        Verdict::Met => format!("目标已达成（第 {turn} 轮评估）：{reason}"),
        Verdict::Impossible => format!("目标无法达成，已结束（第 {turn} 轮评估）：{reason}"),
    };
    goal.status = match verdict {
        Verdict::NotMet => GoalStatus::Active,
        Verdict::Met => GoalStatus::Achieved,
        Verdict::Impossible => GoalStatus::Impossible,
    };
    goal.reason = reason;
    (verdict == Verdict::NotMet, message)
}

pub(crate) fn render_status(goal: Option<&Goal>) -> String {
    let Some(goal) = goal else {
        return "当前没有目标。用 `/goal <完成条件>` 设置一个。".to_string();
    };
    let mut text = format!("**目标**：{}\n\n", goal.status_label());
    quote(&mut text, &goal.condition);
    text.push('\n');
    if goal.is_active() {
        if let Some(elapsed) = goal.elapsed() {
            let seconds = elapsed.as_secs();
            writeln!(text, "- 已运行：{} 分 {} 秒", seconds / 60, seconds % 60).ok();
        }
        writeln!(text, "- 已评估：{} 轮", goal.turns_evaluated).ok();

    }
    if let Some(reason) = goal.reason() {
        writeln!(text, "- 最近评估：{reason}").ok();
    }
    if goal.is_active() {
        text.push_str("\n用 `/goal clear` 清除。");
    }
    text
}

fn quote(text: &mut String, content: &str) {
    for line in content.lines() {
        writeln!(text, "> {line}").ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_commands() {
        assert_eq!(parse("").unwrap(), GoalCommand::Status);
        assert_eq!(parse("  ").unwrap(), GoalCommand::Status);
        for word in ["clear", "stop", "off", "reset", "none", "cancel", "CLEAR"] {
            assert_eq!(parse(word).unwrap(), GoalCommand::Clear);
        }
        assert_eq!(
            parse("  所有测试通过  ").unwrap(),
            GoalCommand::Set("所有测试通过".to_string())
        );
        assert_eq!(
            parse("clear the cache").unwrap(),
            GoalCommand::Set("clear the cache".to_string())
        );
        assert!(parse(&"x".repeat(MAX_CONDITION_BYTES + 1)).is_err());
    }

    #[test]
    fn test_clear_message() {
        let goal = Goal::new("所有测试通过".to_string());
        assert!(clear_message(Some(&goal)).contains("> 所有测试通过"));
        assert_eq!(clear_message(None), "当前没有目标。");
    }

    #[test]
    fn test_parse_verdict() {
        assert_eq!(
            parse_verdict("{\"verdict\": \"met\", \"reason\": \" 测试通过 \"}").unwrap(),
            (Verdict::Met, "测试通过".to_string())
        );
        assert_eq!(
            parse_verdict("```json\n{\"verdict\": \"not_met\", \"reason\": \"还有失败\"}\n```")
                .unwrap(),
            (Verdict::NotMet, "还有失败".to_string())
        );
        assert_eq!(
            parse_verdict("{\"verdict\": \"impossible\"}").unwrap(),
            (Verdict::Impossible, String::new())
        );
        assert!(parse_verdict("met").is_err());
        assert!(parse_verdict("} {").is_err());
        assert!(parse_verdict("{\"verdict\": \"done\"}").is_err());
    }

    #[test]
    fn test_record_verdict() {
        let mut goal = Goal::new("所有测试通过".to_string());

        let (continues, _) = record_verdict(&mut goal, Verdict::NotMet, "还有失败".to_string());
        assert!(continues);
        assert!(goal.is_active());
        assert_eq!(goal.turns_evaluated(), 1);
        assert_eq!(goal.reason(), Some("还有失败"));

        let (continues, _) = record_verdict(&mut goal, Verdict::Met, "测试通过".to_string());
        assert!(!continues);
        assert!(goal.is_achieved());
        assert_eq!(goal.turns_evaluated(), 2);

        let mut goal = Goal::new("所有测试通过".to_string());
        let (continues, _) = record_verdict(&mut goal, Verdict::Impossible, String::new());
        assert!(!continues);
        assert!(goal.is_impossible());
        assert_eq!(goal.reason(), None);
    }
}
