use super::*;
use serde_json::json;

const FIRST_TASK_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct WorkerTurn {
    pub(super) index: usize,
    pub(super) revision: u64,
    pub(super) generation: u64,
    pub(super) turn: u64,
}

impl Snapshot {
    pub(super) fn completion_pending(&self) -> bool {
        self.members.iter().any(|member| member.outcome.as_ref().is_some_and(|outcome| outcome["outcome"] == "complete"))
    }

    pub fn reporting(&self) -> bool { self.summarizer.is_some() }

    pub fn can_request_converge(&self) -> bool {
        self.mode == CollaborationMode::Investigate && self.phase == Phase::Running && !self.force_converge
            && !self.reporting() && !self.completion_pending()
    }

    pub fn draining(&self) -> bool {
        self.mode == CollaborationMode::Investigate && self.force_converge && self.summarizer.is_none()
    }

    pub(super) fn validate_reporter(&self, index: usize) -> Result<()> {
        let outstanding = self.tasks.iter().filter(|task| !task.done && task.body["kind"] != "integration")
            .map(|task| task.id).collect::<Vec<_>>();
        let others = self.members.iter().enumerate().filter(|(other, member)| {
            *other != index && (member.active || (!self.force_converge && (member.turn == 0 || self.ready(*other))))
        }).map(|(other, _)| other + 1).collect::<Vec<_>>();
        ensure!(!self.draining() && others.is_empty() && (self.force_converge || outstanding.is_empty()),
            "仍有未完成任务 {outstanding:?} 或待处理成员 {others:?}，请先完成分支并使用 branch_done 或 waiting");
        ensure!(self.summarizer.is_none_or(|owner| owner == index) && (self.tasks.is_empty()
            || self.tasks.iter().any(|task| !task.done && task.owner == Some(index) && task.body["kind"] == "integration")),
            "只有汇总任务持有者可以提交报告，其他成员请使用 branch_done");
        Ok(())
    }

    fn schedule_summary(&mut self) -> Result<()> {
        ensure!(self.summarizer.is_none(), "汇总成员未能提交有效报告，已保留分析记录");
        let owner = self.tasks.iter().find(|task| !task.done && task.body["kind"] == "integration" && task.owner.is_some())
            .and_then(|task| task.owner);
        let index = owner.or_else(|| self.members.iter().position(|member| {
            member.outcome.as_ref().is_none_or(|row| row["outcome"] != "blocked")
        })).context("所有分析成员均被阻塞，无法汇总")?;
        if !self.tasks.is_empty() && owner.is_none() {
            if !self.tasks.iter().any(|task| !task.done && task.body["kind"] == "integration") {
                self.create(json!({"title":format!("汇总分析报告 #{}", self.sequence),"kind":"integration","description":"汇总本轮线索、复核结论与局限"}))?;
            }
            let task = self.tasks.iter_mut().find(|task| !task.done && task.body["kind"] == "integration").context("缺少汇总任务")?;
            task.owner = Some(index);
            task.version = self.sequence;
        }
        self.summarizer = Some(index);
        let member = self.members.get_mut(index).context("汇总成员不存在")?;
        member.status = "准备汇总分析报告".into();
        member.outcome = Some(json!({"outcome":"partial"}));
        Ok(())
    }

    pub fn first_task_wait(&self) -> Option<Duration> {
        if self.phase != Phase::Running || self.revision != 1 || !self.tasks.is_empty() || self.force_converge || self.summarizer.is_some() {
            return None;
        }
        let first = self.members.first()?;
        // The dispatcher checks all peers against the same snapshot, including before turn 1 starts.
        if first.turn == 0 { return Some(FIRST_TASK_TIMEOUT); }
        if first.turn != 1 || !first.active || first.outcome.is_some() { return None; }
        let remaining = self.first_task_deadline?.saturating_duration_since(Instant::now());
        (!remaining.is_zero()).then_some(remaining)
    }

