use super::*;
use crate::{ContextServerRegistry, Templates, Thread};
use agent_settings::{AgentProfileId, AgentSettings, builtin_profiles};
use gpui::{AppContext as _, Entity, TestAppContext};
use serde_json::json;
use settings::Settings as _;
use util::test::TempTree;

struct Fixture {
    run: Arc<Run>,
    owner: Entity<Thread>,
    provider: Arc<language_model::fake_provider::FakeLanguageModelProvider>,
    _directory: TempTree,
}

async fn fixture(cx: &mut TestAppContext) -> Fixture {
    fixture_for(cx, CollaborationMode::Deliver, false).await
}

async fn fixture_for(cx: &mut TestAppContext, mode: CollaborationMode, input_only: bool) -> Fixture {
    let provider = crate::tests::init_test(cx);
    let directory = TempTree::new(json!({"project":{"a.txt":"a", "b.txt":"b"}}));
    let root = directory.path().join("project");
    let fs = ::fs::FakeFs::new(cx.executor());
    let contents = if mode == CollaborationMode::Investigate { json!({"a.txt":"a","b.txt":"b"}) } else { json!({}) };
    fs.insert_tree(&root, contents).await;
    let roots = (!input_only).then_some(root.as_path()).into_iter().collect::<Vec<_>>();
    let project = project::Project::test(fs, roots, cx).await;
    let root = if input_only {
        directory.path().join("ai/collaboration/workspace-less").join(digest(b"test-session"))
    } else { root };
    let files = project.read_with(cx, |project, cx| match mode {
        CollaborationMode::Deliver => FilePolicy::for_project(project, &root, cx),
        CollaborationMode::Investigate => FilePolicy::for_analysis(project, &root, cx),
    })
        .expect("file policy");
    let context = cx.new(|_| prompt_store::ProjectContext::default());
    let servers = project.read_with(cx, |project, _| project.context_server_store());
    let registry = cx.new(|cx| ContextServerRegistry::new(servers, cx));
    let owner = cx.new(|cx| {
        let mut thread = Thread::new(project, context, registry, Templates::new(), Some(provider.model("fake")), cx);
        thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx);
        thread
    });
    let selected = crate::LanguageModels::model_id(&provider.model("fake")).to_string();
    let run = Run::start(root, files, "task".into(), vec![selected, "two".into()], Control::default())
        .expect("start collaboration");
    Fixture { run, owner, provider, _directory: directory }
}

fn start_workers(run: &Run) {
    run.change(|state| { state.phase = Phase::Running; Ok(()) }).expect("running");
    for index in 0..2 {
        if index == 1 {
            run.change(|state| {
                state.first_task_deadline = Some(Instant::now());
                Ok(())
            }).expect("expire initial task wait");
        }
        let (turn, _) = run.begin_turn(index, 1).expect("begin");
        run.acknowledge_turn(turn).expect("receipt");
    }
}

#[gpui::test]
async fn recover_missing_preparation_directory(cx: &mut TestAppContext) {
    let Fixture { run, _directory, .. } = fixture(cx).await;
    let root = run.root.clone();
    let files = run.files.clone();
    let id = run.snapshot().id.clone();
    fs::remove_dir(&run.directory).expect("simulate interruption before directory creation");
    drop(run);
    let closed = Run::recover(root.clone(), id, files.clone()).expect("recover orphan");
    assert_eq!(closed.snapshot().phase, Phase::Cancelled);
    Run::start(root, files, "new".into(), vec!["a".into(), "b".into()], Control::default())
        .expect("lock released");
}

#[gpui::test]
async fn contention_and_stale_call(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    start_workers(run);
    let create = run.bind_call(0, "create".into()).expect("create call");
    let task = run.call(create, "delm_task_create", json!({"idempotency_key":"create", "title":"task", "description":"scope"})).await.expect("create");
    let args = json!({"idempotency_key":"claim", "task_id":task["task_id"]});
    let first = run.bind_call(0, "claim".into()).expect("first");
    let second = run.bind_call(1, "claim".into()).expect("second");
    let (first, second) = futures::join!(run.call(first, "delm_task_claim", args.clone()), run.call(second, "delm_task_claim", args));
    assert_ne!(first.is_ok(), second.is_ok());
    let stale = run.bind_call(0, "status".into()).expect("status");
    run.update("changed goal".into()).expect("update");
    assert!(run.call(stale, "delm_status", json!({})).await.is_err());
    assert_eq!(run.snapshot().phase, Phase::Running);
}

