use crate::{
    NativeAgent, NativeThreadEnvironment, SkillTool, SubagentHandle, Templates, TerminalHandle,
    Thread, ThreadEnvironment, ThreadStore, skill_body_resolver_for_project, skills_resolver_for_project,
};
use acp_thread::{AcpThread, AgentModelId};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::{AntigravityToolFactory, AntigravityTools};
use agent_settings::{UserAgentsMd, UserAgentsMdState};
use anyhow::{Context as _, Result, anyhow};
use fs::Fs;
use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, AsyncApp, Entity, FutureExt as _, Subscription, Task};
use prompt_store::ProjectContext;
use language_model::LanguageModel;
use std::{any::Any, cell::OnceCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};
use util::ResultExt as _;

pub(crate) fn context_matches_worktrees(
    context: &ProjectContext,
    project: &project::Project,
    cx: &App,
) -> bool {
    context.worktrees.iter().map(|tree| tree.abs_path.clone()).eq(
        project.visible_worktrees(cx).map(|tree| tree.read(cx).abs_path()),
    )
}

pub(crate) fn wait_for_antigravity_context(
    embedded_project: Option<Entity<project::Project>>,
    context: Entity<ProjectContext>,
    registry: Entity<crate::ContextServerRegistry>,
    cx: &mut App,
) -> Task<Result<()>> {
    let (wake, mut changed) = mpsc::unbounded();
    let context_subscription = cx.observe(&context, {
        let wake = wake.clone();
        move |_, _| { wake.unbounded_send(()).log_err(); }
    });
    let rules_subscription = cx.observe_global::<UserAgentsMd>({
        let wake = wake.clone();
        move |_| { wake.unbounded_send(()).log_err(); }
    });
    let registry_subscription = cx.observe(&registry, move |_, _| { wake.unbounded_send(()).log_err(); });
    cx.spawn(async move |cx| {
        let _subscriptions = (context_subscription, rules_subscription, registry_subscription);
        let executor = cx.background_executor().clone();
        let ready = async {
            loop {
                let ready = cx.update(|cx| {
                    let rules = UserAgentsMd::global(cx).map(UserAgentsMd::state);
                    if let Some(UserAgentsMdState::Error(error)) = rules {
                        anyhow::bail!("无法读取个人规则：{error}");
                    }
                    let context = context.read(cx);
                    anyhow::Ok(!matches!(rules, Some(UserAgentsMdState::Loading))
                        && context.is_loaded()
                        && embedded_project.as_ref().is_none_or(|project| {
                            context_matches_worktrees(context, project.read(cx), cx)
                        })
                        && !registry.read(cx).loading_tools(cx))
                })?;
                if ready { return anyhow::Ok(()); }
                changed.next().await.context("项目已关闭")?;
            }
        };
        ready.with_timeout(Duration::from_secs(20), &executor).await
            .context("等待项目规则或 MCP 工具超时，请检查项目及 MCP 服务")?
    })
}

pub fn antigravity_tools(fs: Arc<dyn Fs>, store: Entity<ThreadStore>) -> AntigravityToolFactory {
    let service = std::sync::OnceLock::new();
    Arc::new(move |project, log, plan, cx| {
        let agent = service.get_or_init(|| {
            NativeAgent::new(store.clone(), Templates::new(), fs.clone(), cx)
        }).clone();
        let state = agent.update(cx, |agent, cx| {
            agent.ensure_skills_scan_started(cx);
            let id = agent.get_or_create_project_state(&project, cx);
            let templates = agent.templates.clone();
            agent.projects.get_mut(&id).map(|state| {
                state.external_tools = true;
                (state.project_context.clone(), state.context_server_registry.clone(), templates)
            })
        });
        let Some((context, registry, templates)) = state else {
            return Task::ready(Err(anyhow!("无法加载 Weft 项目上下文")));
        };
        let ready = wait_for_antigravity_context(None, context.clone(), registry.clone(), cx);
        let fs = fs.clone();
        cx.spawn(async move |cx| {
            ready.await?;
            let environment = Rc::new(DeferredEnvironment::default());
            let thread = cx.new(|cx| {
                let mut thread = Thread::new_external_tools(
                    project.clone(), context, registry, templates, log, plan, cx,
                );
                thread.add_default_tools(environment.clone(), cx);
                thread.add_tool(SkillTool::with_body_resolver(
                    skills_resolver_for_project(agent.downgrade(), project.entity_id()),
                    skill_body_resolver_for_project(project, fs),
                ));
                thread
            });
            Ok(Rc::new(Tools { agent, thread, environment, actions: OnceCell::new() }) as Rc<dyn AntigravityTools>)
        })
    })
}

fn session_tools(thread: &AcpThread) -> Option<Rc<Tools>> {
    let connection = thread.connection().clone().downcast::<agent_servers::AcpConnection>()?;
    let tools: Rc<dyn Any> = connection.antigravity_tools(thread.session_id())?;
    tools.downcast().ok()
}

pub fn antigravity_tool_thread(thread: &AcpThread) -> Option<Entity<Thread>> {
    Some(session_tools(thread)?.thread.clone())
}

pub fn load_antigravity_subagent(
    parent: &Entity<AcpThread>,
    session_id: acp_v2::SessionId,
    cx: &mut App,
) -> Option<Task<Result<()>>> {
    let tools = session_tools(parent.read(cx))?;
    let load = tools.environment.clone().resume_subagent(session_id, cx);
    Some(cx.spawn(async move |_| load.await.map(drop)))
}

