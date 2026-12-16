use super::editor::EditorExtensionImports;
use anyhow::{Context as _, Result, ensure};
use settings::EditorExtensionGrant;
use std::{fs, io::Read, net::Ipv4Addr, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tgrep_core::rooted::RootedDir;
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream, task::spawn_blocking, time::timeout};
use util::paths::SanitizedPath;
use wasmtime::component::ResourceTable;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

enum SaveScope {
    SingleFile,
    Project(Arc<RootedDir>),
}

pub(crate) struct EditorState {
    ctx: WasiCtx,
    table: ResourceTable,
    grant: EditorExtensionGrant,
    pub(crate) options: String,
    scope: Option<SaveScope>,
    transport_result: Option<bool>,
}

impl EditorState {
    pub(crate) fn new(grant: EditorExtensionGrant, options: String) -> Self {
        Self {
            ctx: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            grant,
            options,
            scope: None,
            transport_result: None,
        }
    }

    pub(crate) async fn probe_local_tcp(&mut self) -> bool {
        let Some(port) = self.grant.port else { return false };
        matches!(timeout(Duration::from_secs(2), TcpStream::connect((Ipv4Addr::LOCALHOST, port))).await, Ok(Ok(_)))
    }

    pub(crate) async fn begin_save(&mut self, root: Arc<Path>, path: PathBuf) -> Result<String> {
        let (scope, path) = spawn_blocking(move || {
            let relative = path.strip_prefix(root.as_ref())?;
            if relative.as_os_str().is_empty() {
                return anyhow::Ok((SaveScope::SingleFile, display_path(&fs::canonicalize(&path)?)?));
            }
            let directory = Arc::new(RootedDir::open(&root)?);
            ensure!(SanitizedPath::new(directory.canonical_path()).as_path() == SanitizedPath::new(&root).as_path(),
                "项目根目录已变化，请重新打开项目");
            let resolved = project_path(directory.canonical_path(), relative)?;
            Ok((SaveScope::Project(directory), display_path(&resolved)?))
        }).await??;
        self.scope = Some(scope);
        Ok(path)
    }

    pub(crate) fn finish_save(&mut self) -> Option<bool> {
        self.scope = None;
        self.transport_result.take()
    }

    async fn read_file(&mut self, path: &str) -> Result<(String, String)> {
        ensure!(self.grant.read_project_files, "未授权项目文件读取");
        let Some(SaveScope::Project(directory)) = &self.scope else {
            anyhow::bail!("只能在目录项目的保存回调中读取依赖");
        };
        let directory = directory.clone();
        let path = PathBuf::from(path);
        spawn_blocking(move || {
            let root = directory.canonical_path();
            let resolved = project_path(root, &path)?;
            // Canonicalization permits in-project aliases. Only the pinned directory may open the file.
            let mut file = directory.open_file(resolved.strip_prefix(root)?)?;
            let mut content = String::new();
            file.read_to_string(&mut content)?;
            Ok((display_path(&resolved)?, content))
        }).await?
    }

    async fn request(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        ensure!(self.scope.is_some() && self.transport_result.is_none(), "每次保存只允许一次请求");
        let port = self.grant.port.context("未授权本机 TCP 端口")?;
        self.transport_result = Some(false);
        let response = timeout(Duration::from_secs(5), async {
            let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
            socket.write_all(payload).await?;
            socket.shutdown().await?;
            let mut bytes = Vec::new();
            const RESPONSE_LIMIT: u64 = 1024 * 1024;
            socket.take(RESPONSE_LIMIT + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= RESPONSE_LIMIT, "本机服务响应超过 1 MiB");
            anyhow::Ok(bytes)
        }).await.context("本机服务请求超时")??;
        self.transport_result = Some(true);
        Ok(response)
    }
}

fn display_path(path: &Path) -> Result<String> {
    Ok(SanitizedPath::new(path).as_path().to_str().context("路径不是 UTF-8")?.to_owned())
}

fn project_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let root_path = SanitizedPath::new(root).as_path();
    let candidate = root_path.join(SanitizedPath::new(path).as_path());
    ensure!(candidate.starts_with(root_path), "路径不在当前项目内: {}", path.display());
    let resolved = fs::canonicalize(&candidate)?;
    ensure!(resolved.starts_with(root), "路径指向项目外: {}", path.display());
    Ok(resolved)
}

impl wasmtime::component::HasData for EditorState {
    type Data<'a> = &'a mut Self;
}

impl WasiView for EditorState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.ctx, table: &mut self.table }
    }
}

impl EditorExtensionImports for EditorState {
    async fn read_project_file(&mut self, path: String) -> wasmtime::Result<Result<(String, String), String>> {
        Ok(self.read_file(&path).await.map_err(|error| format!("{path}: {error:#}")))
    }

    async fn request_local_tcp(&mut self, payload: Vec<u8>) -> wasmtime::Result<Result<Vec<u8>, String>> {
        Ok(self.request(&payload).await.map_err(|error| format!("{error:#}")))
    }
}
