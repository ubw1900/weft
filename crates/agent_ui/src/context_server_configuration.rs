use std::sync::Arc;

use context_server::ContextServerId;
use extension::ExtensionManifest;
use fs::Fs;
use gpui::WeakEntity;
use language::LanguageRegistry;
use settings::update_settings_file;
use ui::prelude::*;
use util::ResultExt;
use workspace::{MultiWorkspace, Workspace};

use crate::agent_configuration::ConfigureContextServerModal;

pub(crate) fn init(language_registry: Arc<LanguageRegistry>, fs: Arc<dyn Fs>, cx: &mut App) {
    let Some(extension_events) = extension::ExtensionEvents::try_global(cx) else {
        log::info!(
            "未找到扩展事件全局对象。跳过上下文服务器配置向导"
        );
        return;
    };

    cx.subscribe(&extension_events, move |_, event, cx| match event {
        extension::Event::ExtensionUninstalled(manifest) => {
            remove_context_server_settings(
                manifest.context_servers.keys().cloned().collect(),
                fs.clone(),
                cx,
            );
        }
        extension::Event::ExtensionInstalled(manifest)
        | extension::Event::ConfigureExtensionRequested(manifest) => {
            let Some(multi_workspace) = cx
                .active_window()
                .and_then(|window| window.downcast::<MultiWorkspace>())
            else {
                return;
            };
            multi_workspace
                .update(cx, |multi_workspace, window, cx| {
                    show_configure_mcp_modal(
                        language_registry.clone(),
                        manifest,
                        multi_workspace.workspace().downgrade(),
                        window,
                        cx,
                    );
                })
                .log_err();
        }
        extension::Event::ExtensionsInstalledChanged => {}
    })
    .detach();
}

fn remove_context_server_settings(
    context_server_ids: Vec<Arc<str>>,
    fs: Arc<dyn Fs>,
    cx: &mut App,
) {
    update_settings_file(fs, cx, move |settings, _| {
        settings
            .project
            .context_servers
            .retain(|server_id, _| !context_server_ids.contains(server_id));
    });
}

fn show_configure_mcp_modal(
    language_registry: Arc<LanguageRegistry>,
    manifest: &Arc<ExtensionManifest>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<'_, MultiWorkspace>,
) {
    let ids = manifest.context_servers.keys().cloned().collect::<Vec<_>>();
    if ids.is_empty() {
        return;
    }

    window
        .spawn(cx, async move |cx| {
            for id in ids {
                let Some(task) = cx
                    .update(|window, cx| {
                        ConfigureContextServerModal::show_modal_for_existing_server(
                            ContextServerId(id.clone()),
                            language_registry.clone(),
                            workspace.clone(),
                            window,
                            cx,
                        )
                    })
                    .ok()
                else {
                    continue;
                };
                task.await.log_err();
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use context_server::ContextServerCommand;
    use gpui::TestAppContext;
    use project::{
        FakeFs, Project,
        project_settings::{ContextServerSettings, ProjectSettings},
    };
    use settings::Settings as _;

    #[gpui::test]
    async fn test_configure_extension_only_opens_modal_in_active_workspace(
        cx: &mut TestAppContext,
    ) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        cx.update(|cx| {
            extension::init(cx);
            let mut settings = ProjectSettings::get_global(cx).clone();
            settings.context_servers.insert(
                "slack".into(),
                ContextServerSettings::Stdio {
                    // The modal only reads these settings; an enabled server would be
                    // spawned as a real process by the worktree-less test projects.
                    enabled: false,
                    remote: false,
                    command: ContextServerCommand {
                        path: "slack-mcp-server".into(),
                        args: Vec::new(),
                        env: None,
                        timeout: None,
                    },
                },
            );
            ProjectSettings::override_global(settings, cx);
            init(language_registry, fs.clone(), cx);
        });

        let active_project = Project::test(fs.clone(), [], cx).await;
        let background_project = Project::test(fs, [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(active_project, window, cx));
        let (active_workspace, background_workspace) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let active_workspace = multi_workspace.workspace().clone();
                let background_workspace =
                    cx.new(|cx| Workspace::test_new(background_project, window, cx));
                multi_workspace.add(background_workspace.clone(), window, cx);
                (active_workspace, background_workspace)
            })
            .expect("多工作区窗口应该存在");
        cx.run_until_parked();

        let manifest = Arc::new(
            serde_json::from_value::<ExtensionManifest>(serde_json::json!({
                "id": "slack",
                "name": "Slack",
                "version": "1.0.0",
                "schema_version": 1,
                "context_servers": {
                    "slack": {}
                }
            }))
            .expect("测试扩展清单应能反序列化"),
        );
        cx.update(|cx| {
            let extension_events = extension::ExtensionEvents::try_global(cx)
                .expect("扩展事件应已初始化");
            extension_events.update(cx, |extension_events, cx| {
                extension_events.emit(extension::Event::ConfigureExtensionRequested(manifest), cx);
            });
        });
        cx.run_until_parked();

        assert!(
            active_workspace.read_with(cx, |workspace, cx| workspace
                .active_modal::<ConfigureContextServerModal>(cx)
                .is_some()),
            "活动工作区应显示配置模态框"
        );
        assert!(
            background_workspace.read_with(cx, |workspace, cx| workspace
                .active_modal::<ConfigureContextServerModal>(cx)
                .is_none()),
            "后台工作区不应收到隐藏的配置模态框"
        );
    }
}