#[gpui::test]
async fn resume_partial_import_without_overwriting_local_edits(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    start_workers(run);
    let source = run.member_path(0);
    let target = run.member_path(1);
    for folder in [&source, &target, &run.directory.join("base")] {
        fs::create_dir(folder).expect("worktree");
        for name in ["a.txt", "b.txt"] {
            fs::copy(run.root.join(name), folder.join(name)).expect("base file");
        }
    }
    fs::write(source.join("a.txt"), "new a").expect("edit a");
    fs::write(source.join("b.txt"), "new b").expect("edit b");
    let publication = run.call(run.bind_call(0, "publish".into()).expect("publish"), "delm_publish",
        json!({"paths":["a.txt","b.txt"], "summary":"changes", "idempotency_key":"publish"})).await.expect("published");
    let args = json!({"publication_id":publication["publication_id"], "idempotency_key":"import"});
    let apply = || async {
        let mut call = run.bind_call(1, "apply".into())?;
        call.operations = run.import_operations(1, &args)?;
        run.call(call, "delm_apply", args.clone()).await
    };
    let backup = run.directory.join("backup-b");
    let before = workspace::version(&target.join("b.txt")).expect("version");
    let after = workspace::version(&source.join("b.txt")).expect("version");
    let fingerprint = digest(&serde_json::to_vec(&("delm_apply", &args)).expect("request"));
    run.change(|state| {
        state.journal.push(json!({"key":"1:1:1:import", "fingerprint":fingerprint, "files":[
            ["a.txt",workspace::version(&target.join("a.txt"))?,workspace::version(&source.join("a.txt"))?,run.directory.join("backup-a")],
            ["b.txt",before,after,backup]
        ]}));
        Ok(())
    }).expect("intent");
    fs::rename(target.join("a.txt"), run.directory.join("backup-a")).expect("backup a");
    fs::write(target.join("a.txt"), "new a").expect("first file applied");
    fs::rename(target.join("b.txt"), &backup).expect("interrupted after backup");
    fs::write(target.join("b.txt"), "independent change").expect("concurrent edit");
    assert!(apply().await.is_err());
    assert_eq!(fs::read_to_string(target.join("b.txt")).expect("unchanged"), "independent change");
    fs::remove_file(target.join("b.txt")).expect("restore interruption");
    let result = apply().await.expect("resume");
    assert_eq!(apply().await.expect("replay"), result);
    assert_eq!(fs::read_to_string(target.join("a.txt")).expect("a"), "new a");
    assert_eq!(fs::read_to_string(target.join("b.txt")).expect("b"), "new b");
    assert_eq!(fs::read_to_string(backup).expect("original"), "b");
}

fn active_member(fixture: &Fixture, cx: &mut TestAppContext) -> Entity<Thread> {
    start_workers(&fixture.run);
    let selected = fixture.provider.model("fake");
    let owner = &fixture.owner;
    let project = owner.read_with(cx, |thread, _| thread.project().clone());
    let context = cx.new(|_| prompt_store::ProjectContext::default());
    let servers = project.read_with(cx, |project, _| project.context_server_store());
    let registry = cx.new(|cx| ContextServerRegistry::new(servers, cx));
    cx.new(|cx| {
        let mut thread = Thread::new(project, context, registry, Templates::new(), Some(selected), cx);
        let mut tools = Vec::new();
        tools::install(&mut thread, owner.downgrade(), fixture.run.clone(), 0, &mut tools);
        thread.bind_collaboration(owner.read(cx).id().clone(), "instructions".into(), tools);
        thread
    })
}

#[gpui::test]
async fn compaction_uses_only_the_selected_member_model(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let member = active_member(&fixture, cx);
    let provider = &fixture.provider;
    let selected = provider.model("fake");
    let other = provider.model("compaction");
    cx.update(|cx| language_model::LanguageModelRegistry::global(cx)
        .update(cx, |registry, cx| registry.set_compaction_model(Some(other.clone()), cx)));
    let _events = member.update(cx, |thread, cx| {
        let style = thread.project().read(cx).path_style(cx);
        thread.push_acp_user_block(acp_thread::ClientUserMessageId::new(), ["selected history".into()], style, cx).expect("prompt");
        thread.compact(acp_thread::ClientUserMessageId::new(), cx).expect("compact")
    });
    cx.run_until_parked();
    assert_eq!(provider.pending_completions_for(&selected).len(), 1);
    assert!(provider.pending_completions_for(&other).is_empty());
}