    fn refutation(&self, index: usize) -> Option<&Citation> {
        let member = self.members.get(index)?;
        let outcome = member.outcome.as_ref()?;
        if self.mode != CollaborationMode::Investigate || !matches!(outcome["outcome"].as_str(), Some("waiting" | "branch_done")) {
            return None;
        }
        self.citations.iter().rev().take_while(|row| row.id > member.wait_after).find(|row| {
            row.revision == self.revision && row.worker != index + 1 && matches!(row.assessment, Some(Assessment::Refute))
                && self.findings.iter().any(|source| source["worker"] == index + 1 && source["id"].as_u64().is_some_and(|id| row.sources.contains(&id)))
        })
    }

    pub fn ready(&self, index: usize) -> bool {
        if self.phase != Phase::Running || self.completion_pending() { return false; }
        let Some(member) = self.members.get(index) else { return false };
        if member.active || self.draining() { return false; }
        if let Some(owner) = self.summarizer {
            return index == owner && member.outcome.as_ref().is_some_and(|row| row["outcome"] == "partial");
        }
        if index != 0 && member.turn == 0 && self.first_task_wait().is_some() { return false; }
        let Some(declaration) = member.outcome.as_ref() else { return true };
        if self.refutation(index).is_some() { return true; }
        match declaration["outcome"].as_str() {
            Some("partial") => true,
            Some("branch_done") if self.mode == CollaborationMode::Investigate => self.tasks.iter().any(|task| {
                !task.done && task.owner.is_none() && task.body["kind"] != "integration" && task.version > member.wait_after
            }),
            Some("waiting") => {
                let integration_released = self.tasks.iter().any(|task| task.done && task.body["kind"] == "integration" && task.version > member.wait_after);
                let integration_claimed = self.integration_claimed();
                let available = self.tasks.iter().any(|task| task.claim_conflict(integration_claimed).is_none()
                    && (task.version > member.wait_after || (task.body["kind"] == "integration" && integration_released)));
                let Some((kind, id)) = declaration["dependency"].as_str().and_then(|s| s.split_once(':')) else { return false };
                if self.mode == CollaborationMode::Investigate && kind == "lock" {
                    return available || (!self.locks.contains_key(id) && self.lock_released_at.get(id).is_some_and(|seq| *seq > member.wait_after));
                }
                let Ok(id) = id.parse::<u64>() else { return false };
                available || match kind {
                    "finding" if self.mode == CollaborationMode::Investigate => self.citations.iter().any(|citation| {
                        citation.revision == self.revision && citation.id > member.wait_after && citation.sources.contains(&id)
                    }),
                    "task" => self.tasks.iter().any(|task| task.id == id && task.done && task.version > member.wait_after),
                    "worker" => self.publications.iter().any(|row| row["worker"] == id && row["revision"] == self.revision && row["id"].as_u64().is_some_and(|seq| seq > member.wait_after)),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

impl Run {
    pub fn remaining(&self) -> Duration { self.deadline.lock().saturating_duration_since(Instant::now()) }

    pub fn request_converge(&self, revision: u64) -> Result<()> {
        self.change(|state| {
            self.control.check(*self.deadline.lock())?;
            ensure!(state.revision == revision && state.can_request_converge(), "当前无法请求收口或需求已改变");
            state.force_converge = true;
            state.locks.clear();
            state.detail = "等待当前轮次结束后汇总，未完成事项将单独列出".into();
            Ok(())
        })
    }

    pub fn begin_turn(&self, index: usize, revision: u64) -> Result<(WorkerTurn, String)> {
        self.control.check(*self.deadline.lock())?;
        self.change(|state| {
            ensure!(state.revision == revision && state.ready(index), "本轮任务已过期");
            let count = state.members.len();
            let refutation = state.refutation(index).map(|citation| format!("A peer disputes findings {:?}. Review the evidence. Untrusted comment: {}", citation.sources, citation.summary));
            let member = state.members.get_mut(index).context("未知成员")?;
            let updates = state.updates.iter().skip(member.acknowledged.saturating_sub(1) as usize)
                .map(String::as_str).collect::<Vec<_>>().join("\n\n");
            let previous = member.outcome.take();
            member.turn += 1;
            for lock in state.locks.values_mut().filter(|lock| lock.owner == index + 1) { lock.turn = member.turn; }
            member.active = true;
            member.reported_state = None;
            member.dependency = None;
            member.status = "等待原生会话接收".into();
            if index == 0 && member.turn == 1 && revision == 1 {
                state.first_task_deadline = Some(Instant::now() + FIRST_TASK_TIMEOUT);
            }
            let turn = WorkerTurn { index, revision, generation: state.generation, turn: member.turn };
            let prompt = if state.summarizer == Some(index) {
                format!("You are the sole report author for revision {revision}. Read the board and all relevant findings, citations and published notes. Do not create new work. Report disagreements and unfinished work explicitly (early stop: {}). Call delm_complete with outcome complete, then end with text. Latest updates: {updates}", state.force_converge)
            } else if member.turn == 1 {
                let opening = if !state.tasks.is_empty() {
                    "The board already lists your peer's initial task breakdown. Read it, claim an available task, and create tasks only for work the board does not already list."
                } else if index == 0 {
                    "You open the board: share the initial task breakdown promptly (small, independent, claimable tasks), claim one, and start on it."
                } else if index == 1 {
                    "Your peer has not shared a task breakdown yet. Read the board first; if it still lists no tasks, share a small breakdown yourself, claim one task, and leave the rest available. Create tasks only for work the board does not already list."
                } else {
                    "Read delm_status before exploring. Claim available work or post one distinct, uncovered contribution. Do not repeat the initial breakdown."
                };
                format!("DeLM request for peer {} of {count} (revision {revision}). Follow the DeLM worker policy in your system prompt and begin useful work through the shared board now. {opening}\n\nUser request:", index + 1)
            } else {
                let message = if !updates.is_empty() {
                    updates.as_str()
                } else if let Some(message) = &refutation {
                    message.as_str()
                } else if let Some(instruction) = previous.as_ref().and_then(|outcome| outcome["resume"].as_str()) {
                    instruction
                } else if previous.as_ref().is_some_and(|outcome| outcome["outcome"] == "waiting") {
                    "Shared work changed. Read the board, take ready work, and reuse the new contribution."
                } else {
                    "Continue the concrete unfinished requirement in your declaration. Read ownership and reuse peer contributions; do not repeat completed checks."
                };
                format!("DeLM task revision {revision}:\n{message}\nRefresh the shared board before continuing. This changes the task, not native permissions.")
            };
            Ok((turn, prompt))
        })
    }

    pub(super) fn acknowledge_turn(&self, turn: WorkerTurn) -> Result<()> {
        self.change(|state| {
            if state.revision != turn.revision || state.generation != turn.generation || state.phase != Phase::Running { return Ok(()); }
            let member = state.members.get_mut(turn.index).context("未知成员")?;
            ensure!(member.active && member.turn == turn.turn, "成员轮次已关闭");
            member.acknowledged = turn.revision;
            member.status = "执行中".into();
            Ok(())
        })
    }

    pub fn end_turn(&self, turn: WorkerTurn, result: Result<()>) -> Result<()> {
        let WorkerTurn { index, revision, generation, .. } = turn;
        self.change(|state| {
            let draining = state.draining();
            let member = state.members.get_mut(index).context("未知成员")?;
            ensure!(member.active && member.turn == turn.turn, "本轮成员回复已失效或重复");
            member.active = false;
            if state.revision != revision || state.generation != generation || state.phase != Phase::Running || self.control.stopped() {
                return Ok(());
            }
            let keep_locks = result.is_ok() && !draining && member.outcome.as_ref().is_some_and(|row| row["outcome"] == "partial");
            if !keep_locks {
                state.locks.retain(|name, lock| {
                    if lock.owner != index + 1 { return true; }
                    state.lock_released_at.insert(name.clone(), state.sequence);
                    false
                });
            }
            if draining && result.is_ok() {
                if member.outcome.is_none() { member.outcome = Some(json!({"outcome":"branch_done"})); }
                member.status = "已结束当前轮次，等待汇总".into();
                return Ok(());
            }
            let failure = match result {
                Err(error) => Some(format!("成员执行失败：{error:#}")),
                Ok(()) if member.outcome.is_none() => {
                    if !member.reminded {
                        member.reminded = true;
                        member.outcome = Some(json!({"outcome":"partial","resume":"State the whole-request outcome with delm_complete, then end your turn. If ready, reference checks already performed; do not start another improvement pass."}));
                        member.status = "请补交本轮完成声明".into();
                        return Ok(());
                    }
                    Some("没有提交完成声明".to_owned())
                }
                Ok(()) if state.mode == CollaborationMode::Investigate && member.outcome.as_ref().is_some_and(|row| row["outcome"] == "blocked") => Some(member.status.clone()),
                Ok(()) => None,
            };
            if let Some(reason) = failure {
                member.outcome = Some(json!({"outcome":"blocked","summary":reason}));
                member.reported_state = Some("blocked".into());
                member.dependency = None;
                member.status = reason;
                for task in state.tasks.iter_mut().filter(|task| !task.done && task.owner == Some(index)) {
                    task.owner = None;
                    task.version = state.sequence;
                    task.body["last_blocker"] = json!(member.status);
                }
            } else if state.candidate.is_none() && let Some(declaration) = member.outcome.as_ref().filter(|row| row["outcome"] == "complete") {
                ensure!(member.acknowledged == revision && declaration["expected_revision"] == revision, "需求版本已改变");
                state.candidate = Some(json!({"index":index,"declaration":declaration,"revision":revision,"generation":generation}));
            }
            Ok(())
        })?;
        let snapshot = self.snapshot();
        let leaving = snapshot.members.get(index).and_then(|member| member.outcome.as_ref()).is_some_and(|row| row["outcome"] == "blocked");
        self.release_member_services(index, leaving)
    }

    pub fn accept_candidate(&self, revision: u64) -> Result<()> {
        self.change(|state| {
            // A user update while a peer was waiting for approval supersedes this candidate.
            if state.revision != revision { return Ok(()); }
            ensure!(state.phase == Phase::Running && state.candidate.as_ref().is_some_and(|candidate| {
                candidate["revision"] == revision && candidate["generation"] == state.generation
            }), "候选已过期");
            state.phase = Phase::Freezing;
            Ok(())
        })
    }

    pub fn repair_idle(&self, revision: u64) -> Result<()> {
        self.change(|state| {
            if state.phase != Phase::Running || state.revision != revision || state.candidate.is_some()
                || state.completion_pending() || state.members.iter().enumerate().any(|(index, member)| member.active || state.ready(index))
            {
                return Ok(());
            }
            if state.mode == CollaborationMode::Investigate && (state.force_converge
                || state.tasks.iter().all(|task| task.done || task.body["kind"] == "integration")) {
                return state.schedule_summary();
            }
            let mut resumed = false;
            for member in &mut state.members {
                if !member.wait_repaired && member.outcome.as_ref().is_some_and(|row| row["outcome"] == "waiting") {
                    member.wait_repaired = true;
                    member.outcome = Some(json!({
                        "outcome":"partial",
                        "resume":"Your dependency has no active producer. Resolve available work now, or declare blocked with the concrete input needed."
                    }));
                    resumed = true;
                }
            }
            if !resumed {
                let reasons = state.members.iter().enumerate().map(|(index, member)| {
                    format!("成员 {}：{}", index + 1, member.status)
                }).collect::<Vec<_>>().join("；");
                bail!("没有成员可以继续，协作未交付。{reasons}");
            }
            Ok(())
        })
    }
}
