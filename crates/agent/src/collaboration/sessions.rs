use super::*;
use crate::{CollaborationInvestigatorTemplate, CollaborationWorkerTemplate, LanguageModels, NativeAgentConnection, Template, Thread};
use acp_thread::{AcpThread, AgentModelId};
use gpui::{App, AppContext as _, Entity};
use agent_client_protocol::v2::schema as acp;
use language_model::Speed;
use project::{Project, trusted_worktrees::TrustedWorktrees};

#[derive(Clone, Serialize, Deserialize)]
pub struct MemberModel {
    pub id: AgentModelId,
    pub effort: Option<String>,
    pub speed: Option<Speed>,
    pub context_window: Option<u64>,
}

impl MemberModel {
    pub fn from_parent(thread: &Thread) -> Result<Self> {
        let model = thread.model().context("主代理模型不可用")?;
        Ok(Self {
            id: LanguageModels::model_id(model),
            effort: thread.thinking_effort().cloned(),
            speed: thread.speed(),
            context_window: thread.context_window(),
        })
    }
}

impl Thread {
    pub fn validate_collaboration_parent(&self, cx: &App) -> Result<()> {
        self.validate_collaboration_environment(cx)?;
        ensure!(self.profile().as_str() == agent_settings::builtin_profiles::WRITE, "请将主会话切换到内置的 Agent 模式");
        Ok(())
    }

    pub fn validate_collaboration_environment(&self, cx: &App) -> Result<()> {
        use settings::Settings as _;
        let project = self.project().read(cx);
        ensure!(!self.is_subagent(), "请在主会话中使用协作");
        ensure!(agent_settings::AgentSettings::get_global(cx).subagents.enabled, "请在设置中启用子代理");
        ensure!(project.is_local(), "协作仅支持本地项目");
        ensure!(
            !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
            "当前项目包含未受信任的工作目录，无法使用协作"
        );
        Ok(())
    }
}

impl Run {
    pub fn validate_owner(&self, owner: &Thread, cx: &App) -> Result<()> {
        self.control.check(*self.deadline.lock())?;
        self.validate_handoff(owner, cx)
    }

    pub fn validate_handoff(&self, owner: &Thread, cx: &App) -> Result<()> {
        owner.validate_collaboration_parent(cx)?;
        self.validate_file_policy(owner.project().read(cx), cx)
    }

    pub fn validate_file_policy(&self, project: &Project, cx: &App) -> Result<()> {
        self.files.ensure_current(project, &self.root, cx)
    }

    pub(super) fn validate_member_project(&self, project: &Project, index: usize, cx: &App) -> Result<project::WorktreeId> {
        use util::paths::SanitizedPath;
        ensure!(project.is_local() && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx), "成员项目未受信任");
        let mut roots = project.visible_worktrees(cx);
        let root = roots.next().context("成员项目没有可用根目录")?;
        let expected = match self.mode() {
            CollaborationMode::Investigate => self.analysis_worktree_path(),
            CollaborationMode::Deliver => self.member_path(index),
        };
        ensure!(roots.next().is_none() && SanitizedPath::new(&root.read(cx).abs_path()) == SanitizedPath::new(&expected), "协作工作树绑定不匹配");
        Ok(root.read(cx).id())
    }
}

