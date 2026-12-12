use anyhow::{Context, Result};
use gpui::{App, AsyncApp, Entity, Global, Task, WeakEntity};
use lsp::LanguageServer;

use crate::LspStore;

const LOGGER: zlog::Logger = zlog::scoped!("json-schema");

/// https://github.com/Microsoft/vscode/blob/main/extensions/json-language-features/server/README.md#schema-content-request
///
/// Represents a "JSON 语言服务器特有的、非标准化的 LSP 扩展" with which the vscode-json-language-server
/// can request the contents of a schema that is associated with a uri scheme it does not support.
/// In our case, we provide the uris for actions on server startup under the `weft://schemas/action/{normalize_action_name}` scheme.
/// We can then respond to this request with the schema content on demand, thereby greatly reducing the total size of the JSON we send to the server on startup
struct SchemaContentRequest {}

impl lsp::request::Request for SchemaContentRequest {
    type Params = Vec<String>;

    type Result = String;

    const METHOD: &'static str = "vscode/content";
}

type SchemaRequestHandler = fn(Entity<LspStore>, String, &mut AsyncApp) -> Task<Result<String>>;
pub struct SchemaHandlingImpl(SchemaRequestHandler);

impl Global for SchemaHandlingImpl {}

pub fn register_schema_handler(handler: SchemaRequestHandler, cx: &mut App) {
    debug_assert!(
        !cx.has_global::<SchemaHandlingImpl>(),
        "SchemaHandlingImpl 已注册"
    );
    cx.set_global(SchemaHandlingImpl(handler));
}

struct SchemaContentsChanged {}

impl lsp::notification::Notification for SchemaContentsChanged {
    const METHOD: &'static str = "json/schemaContent";
    type Params = String;
}

pub fn notify_schemas_changed(lsp_store: Entity<LspStore>, uris: &[String], cx: &App) {
    zlog::trace!(LOGGER => "通知 URI 的 schema 变更: {:?}", uris);
    let servers = lsp_store.read_with(cx, |lsp_store, _| {
        let mut servers = Vec::new();
        let Some(local) = lsp_store.as_local() else {
            return servers;
        };

        for states in local.language_servers.values() {
            let json_server = match states {
                super::LanguageServerState::Running {
                    adapter, server, ..
                } if adapter.adapter.is_primary_zed_json_schema_adapter() => server.clone(),
                _ => continue,
            };

            servers.push(json_server);
        }
        servers
    });
    for server in servers {
        for uri in uris {
            zlog::trace!(LOGGER => "正在通知服务器 {NAME} (id {ID:?}) URI 的 schema 变更: {uri:?}",
                NAME = server.name(),
                ID = server.server_id()
            );
            if let Err(error) = server.notify::<SchemaContentsChanged>(uri.clone()) {
                zlog::error!(
                    LOGGER => "无法通知服务器 {NAME} (id {ID:?}) URI 的 schema 变更 {uri:?}: {error:#}",
                        NAME = server.name(),
                        ID = server.server_id(),
                );
            }
        }
    }
}

pub fn register_requests(lsp_store: WeakEntity<LspStore>, language_server: &LanguageServer) {
    language_server
        .on_request::<SchemaContentRequest, _, _>(move |params, cx| {
            let handler = cx.try_read_global::<SchemaHandlingImpl, _>(|handler, _| handler.0);
            let mut cx = cx.clone();
            let uri = params.clone().pop();
            let lsp_store = lsp_store.clone();
            let resolution = async move {
                let lsp_store = lsp_store.upgrade().context("LSP store has been dropped")?;
                let uri = uri.context("No URI")?;
                let handle_schema_request = handler.context("No schema handler registered")?;
                handle_schema_request(lsp_store, uri, &mut cx).await
            };
            async move {
                zlog::trace!(LOGGER => "正在处理 schema 请求:{:?}", &params);
                let result = resolution.await;
                match &result {
                    Ok(content) => {zlog::trace!(LOGGER => "Schema 请求已解析,schema 大小为 {}B", content.len());},
                    Err(err) => {zlog::warn!(LOGGER => "Schema 请求失败:{}", err);},
                }
                result
            }
        })
        .detach();
}