#[gpui::test]
async fn revoked_owner_cannot_dispatch_requests(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let owner = &fixture.owner;
    let member = active_member(&fixture, cx);
    owner.read_with(cx, |thread, cx| fixture.run.validate_owner(thread, cx)).expect("valid owner");
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.subagents.enabled = false;
        AgentSettings::override_global(settings, cx);
    });
    assert!(owner.read_with(cx, |thread, cx| fixture.run.validate_owner(thread, cx)).is_err());
    let _events = member.update(cx, |thread, cx| thread.send(acp_thread::ClientUserMessageId::new(), ["private task"], cx)).expect("turn");
    cx.run_until_parked();
    assert!(fixture.provider.pending_completions().is_empty());
}

#[gpui::test]
async fn scan_prunes_excluded_directories_and_applies_local_ignore_rules(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    let cache = run.root.join("target");
    fs::create_dir_all(cache.join("cache")).expect("cache directory");
    fs::write(cache.join("cache/output"), "ignored").expect("cache output");
    let read = || workspace::Baseline::read(&run.root, &run.files, Instant::now() + Duration::from_secs(30), &run.control);
    let base = read().await.expect("disk snapshot");
    assert!(base.excludes("target/cache/new"));
    assert!(!base.excludes("targeted/file"));
    assert!(!base.directories.contains("target"));
    fs::write(run.root.join(".gitignore"), "*.txt\n!a.txt\n").expect("ignore");
    let base = read().await.expect("filtered snapshot");
    assert!(base.files.contains_key("a.txt"));
    assert!(base.excludes("b.txt"));
    assert!(base.excludes("target/cache/new"));
    assert!(!base.directories.contains("target/cache"));
}

#[gpui::test]
async fn freeze_captures_changed_and_empty_files_for_delivery(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    run.prepare().await.expect("prepare");
    let content = format!("{}end", "x".repeat(24 * 1024));
    fs::write(run.member_path(0).join("a.txt"), &content).expect("candidate");
    fs::write(run.member_path(0).join("empty.txt"), "").expect("empty file");
    run.change(|state| {
        state.phase = Phase::Freezing;
        state.candidate = Some(json!({"index":0, "declaration":{"artifacts":[]}}));
        Ok(())
    }).expect("freeze intent");
    run.freeze().await.expect("freeze");
    assert_eq!(run.snapshot().phase, Phase::Delivering);
    let frozen = run.frozen_path(1);
    assert_eq!(fs::read(frozen.join("before/a.txt")).expect("before"), b"a");
    assert_eq!(fs::read(frozen.join("after/a.txt")).expect("after"), content.as_bytes());
    assert!(fs::read(frozen.join("after/empty.txt")).expect("empty").is_empty());
    assert!(run.update("late update".into()).is_err());
}

async fn freeze_candidate(run: &Run) {
    run.prepare().await.expect("prepare isolated worktrees");
    fs::write(run.member_path(0).join("a.txt"), "updated").expect("candidate");
    run.change(|state| {
        state.phase = Phase::Freezing;
        state.candidate = Some(json!({"index":0, "declaration":{"artifacts":[]}}));
        Ok(())
    }).expect("freeze intent");
    run.freeze().await.expect("freeze");
    assert_eq!(run.snapshot().phase, Phase::Delivering);
}

#[gpui::test]
async fn directory_delivers_only_member_changes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    freeze_candidate(run).await;
    run.deliver(fixture.owner.downgrade(), &mut cx.to_async()).await.expect("file delivery");
    assert_eq!(fs::read(run.root.join("a.txt")).expect("delivered"), b"updated");
    assert_eq!(fs::read(run.root.join("b.txt")).expect("untouched"), b"b");
}

#[gpui::test]
async fn frozen_delivery_rechecks_permissions(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    freeze_candidate(run).await;
    let owner = &fixture.owner;
    owner.update(cx, |thread, cx| thread.set_profile(AgentProfileId(builtin_profiles::PLAN.into()), cx));
    let mut app = cx.to_async();
    let error = run.deliver(owner.downgrade(), &mut app).await.expect_err("revoked");
    assert!(error.to_string().contains("主会话"), "{error:#}");
    assert_eq!(fs::read(run.root.join("a.txt")).expect("original"), b"a");
    owner.update(cx, |thread, cx| thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx));
    let original = cx.update(|cx| {
        let original = AgentSettings::get_global(cx).clone();
        let mut settings = original.clone();
        settings.tool_permissions.tools.insert(Arc::from("edit_file"), agent_settings::ToolRules {
            default: Some(settings::ToolPermissionMode::Allow), always_allow: vec![], always_confirm: vec![],
            always_deny: vec![agent_settings::CompiledRegex::new(r"^project/a\.txt$", false).expect("pattern")],
            invalid_patterns: vec![],
        });
        AgentSettings::override_global(settings, cx);
        original
    });
    let error = run.deliver(owner.downgrade(), &mut app).await.expect_err("denied path");
    assert!(error.to_string().contains("目标写入未获授权"), "{error:#}");
    assert_eq!(fs::read(run.root.join("a.txt")).expect("original"), b"a");
    cx.update(|cx| AgentSettings::override_global(original, cx));
    run.deliver(owner.downgrade(), &mut app).await.expect("delivery");
    assert_eq!(fs::read(run.root.join("a.txt")).expect("delivered"), b"updated");
    assert_eq!(run.snapshot().phase, Phase::Completed);
}