impl NativeAgentConnection {
    pub fn send_collaboration_turn(
        &self,
        session: Entity<AcpThread>,
        content: Vec<acp::ContentBlock>,
        run: Arc<Run>,
        turn: WorkerTurn,
        cx: &mut App,
    ) -> gpui::Task<Result<acp::StopReason>> {
        let id = session.read(cx).session_id().clone();
        let Some(thread) = self.thread(&id, cx) else {
            return gpui::Task::ready(Err(anyhow::anyhow!("成员会话已关闭")));
        };
        thread.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(false));
        let (receipt, completion) = self.submit_native(id, Some(content.clone().into()), cx);
        let submission = session.update(cx, |thread, cx| thread.submit_receipt(content, receipt, cx));
        cx.spawn(async move |cx| {
            ensure!(submission.await?.is_some(), "成员请求未被接受");
            let current = run.clone();
            cx.background_spawn(async move { current.acknowledge_turn(turn) }).await?;
            let reason = completion.await?.map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let state = run.snapshot();
            if reason == acp::StopReason::EndTurn && state.phase == Phase::Running && state.candidate.is_none()
                && state.revision == turn.revision && state.members.get(turn.index).and_then(|member| member.outcome.as_ref())
                    .is_some_and(|outcome| outcome["outcome"] == "complete")
            {
                ensure!(thread.read_with(cx, |thread, _| {
                    thread.last_message().and_then(crate::Message::as_agent_message).is_some_and(|message| {
                        // An empty final response leaves the previous tool message at the tail.
                        message.tool_results.is_empty() && message.content.iter().any(|part| {
                            matches!(part, crate::AgentMessageContent::Text(text) if !text.trim().is_empty())
                        })
                    })
                }), "成员声明完成后没有最终回复");
            }
            Ok(reason)
        })
    }

    pub fn stop_collaborator(&self, session: &Entity<AcpThread>, cx: &mut App) -> gpui::Task<Result<()>> {
        let id = session.read(cx).session_id();
        let Some(native) = self.0.read(cx).sessions.get(id) else {
            return gpui::Task::ready(Err(anyhow::anyhow!("成员会话已丢失，无法确认停止")));
        };
        if native.acp_thread.entity_id() != session.entity_id() || native.thread.read(cx).collaboration.is_none() {
            return gpui::Task::ready(Err(anyhow::anyhow!("协作成员会话不匹配")));
        }
        let completion = native.execution.as_ref().map(|execution| execution.completion.clone());
        let thread = native.thread.clone();
        let cancelled = thread.update(cx, |thread, cx| thread.request_cancel(cx));
        cx.spawn(async move |_| {
            cancelled.await;
            if let Some(completion) = completion
                && let Err(error) = completion.await.context("未收到成员停止确认")?
            {
                log::debug!("协作成员执行已结束：{error:#}");
            }
            Ok(())
        })
    }

    pub fn release_collaborator(&self, parent: &Entity<AcpThread>, session: &Entity<AcpThread>, cx: &mut App) {
        let id = session.read(cx).session_id().clone();
        if self.thread(&id, cx).is_some_and(|thread| thread.read(cx).collaboration.is_some()) {
            parent.update(cx, |parent, cx| parent.unregister_subagent(&id, cx));
            self.0.update(cx, |agent, cx| agent.release_session(&id, session.entity_id(), None, cx));
        }
    }

    pub fn validate_member(&self, choice: &MemberModel, images: bool, cx: &App) -> Result<()> {
        let model = self.0.read(cx).models.model_from_id(&choice.id)
            .with_context(|| format!("找不到模型 {}", choice.id))?;
        ensure!(model.is_disabled().is_none() && model.supports_tools(), "模型 {} 不可用或不支持工具", choice.id);
        ensure!(!images || model.supports_images(), "模型 {} 不接受图片", choice.id);
        ensure!(choice.speed.is_none_or(|speed| model.supports_speed(speed)), "模型 {} 不支持所选速度", choice.id);
        // Thread::context_limit allows an explicit window above the model's declared size.
        ensure!(choice.context_window != Some(0), "模型 {} 的上下文容量必须大于 0", choice.id);
        if let Some(effort) = &choice.effort {
            ensure!(model.supported_effort_levels().iter().any(|level| level.value.as_ref() == effort.as_str()), "模型 {} 不支持所选推理强度", choice.id);
        }
        Ok(())
    }

    pub fn collaboration_session(
        &self,
        parent: &Entity<AcpThread>,
        project: Entity<Project>,
        choice: &MemberModel,
        run: Arc<Run>,
        index: usize,
        inherit_history: bool,
        cx: &mut App,
    ) -> Result<Entity<AcpThread>> {
        self.validate_member(choice, false, cx)?;
        let parent_id = parent.read(cx).session_id().clone();
        let owner = self.thread(&parent_id, cx).context("主会话已关闭")?;
        run.validate_owner(owner.read(cx), cx)?;
        let target = run.validate_member_project(project.read(cx), index, cx)?;
        let snapshot = run.snapshot();
        ensure!(snapshot.members.get(index).is_some_and(|member| member.model == choice.id.to_string()), "成员与所选模型不一致");
        let analysis = snapshot.mode == CollaborationMode::Investigate;
        if analysis {
            ensure!(!inherit_history, "分析成员不能继承原始对话");
        } else {
            let source = owner.read(cx).project().read(cx).worktree_store();
            project.read(cx).context_server_store().update(cx, |store, cx| {
                store.inherit_settings(source, target, cx);
            });
        }
        let history_start = run.history_start().cloned();
        let acp_thread = self.0.update(cx, |agent, cx| -> Result<_> {
            let instructions = if analysis {
                CollaborationInvestigatorTemplate {
                    member_number: index + 1, member_count: snapshot.members.len(),
                }.render(&agent.templates)
            } else {
                CollaborationWorkerTemplate {
                    member_number: index + 1,
                    member_count: snapshot.members.len(),
                    managed_previews: managed_process::available(),
                }.render(&agent.templates)
            }.context("无法加载协作成员提示词")?;
            let id = agent.get_or_create_project_state(&project, cx);
            let state = agent.projects.get_mut(&id).context("协作项目不可用")?;
            state.collaboration = true;
            let model = agent.models.model_from_id(&choice.id).context("协作模型不可用")?;
            let registry = if analysis {
                owner.read(cx).context_server_registry.clone()
            } else {
                state.context_server_registry.clone()
            };
            let thread = cx.new(|cx| {
                let mut thread = Thread::new(project, state.project_context.clone(),
                    registry, agent.templates.clone(), Some(model), cx);
                let mut allowed = Vec::new();
                let title = format!("协作成员 {}", index + 1);
                super::tools::install(&mut thread, owner.downgrade(), run, index, &mut allowed);
                thread.bind_collaboration(parent_id, instructions.into(), allowed);
                thread.set_thinking_effort(choice.effort.clone(), cx);
                thread.set_context_window(choice.context_window, cx);
                thread.set_speed(choice.speed, cx);
                thread.set_title(title.into(), cx);
                thread
            });
            if inherit_history {
                thread.update(cx, |thread, cx| thread.inherit_collaboration_history(owner.read(cx), history_start.as_ref(), cx))?;
            }
            Ok(agent.register_session(thread, id, cx))
        })?;
        parent.update(cx, |parent, cx| parent.register_subagent(acp_thread.clone(), cx));
        Ok(acp_thread)
    }
}