struct Tools {
    agent: Entity<NativeAgent>,
    thread: Entity<Thread>,
    environment: Rc<DeferredEnvironment>,
    actions: OnceCell<Subscription>,
}

impl AntigravityTools for Tools {
    fn system_prompt(&self, model: &str, defer_system_information: bool, cx: &App) -> Result<String> {
        self.thread.read(cx).external_system_prompt(model, defer_system_information, cx)
    }

    fn catalog(&self, cx: &mut App) -> Vec<serde_json::Value> {
        if let Some(environment) = self.environment.0.get()
            && let Some(owner) = environment.acp_thread.upgrade()
        {
            let plan = owner.read(cx).plan_mode();
            self.thread.update(cx, |thread, cx| thread.select_external_profile(plan, cx));
        }
        self.thread.read(cx).external_catalog(cx)
    }

    fn bind(&self, thread: &Entity<AcpThread>, cx: &mut App) -> Result<()> {
        let id = thread.read(cx).session_id().clone();
        self.environment.0.set(Rc::new(NativeThreadEnvironment {
            agent: self.agent.downgrade(),
            thread: self.thread.downgrade(),
            acp_thread: thread.downgrade(),
        })).map_err(|_| anyhow!("Weft 工具已绑定另一会话"))?;
        self.thread.update(cx, |thread, _| thread.bind_external_id(id));
        self.actions.set(cx.subscribe(thread, |thread, event, cx| {
            use acp_thread::AcpThreadEvent;
            if matches!(event, AcpThreadEvent::ToolAuthorizationRequested(_)
                | AcpThreadEvent::ToolAuthorizationReceived(_)
                | AcpThreadEvent::ElicitationRequested(_)
                | AcpThreadEvent::ElicitationResponded(_))
            {
                thread.update(cx, |thread, cx| thread.sync_local_action_state(cx));
            }
        })).map_err(|_| anyhow!("重复监听 Antigravity 会话"))?;
        Ok(())
    }

    fn begin(&self, content: Vec<acp_v2::ContentBlock>, cx: &mut App) -> Result<Option<String>> {
        let owner = &self.environment.get()?.acp_thread;
        let plan = owner.read_with(cx, |thread, _| thread.plan_mode())?;
        self.thread.update(cx, |thread, cx| {
            thread.select_external_profile(plan, cx);
            thread.begin_external_turn(owner.clone(), content, plan, cx)
        })
    }

    fn finish(&self, cx: &mut App) {
        self.thread.update(cx, |thread, cx| thread.finish_external_turn(cx));
    }

    fn history(&self, cx: &App) -> Result<serde_json::Value> {
        self.thread.read(cx).external_history()
    }

    fn restore(&self, history: serde_json::Value, cx: &mut App) -> Result<Vec<(String, serde_json::Value)>> {
        self.thread.update(cx, |thread, _| thread.restore_external_history(history))
    }

    fn replay(&self, cx: &mut App) -> Result<()> {
        let owner = self.environment.get()?.acp_thread.clone();
        self.thread.update(cx, |thread, cx| thread.replay_external_history(owner, cx));
        Ok(())
    }

    fn update_tool_preview(&self, id: &str, name: &str, pending: bool, cx: &mut App) {
        self.thread.update(cx, |thread, cx| thread.update_external_tool_preview(id, name, pending, cx));
    }

    fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
        cancellation: watch::Receiver<bool>,
        cx: &mut App,
    ) -> Task<Result<serde_json::Value>> {
        let call = self.environment.get().and_then(|environment| {
            let owner = environment.acp_thread.clone();
            let plan = owner.read_with(cx, |thread, _| thread.plan_mode())?;
            self.thread.update(cx, |thread, cx| {
                thread.select_external_profile(plan, cx);
                thread.external_call(owner, name, arguments, cancellation, cx)
            })
        });
        call.unwrap_or_else(|error| Task::ready(Err(error)))
    }
}

// agy requests tools/list before it returns the session ID needed to create AcpThread.
#[derive(Default)]
struct DeferredEnvironment(OnceCell<Rc<NativeThreadEnvironment>>);

impl DeferredEnvironment {
    fn get(&self) -> Result<&Rc<NativeThreadEnvironment>> {
        self.0.get().context("Antigravity 会话尚未绑定")
    }
}

impl ThreadEnvironment for DeferredEnvironment {
    fn create_terminal(
        &self,
        command: String,
        extra_env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<u64>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn TerminalHandle>>> {
        match self.get() {
            Ok(env) => env.create_terminal(command, extra_env, cwd, output_byte_limit, cx),
            Err(error) => Task::ready(Err(error)),
        }
    }

    fn create_subagent(
        &self, label: String, agent_type: Option<String>, model: Option<AgentModelId>, cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        self.get()?.create_subagent(label, agent_type, model, cx)
    }

    fn create_context_search(&self, model: LanguageModel, cx: &mut App) -> Result<Rc<dyn SubagentHandle>> {
        self.get()?.create_context_search(model, cx)
    }

    fn resume_subagent(
        self: Rc<Self>, session_id: acp_v2::SessionId, cx: &mut App,
    ) -> Task<Result<Rc<dyn SubagentHandle>>> {
        match self.get() {
            Ok(env) => env.clone().resume_subagent(session_id, cx),
            Err(error) => Task::ready(Err(error)),
        }
    }
}