async fn analysis_call(run: &Run, worker: usize, name: &str, mut args: Value) -> Result<Value> {
    let id = Uuid::new_v4().to_string();
    if args["idempotency_key"].is_null() { args["idempotency_key"] = json!(id); }
    run.call(run.bind_call(worker, id)?, name, args).await
}

fn current_turn(run: &Run, index: usize) -> WorkerTurn {
    let state = run.snapshot();
    WorkerTurn { index, revision: state.revision, generation: state.generation,
        turn: state.members.get(index).expect("worker").turn }
}

#[gpui::test]
async fn analysis_mounts_scratch_and_shares_native_tools(cx: &mut TestAppContext) {
    use agent_client_protocol::v2::schema as acp;
    use futures::StreamExt as _;

    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    run.prepare().await.expect("no COW required");
    assert!(run.snapshot().target_root.is_none());
    assert!(run.snapshot().isolation.is_none());
    assert!(!run.directory.join("baseline.json").exists());
    let scratch = run.analysis_worktree_path();
    assert_eq!(scratch, run.directory.join("scratch"));
    assert!(scratch.is_dir());
    let source = fixture.owner.read_with(cx, |thread, _| thread.project().clone());
    assert!(source.read_with(cx, |project, cx| run.validate_member_project(project, 0, cx)).is_err());
    let model = fixture.provider.update_model("fake", |model| model.supports_tools = true);
    let store = cx.new(crate::ThreadStore::new);
    let agent = cx.update(|cx| crate::NativeAgent::new(store, Templates::new(), run.files.fs.clone(), cx));
    let connection = crate::NativeAgentConnection(agent.clone());
    let parent = agent.update(cx, |agent, cx| agent.new_session(source.clone(), cx));
    let owner = cx.update(|cx| connection.thread(parent.read(cx).session_id(), cx)).expect("owner");
    let choice = owner.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx);
        thread.set_model(model, cx);
        MemberModel::from_parent(thread).expect("choice")
    });
    let fs = ::fs::FakeFs::new(cx.executor());
    fs.insert_tree(&scratch, json!({})).await;
    let project = project::Project::test(fs, [scratch.as_path()], cx).await;
    let session = cx.update(|cx| connection.collaboration_session(&parent, project, &choice, run.clone(), 0, false, cx))
        .expect("analysis member");
    let member = cx.update(|cx| connection.thread(session.read(cx).session_id(), cx)).expect("member");
    let servers = source.read_with(cx, |project, _| project.context_server_store());
    let (server, mut calls) = crate::tests::fake_context_server("shared", vec![context_server::types::Tool {
        name: "echo".into(), title: None, description: None, input_schema: json!({"type":"object"}),
        output_schema: None, annotations: None,
    }], cx);
    cx.run_until_parked();
    servers.update(cx, |store, cx| store.test_start_server(server, cx));
    cx.run_until_parked();
    start_workers(run);
    let (mut events, mut receiver) = crate::ToolCallEventStream::test();
    let external = fixture._directory.path().join("project/a.txt");
    let input = json!({"paths":[scratch, external]});
    let tool = member.read_with(cx, |thread, cx| {
        assert!(!thread.is_context_search());
        assert_eq!(thread.context_server_registry, owner.read(cx).context_server_registry);
        let binding = thread.collaboration.as_ref().expect("binding");
        assert!(!binding.is_isolated());
        events.collaboration = Some(binding.clone());
        assert!(events.isolated_member().is_none());
        for name in ["terminal", "read_file", "write_file", "edit_file", "delete_path", "list_directory", "grep",
            "find_path", "search_web", "fetch", "ask_user", "skill", "diagnostics", "delm_note", "delm_lock"] {
            assert!(thread.tool_for_invocation(name, cx).is_ok(), "{name}");
            binding.validate(name, cx).expect("active member");
        }
        for name in ["create_plan", "update_todos", "spawn_agent", "delm_service", "delm_check_begin", "delm_check_finish"] {
            assert!(thread.tool_for_invocation(name, cx).is_err(), "{name}");
            assert!(binding.validate(name, cx).is_err(), "{name}");
        }
        binding.validate_terminal(Some(&scratch), &format!("echo {}", external.display()), cx).expect("external path");
        binding.validate_mcp("mcp__shared__echo", &input, cx).expect("native MCP paths");
        thread.tool_for_invocation("mcp__shared__echo", cx).expect("shared MCP tool")
    });
    let task = cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
        AgentSettings::override_global(settings, cx);
        tool.run(crate::ToolInput::ready(input.clone()), events, cx)
    });
    let approval = receiver.expect_authorization().await;
    assert!(calls.try_recv().is_err());
    assert!(approval.response.send(acp_thread::SelectedPermissionOutcome::new(
        acp::PermissionOptionId::new("allow"), acp::PermissionOptionKind::AllowOnce,
    )).is_ok());
    let (request, respond) = calls.next().await.expect("approved request");
    assert_eq!(request.arguments, Some(input));
    assert!(respond.send(context_server::types::CallToolResponse {
        content: vec![context_server::types::ToolResponseContent::Text { text: "ok".into() }],
        is_error: None, meta: None, structured_content: None,
    }).is_ok());
    assert!(task.await.is_ok());
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        let profile = settings.profiles.get_mut(&AgentProfileId(builtin_profiles::WRITE.into())).expect("Agent profile");
        profile.tools.insert("fetch".into(), false);
        profile.enable_all_context_servers = false;
        AgentSettings::override_global(settings, cx);
        let thread = member.read(cx);
        assert!(thread.tool_for_invocation("fetch", cx).is_err());
        assert!(thread.tool_for_invocation("mcp__shared__echo", cx).is_err());
        assert!(thread.tool_for_invocation("search_web", cx).is_ok());
    });
    assert!(analysis_call(run, 0, "delm_service", json!({"action":"list"})).await.is_err());
    assert!(analysis_call(run, 0, "delm_note", json!({"name":"../other","text":"no"})).await.is_err());
    analysis_call(run, 0, "delm_complete", json!({"expected_revision":1,"outcome":"branch_done","summary":"done"})).await.expect("done");
    member.read_with(cx, |thread, cx| {
        let binding = thread.collaboration.as_ref().expect("binding");
        assert!(binding.validate_terminal(Some(&scratch), "echo done", cx).is_err());
        assert!(binding.validate_mcp("mcp__shared__echo", &json!({}), cx).is_err());
    });
    cx.update(|cx| connection.release_collaborator(&parent, &session, cx));
    run.control.stop();
    run.close_after_stop("stop").await.expect("close without isolation");
    let restored = Run::recover(run.root.clone(), run.snapshot().id.clone(), run.files.clone()).expect("recover");
    assert_eq!(restored.snapshot().phase, Phase::Cancelled);
    assert_eq!(restored.mode(), CollaborationMode::Investigate);
}

