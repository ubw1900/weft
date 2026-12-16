use super::{WasmHost, parse_wasm_extension_version};
use crate::wasm_host::editor_io::EditorState;
use anyhow::{Context as _, Result, ensure};
use extension::ExtensionManifest;
use gpui::AsyncApp;
use std::sync::Arc;
use wasmtime::{Store, component::{Component, Linker}};

wasmtime::component::bindgen!({
    path: "../zed_lite_editor_api/wit",
    imports: { default: async | trappable },
    exports: { default: async },
});

pub(crate) struct EditorInstance {
    pub(crate) bindings: EditorExtension,
    pub(crate) store: Store<EditorState>,
}

impl WasmHost {
    pub(crate) async fn load_editor(
        self: &Arc<Self>,
        bytes: Vec<u8>,
        manifest: &ExtensionManifest,
        state: EditorState,
        cx: &AsyncApp,
    ) -> Result<(EditorInstance, Registration)> {
        manifest.validate_editor()?;
        let editor = manifest.editor.as_ref().context("缺少编辑器扩展声明")?;
        let expected = semver::Version::new(u64::from(editor.api_version), 0, 0);
        let id = manifest.id.clone();
        let engine = self.engine.clone();
        let component = cx.background_executor().spawn(async move {
            let version = parse_wasm_extension_version(&id, &bytes)?;
            ensure!(version == expected, "{id} 的接口版本 {version} 与清单 {expected} 不匹配");
            Component::from_binary(&engine, &bytes).map_err(anyhow::Error::from)
        }).await?;
        let engine = self.engine.clone();
        gpui_tokio::Tokio::spawn(cx, async move {
            // Editor extensions must not inherit the standard extension's process or filesystem imports.
            let mut linker = Linker::new(&engine);
            wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
            EditorExtension::add_to_linker::<_, EditorState>(&mut linker, |state| state)?;
            let options = state.options.clone();
            let mut store = Store::new(&engine, state);
            store.set_epoch_deadline(1);
            store.epoch_deadline_async_yield_and_update(1);
            let (bindings, registration) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                let bindings = EditorExtension::instantiate_async(&mut store, &component, &linker).await?;
                let registration = bindings.call_initialize(&mut store, &options).await?
                    .map_err(anyhow::Error::msg)?;
                anyhow::Ok((bindings, registration))
            }).await.context("编辑器扩展初始化超时")??;
            anyhow::Ok((EditorInstance { bindings, store }, registration))
        }).await?
    }
}