#[gpui::test]
async fn analysis_notes_converge_and_export_without_project_writes(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, false).await;
    let run = &fixture.run;
    run.prepare().await.expect("prepare");
    let root = &run.root;
    assert_eq!(run.analysis_worktree_path(), *root);
    assert!(run.snapshot().isolation.is_none());
    assert!(!run.directory.join("baseline.json").exists());
    assert!(!run.directory.join("scratch").exists());
    let source = root.join("a.txt");
    let link = fixture.owner.update(cx, |owner, cx| {
        let id = acp_thread::ClientUserMessageId::new();
        let style = owner.project().read(cx).path_style(cx);
        owner.push_acp_user_block(id.clone(), ["analysis".into()], style, cx).expect("user message");
        owner.mark_collaboration(&id, MemberModel::from_parent(owner).expect("model").id).expect("mark");
        let models = run.snapshot().members.iter().map(|member| member.model.clone()).collect();
        RoundLink::new(owner, root.clone(), &run.files, models, vec![]).expect("round link")
    });
    run.change(|state| { state.origin = Some(link.origin); Ok(()) }).expect("record origin");
    fixture.owner.read_with(cx, |owner, cx| {
        let project = owner.project().read(cx);
        run.validate_member_project(project, 0, cx).expect("selected directory");
        run.files.check_material(&source, project, cx).expect("allowed material");
        let input = FilePolicy::for_analysis(project, &input_root("attachments"), cx).expect("input mode");
        input.check_material(&source, project, cx).expect("explicit file without mounting project");
        assert!(run.files.check_material(&root.join(".env"), project, cx).is_err());
        assert!(run.files.check_material(&run.directory, project, cx).is_err());
    });
    assert!(run.files.check("private.key").is_err());
    assert!(run.files.check(".env").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&source, root.join("alias")).expect("link");
        assert!(run.files.checked_path(root, "alias").is_err());
    }
    let member = active_member(&fixture, cx);
    member.read_with(cx, |thread, cx| {
        let binding = thread.collaboration.as_ref().expect("binding");
        binding.validate_terminal(Some(root), &format!("echo {}", source.display()), cx).expect("selected root");
        binding.validate_mcp("mcp__shared__echo", &json!({"path":source}), cx).expect("selected root");
    });
    let complete = json!({"expected_revision":1,"outcome":"complete","summary":"combined"});
    assert!(analysis_call(run, 0, "delm_complete", complete.clone()).await.is_err());
    analysis_call(run, 0, "delm_note", json!({"name":"draft","text":"never publish"})).await.expect("private");
    assert!(analysis_call(run, 1, "delm_note", json!({"name":"draft"})).await.is_err());
    analysis_call(run, 1, "delm_note", json!({"name":"chapter","text":"original"})).await.expect("save");
    let publication = analysis_call(run, 1, "delm_publish", json!({"paths":["chapter"],"summary":"shared"})).await.expect("publish");
    analysis_call(run, 1, "delm_note", json!({"name":"chapter","text":"later edit"})).await.expect("revise");
    let import = json!({"publication_id":publication["publication_id"]});
    assert!(analysis_call(run, 1, "delm_apply", import.clone()).await.is_err());
    analysis_call(run, 0, "delm_apply", import).await.expect("import");
    assert_eq!(analysis_call(run, 0, "delm_note", json!({"name":"chapter"})).await.expect("copied")["text"], "original");
    for index in 0..2 {
        analysis_call(run, index, "delm_complete", json!({"expected_revision":1,"outcome":"branch_done","summary":"ready"})).await.expect("done");
        run.end_turn(current_turn(run, index), Ok(())).expect("end branch");
    }
    run.repair_idle(1).expect("select reporter");
    assert!(run.snapshot().ready(0));
    assert!(!run.snapshot().ready(1));
    let (turn, _) = run.begin_turn(0, 1).expect("summary");
    run.acknowledge_turn(turn).expect("accept");
    let mut complete = complete;
    complete["artifacts"] = json!(["chapter"]);
    analysis_call(run, 0, "delm_complete", complete).await.expect("report");
    run.end_turn(turn, Ok(())).expect("end");
    run.accept_candidate(1).expect("accept candidate");
    run.freeze().await.expect("freeze notes");
    run.finish_analysis().expect("save report");
    let handoff = run.handoff().expect("handoff");
    assert!(!handoff.verification_required);
    assert!(handoff.header.contains("combined"));
    assert!(!handoff.records.join(" ").contains("never publish"));
    let encoded = serde_json::to_value(&handoff).expect("serialize handoff");
    let round = Round::from_output(&encoded).expect("round");
    assert!(round.matches_files(&run.files));
    let mut other = run.files.clone();
    other.mode = CollaborationMode::Deliver;
    assert!(!round.matches_files(&other));
    let briefing = Round::prepare_briefing(&[round]).expect("read closed analysis");
    let prior = briefing.prompt(1, 2048).expect("previous report");
    assert!(prior.contains("combined") && !prior.contains("never publish"));
    assert!(run.export(root.clone(), false).await.is_err());
    let export = run.export(fixture._directory.path().to_path_buf(), false).await.expect("export");
    let report = fs::read_to_string(export.join("report.json")).expect("report");
    assert!(report.contains("original"));
    assert!(!report.contains("never publish") && !report.contains("later edit"));
    assert_eq!(fs::read(source).expect("unchanged"), b"a");
}

#[gpui::test]
async fn analysis_parent_and_retry_only_receive_the_current_request(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    run.prepare().await.expect("prepare");
    start_workers(run);
    for (worker, outcome) in [(1, "branch_done"), (0, "complete")] {
        analysis_call(run, worker, "delm_complete", json!({
            "expected_revision":1, "outcome":outcome, "summary":"current report"
        })).await.expect("declare");
        run.end_turn(current_turn(run, worker), Ok(())).expect("end");
    }
    run.accept_candidate(1).expect("candidate");
    run.freeze().await.expect("freeze");
    run.finish_analysis().expect("save");

    let model = fixture.provider.model("fake");
    let model_id = crate::LanguageModels::model_id(&model);
    let id = acp_thread::ClientUserMessageId::new();
    let (dispatch, started) = Dispatch::new(2, model_id.clone(), None, Control::default(), run.root.clone(), run.files.clone());
    let _events = fixture.owner.update(cx, |thread, cx| {
        let style = thread.project().read(cx).path_style(cx);
        thread.push_acp_user_block(acp_thread::ClientUserMessageId::new(), ["unrelated history".into()], style, cx).expect("old message");
        thread.push_acp_user_block(id.clone(), ["current question".into()], style, cx).expect("question");
        thread.mark_collaboration(&id, model_id).expect("mark");
        thread.send_existing_with_dispatch(Some(dispatch), cx).expect("dispatch")
    });
    cx.run_until_parked();
    let response = started.await.expect("started");
    assert!(response.send(Ok(run.handoff().expect("one-shot handoff"))).is_ok());
    let answer = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        let request = fixture.provider.pending_completions_for(&model).pop().expect("summary request");
        let text = request.messages.iter().map(|message| message.string_contents()).collect::<String>();
        assert!(text.contains("current question") && text.contains("current report"));
        assert!(!text.contains("unrelated history"));
        assert!(request.tools.is_empty());
        fixture.provider.send_text(&model, &request, "answer");
        fixture.provider.end_stream(&model, &request);
        cx.run_until_parked();
    };
    answer(cx);
    let _retry = fixture.owner.update(cx, |thread, cx| {
        let retry = thread.retry_dispatch(&id, None).expect("restore report");
        thread.resume_with_dispatch(retry, cx).expect("retry")
    });
    answer(cx);

    let _next = fixture.owner.update(cx, |thread, cx| {
        let style = thread.project().read(cx).path_style(cx);
        thread.push_acp_user_block(acp_thread::ClientUserMessageId::new(), ["ordinary follow-up".into()], style, cx).expect("follow-up");
        thread.send_existing(cx).expect("ordinary turn")
    });
    cx.run_until_parked();
    let request = fixture.provider.pending_completions_for(&model).pop().expect("ordinary request");
    assert!(request.messages.iter().any(|message| message.string_contents().contains("unrelated history")));
    fixture.provider.send_text(&model, &request, "done");
    fixture.provider.end_stream(&model, &request);
    cx.run_until_parked();
}

#[gpui::test]
async fn analysis_early_summary_drains_workers_and_expires_with_revision(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    start_workers(run);
    analysis_call(run, 0, "delm_task_create", json!({"title":"unfinished", "description":"remaining"})).await.expect("task");
    assert!(analysis_call(run, 0, "delm_complete", json!({"outcome":"complete","expected_revision":1,"summary":"too soon"})).await.is_err());
    run.request_converge(1).expect("manual summary");
    run.end_turn(current_turn(run, 0), Ok(())).expect("drain");
    run.repair_idle(1).expect("busy");
    assert!(!run.snapshot().ready(0));
    run.end_turn(current_turn(run, 1), Ok(())).expect("drain");
    run.repair_idle(1).expect("elect");
    assert!(run.snapshot().reporting());
    assert_eq!(run.snapshot().analysis_report()["unfinished"][0]["title"], "unfinished");
    run.update("additional requirement".into()).expect("update");
    assert!(!run.snapshot().reporting() && !run.snapshot().force_converge);
    assert!(run.request_converge(1).is_err());
    assert!(run.snapshot().ready(1));
}

#[gpui::test]
async fn analysis_lock_contention_wait_and_failure(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    start_workers(run);
    let acquire = json!({"action":"acquire","resource":"report:part","idempotency_key":"take"});
    for _ in 0..2 { analysis_call(run, 0, "delm_lock", acquire.clone()).await.expect("idempotent"); }
    assert_eq!(run.snapshot().locks.len(), 1);
    assert!(analysis_call(run, 1, "delm_lock", acquire.clone()).await.is_err());
    assert!(analysis_call(run, 1, "delm_lock", json!({"action":"release","resource":"report:part"})).await.is_err());
    analysis_call(run, 1, "delm_complete", json!({"outcome":"waiting","dependency":"lock:report:part","expected_revision":1,"summary":"wait"})).await.expect("waiting");
    run.end_turn(current_turn(run, 1), Ok(())).expect("end");
    assert!(!run.snapshot().ready(1));
    run.end_turn(current_turn(run, 0), Err(anyhow::anyhow!("failed"))).expect("release");
    assert!(run.snapshot().locks.is_empty() && run.snapshot().ready(1));
    let (turn, _) = run.begin_turn(1, 1).expect("resume");
    run.acknowledge_turn(turn).expect("acknowledge");
    analysis_call(run, 1, "delm_lock", acquire).await.expect("new holder");
    run.update("revision".into()).expect("update");
    assert!(run.snapshot().locks.is_empty());
}

#[gpui::test]
async fn analysis_citation_wakes_original_author_and_is_revision_scoped(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    start_workers(run);
    let finding = analysis_call(run, 0, "delm_status", json!({"finding":"observation","topic":"timing","severity":"info"})).await.expect("finding");
    let page = analysis_call(run, 1, "delm_list", json!({"collection":"findings","topic":"timing","finding_kind":"finding"})).await.expect("filtered");
    assert_eq!(page["items"][0]["severity"], "info");
    analysis_call(run, 0, "delm_complete", json!({"expected_revision":1,"outcome":"branch_done","summary":"done"})).await.expect("done");
    run.end_turn(current_turn(run, 0), Ok(())).expect("end");
    let citation = json!({"citation":{"sources":[finding["finding_id"]],"assessment":"refute","summary":"different time zone"},"idempotency_key":"review"});
    for _ in 0..2 { analysis_call(run, 1, "delm_status", citation.clone()).await.expect("refute"); }
    assert_eq!(run.snapshot().citations.len(), 1);
    let (turn, prompt) = run.begin_turn(0, 1).expect("wake on refutation");
    assert!(prompt.contains("different time zone"));
    run.acknowledge_turn(turn).expect("accept");
    run.update("new input".into()).expect("revision");
    run.end_turn(turn, Ok(())).expect("stale");
    let (turn, _) = run.begin_turn(0, 2).expect("new turn");
    run.acknowledge_turn(turn).expect("accept");
    assert!(analysis_call(run, 0, "delm_status", citation).await.is_err());
}

#[gpui::test]
async fn analysis_waiters_see_events_between_declaration_and_end(cx: &mut TestAppContext) {
    let fixture = fixture_for(cx, CollaborationMode::Investigate, true).await;
    let run = &fixture.run;
    start_workers(run);
    let entry = analysis_call(run, 0, "delm_status", json!({"finding":"example"})).await.expect("finding");
    let dependency = format!("finding:{}", entry["finding_id"]);
    analysis_call(run, 0, "delm_lock", json!({"action":"acquire","resource":"outline"})).await.expect("lock");
    analysis_call(run, 0, "delm_complete", json!({"outcome":"waiting","dependency":dependency,"expected_revision":1,"summary":"pending"})).await.expect("wait");
    analysis_call(run, 1, "delm_status", json!({"citation":{"sources":[entry["finding_id"]],"assessment":"confirm","summary":"matches"}})).await.expect("confirm");
    assert!(!run.snapshot().ready(0));
    run.end_turn(current_turn(run, 0), Ok(())).expect("end");
    assert!(run.snapshot().ready(0) && run.snapshot().locks.is_empty());
    let (turn, _) = run.begin_turn(0, 1).expect("resume");
    run.acknowledge_turn(turn).expect("accept");
    analysis_call(run, 0, "delm_complete", json!({"outcome":"branch_done","expected_revision":1,"summary":"done"})).await.expect("branch");
    run.end_turn(turn, Ok(())).expect("finish");
    assert!(!run.snapshot().ready(0));
    analysis_call(run, 1, "delm_task_create", json!({"title":"new work","description":"new analysis"})).await.expect("new task");
    assert!(run.snapshot().ready(0));
}

#[gpui::test]
async fn legacy_collaboration_defaults_to_delivery(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let run = &fixture.run;
    let mut raw = serde_json::to_value(run.snapshot().as_ref()).expect("encode");
    let fields = raw.as_object_mut().expect("object");
    for key in ["mode", "target_root", "force_converge", "summarizer", "locks", "lock_released_at"] { fields.remove(key); }
    let state: Snapshot = serde_json::from_value(raw).expect("old snapshot");
    assert_eq!(state.mode, CollaborationMode::Deliver);
    assert!(!state.can_request_converge());
    let model = crate::LanguageModels::model_id(&fixture.provider.model("fake"));
    let retry = Dispatch::summary(model, Some(&json!({"version":1}))).expect("legacy report");
    assert_eq!(retry.mode, CollaborationMode::Deliver);
    assert!(retry.scope.is_none());
    start_workers(run);
    assert!(analysis_call(run, 0, "delm_complete", json!({"outcome":"branch_done","expected_revision":1,"summary":"done"})).await.is_err());
    assert!(analysis_call(run, 0, "delm_lock", json!({"action":"acquire","resource":"report"})).await.is_err());
}
