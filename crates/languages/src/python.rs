use anyhow::Result;
use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use collections::HashMap;
use futures::{StreamExt as _, lock::OwnedMutexGuard};
use github_releases::{
    AssetKind, GitHubLspBinaryVersion, GithubBinaryMetadata, download_server_binary,
    latest_github_release,
};
use gpui::{App, AsyncApp, Entity, SharedString, Task};
use language::language_settings::LanguageSettings;
use language::{
    Buffer, ContextLocation, ContextProvider, DynLspInstaller, LanguageName, LanguageToolchainStore,
    LspAdapter, LspAdapterDelegate, LspInstaller, ManifestName, ManifestProvider, ManifestQuery,
    Symbol, Toolchain,
};
use lsp::{CompletionItemKind, LanguageServerBinary, Uri};
use lsp::{LanguageServerBinaryOptions, LanguageServerName};
use managed_resources::ManagedResourceStore;
use node_runtime::VersionStrategy;
use project::Fs;
use project::lsp_store::language_server_settings;
use semver::Version;
use serde_json::{Value, json};
use settings::SemanticTokenRules;

use smol::lock::OnceCell;
use std::env::consts;
use util::command::Stdio;

use util::command::new_command;
use util::fs::{make_file_executable, remove_matching};
use util::paths::PathStyle;
use util::rel_path::RelPath;

use std::str::FromStr;
use std::{
    borrow::Cow,
    fmt::Write,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};
use task::{TaskTemplate, TaskTemplates, VariableName};
use util::{ResultExt, maybe};

pub(crate) fn semantic_token_rules() -> SemanticTokenRules {
    let content = grammars::get_file("python/semantic_token_rules.json")
        .expect("缺少 python/semantic_token_rules.json");
    let json = std::str::from_utf8(&content.data).expect("semantic_token_rules 中包含无效的 UTF-8 字符");
    settings::parse_json_with_comments::<SemanticTokenRules>(json)
        .expect("解析 python semantic_token_rules.json 失败")
}

pub(crate) struct PyprojectTomlManifestProvider;

impl ManifestProvider for PyprojectTomlManifestProvider {
    fn name(&self) -> ManifestName {
        SharedString::new_static("pyproject.toml").into()
    }

    fn search(
        &self,
        ManifestQuery {
            path,
            depth,
            delegate,
        }: ManifestQuery,
    ) -> Option<Arc<RelPath>> {
        const WORKSPACE_LOCKFILES: &[&str] =
            &["uv.lock", "poetry.lock", "pdm.lock", "Pipfile.lock"];

        let mut innermost_pyproject = None;
        let mut outermost_workspace_root = None;

        for path in path.ancestors().take(depth) {
            let pyproject_path = path.join(RelPath::from_unix_str("pyproject.toml").unwrap());
            if delegate.exists(&pyproject_path, Some(false)) {
                if innermost_pyproject.is_none() {
                    innermost_pyproject = Some(Arc::from(path));
                }

                let has_lockfile = WORKSPACE_LOCKFILES.iter().any(|lockfile| {
                    let lockfile_path = path.join(RelPath::from_unix_str(lockfile).unwrap());
                    delegate.exists(&lockfile_path, Some(false))
                });
                if has_lockfile {
                    outermost_workspace_root = Some(Arc::from(path));
                }
            }
        }

        outermost_workspace_root.or(innermost_pyproject)
    }
}

enum TestRunner {
    UNITTEST,
    PYTEST,
}

impl FromStr for TestRunner {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "unittest" => Ok(Self::UNITTEST),
            "pytest" => Ok(Self::PYTEST),
            _ => Err(()),
        }
    }
}

/// Pyright assigns each completion item a `sortText` of the form `XX.YYYY.name`.
/// Where `XX` is the sorting category, `YYYY` is based on most recent usage,
/// and `name` is the symbol name itself.
///
/// The problem with it is that Pyright adjusts the sort text based on previous resolutions (items for which we've issued `completion/resolve` call have their sortText adjusted),
/// which - long story short - makes completion items list non-stable. Pyright probably relies on VSCode's implementation detail.
/// see https://github.com/microsoft/pyright/blob/95ef4e103b9b2f129c9320427e51b73ea7cf78bd/packages/pyright-internal/src/languageService/completionProvider.ts#LL2873
///
/// upd 02.12.25:
/// Decided to ignore Pyright's sortText() completely and to manually sort all entries
fn process_pyright_completions(items: &mut [lsp::CompletionItem]) {
    for item in items {
        let is_named_argument = item.label.ends_with('=');

        let is_dunder = item.label.starts_with("__") && item.label.ends_with("__");

        let visibility_priority = if is_dunder {
            '3'
        } else if item.label.starts_with("__") {
            '2' // private non-dunder
        } else if item.label.starts_with('_') {
            '1' // protected
        } else {
            '0' // public
        };

        let is_external = item
            .detail
            .as_ref()
            .is_some_and(|detail| detail == "自动导入");

        let source_priority = if is_external { '1' } else { '0' };

        // Kind priority within same visibility level
        let kind_priority = match item.kind {
            Some(lsp::CompletionItemKind::KEYWORD) => '0',
            Some(lsp::CompletionItemKind::ENUM_MEMBER) => '1',
            Some(lsp::CompletionItemKind::FIELD) => '2',
            Some(lsp::CompletionItemKind::PROPERTY) => '3',
            Some(lsp::CompletionItemKind::VARIABLE) => '4',
            Some(lsp::CompletionItemKind::CONSTANT) => '5',
            Some(lsp::CompletionItemKind::METHOD) => '6',
            Some(lsp::CompletionItemKind::FUNCTION) => '6',
            Some(lsp::CompletionItemKind::CLASS) => '7',
            Some(lsp::CompletionItemKind::MODULE) => '8',

            _ => 'z',
        };

        // Named arguments get higher priority
        let argument_priority = if is_named_argument { '0' } else { '1' };

        item.sort_text = Some(format!(
            "{}{}{}{}{}",
            argument_priority, source_priority, visibility_priority, kind_priority, item.label
        ));
    }
}

fn label_for_pyright_completion(
    item: &lsp::CompletionItem,
    language: &Arc<language::Language>,
) -> Option<language::CodeLabel> {
    let label = &item.label;
    let label_len = label.len();
    let grammar = language.grammar()?;
    let highlight_id = highlight_id_for_completion(item.kind?, grammar)?;

    let mut text = label.clone();
    if let Some(completion_details) = item
        .label_details
        .as_ref()
        .and_then(|details| details.description.as_ref())
    {
        write!(&mut text, " {}", completion_details).ok();
    }
    Some(language::CodeLabel::filtered(
        text,
        label_len,
        item.filter_text.as_deref(),
        highlight_id
            .map(|id| (0..label_len, id))
            .into_iter()
            .collect(),
    ))
}

fn label_for_python_symbol(
    symbol: &Symbol,
    language: &Arc<language::Language>,
) -> Option<language::CodeLabel> {
    let name = &symbol.name;
    let (text, filter_range, display_range) = match symbol.kind {
        language::SymbolKind::Method | language::SymbolKind::Function => {
            let text = format!("def {}():\n", name);
            let filter_range = 4..4 + name.len();
            let display_range = 0..filter_range.end;
            (text, filter_range, display_range)
        }
        language::SymbolKind::Class => {
            let text = format!("class {}:", name);
            let filter_range = 6..6 + name.len();
            let display_range = 0..filter_range.end;
            (text, filter_range, display_range)
        }
        language::SymbolKind::Constant => {
            let text = format!("{} = 0", name);
            let filter_range = 0..name.len();
            let display_range = 0..filter_range.end;
            (text, filter_range, display_range)
        }
        _ => return None,
    };
    Some(language::CodeLabel::new(
        text[display_range.clone()].to_string(),
        filter_range,
        language
            .highlight_text(text.as_str(), display_range)
            .collect(),
    ))
}

/// Returns the highlight ID for the given completion item kind, if it is supported.
///
/// The outer `Option` is `None` if the item kind returned by the language server is not covered.
/// The inner `Option` is `None` if the item kind is covered, but the highlight name is not present in the grammar.
fn highlight_id_for_completion(
    item_kind: CompletionItemKind,
    grammar: &Arc<language::Grammar>,
) -> Option<Option<language::HighlightId>> {
    match item_kind {
        CompletionItemKind::METHOD => Some(grammar.highlight_id_for_name("function.method.call")),
        CompletionItemKind::FUNCTION => Some(grammar.highlight_id_for_name("function.call")),
        CompletionItemKind::CLASS => Some(grammar.highlight_id_for_name("type")),
        CompletionItemKind::CONSTANT => Some(grammar.highlight_id_for_name("constant")),
        CompletionItemKind::VARIABLE => Some(grammar.highlight_id_for_name("variable")),
        _ => None,
    }
}

/// Older pyright-derived servers request a literal `<configuration section>.analysis` section,
/// while new versions request `<configuration section>` and read its nested `analysis` object.
///
/// Basedpyright changed this behavior in v1.39.10, context: https://github.com/DetachHead/basedpyright/pull/1847
/// Pyright itself changed this behavior in v1.1.411 context: https://github.com/microsoft/pyright/pull/11480
fn normalize_pyright_analysis_configuration(
    workspace_configuration: &mut Value,
    configuration_section: &str,
) {
    let Some(workspace_configuration) = workspace_configuration.as_object_mut() else {
        return;
    };

    let flat_analysis_section = format!("{configuration_section}.analysis");

    let nested_analysis = workspace_configuration
        .get(configuration_section)
        .and_then(Value::as_object)
        .and_then(|server_configuration| server_configuration.get("analysis"))
        .and_then(Value::as_object);
    let flat_analysis = workspace_configuration
        .get(&flat_analysis_section)
        .and_then(Value::as_object);

    let nested_analysis = match (nested_analysis, flat_analysis) {
        (Some(nested_analysis), Some(flat_analysis)) => {
            let mut merged_analysis = nested_analysis.clone();
            for (key, value) in flat_analysis {
                merged_analysis
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            Value::Object(merged_analysis)
        }
        (Some(nested_analysis), None) => Value::Object(nested_analysis.clone()),
        (None, Some(flat_analysis)) => Value::Object(flat_analysis.clone()),
        (None, None) => return,
    };

    let server_configuration = workspace_configuration
        .entry(configuration_section)
        .or_insert_with(|| Value::Object(serde_json::Map::default()));
    let Some(server_configuration) = server_configuration.as_object_mut() else {
        return;
    };
    server_configuration.insert("analysis".to_owned(), nested_analysis.clone());

    workspace_configuration.insert(flat_analysis_section, nested_analysis);
}

pub struct TyLspAdapter {
    fs: Arc<dyn Fs>,
}

#[cfg(target_os = "macos")]
impl TyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "apple-darwin";
}

#[cfg(target_os = "linux")]
impl TyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "unknown-linux-gnu";
}

#[cfg(target_os = "freebsd")]
impl TyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "unknown-freebsd";
}

#[cfg(target_os = "windows")]
impl TyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::Zip;
    const ARCH_SERVER_NAME: &str = "pc-windows-msvc";
}

impl TyLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("ty");

    pub fn new(fs: Arc<dyn Fs>) -> TyLspAdapter {
        TyLspAdapter { fs }
    }

    fn build_asset_name() -> Result<(String, String)> {
        let arch = match consts::ARCH {
            "x86" => "i686",
            _ => consts::ARCH,
        };
        let os = Self::ARCH_SERVER_NAME;
        let suffix = match consts::OS {
            "windows" => "zip",
            _ => "tar.gz",
        };
        let asset_name = format!("ty-{arch}-{os}.{suffix}");
        let asset_stem = format!("ty-{arch}-{os}");
        Ok((asset_stem, asset_name))
    }
}

#[async_trait(?Send)]
impl LspAdapter for TyLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        language == "Python"
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        let label = &item.label;
        let label_len = label.len();
        let grammar = language.grammar()?;
        let highlight_id = highlight_id_for_completion(item.kind?, grammar)?;

        let mut text = label.clone();
        if let Some(completion_details) = item
            .label_details
            .as_ref()
            .and_then(|details| details.detail.as_ref())
        {
            write!(&mut text, " {}", completion_details).ok();
        }

        Some(language::CodeLabel::filtered(
            text,
            label_len,
            item.filter_text.as_deref(),
            highlight_id
                .map(|id| (0..label_len, id))
                .into_iter()
                .collect(),
        ))
    }

    async fn label_for_symbol(
        &self,
        symbol: &language::Symbol,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_python_symbol(symbol, language)
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let ret = cx
            .update(|cx| {
                language_server_settings(delegate.as_ref(), &self.name(), cx)
                    .and_then(|s| s.settings.clone())
            })
            .unwrap_or_else(|| json!({}));
        Ok(json!({"ty": ret}))
    }
}

impl LspInstaller for TyLspAdapter {
    type BinaryVersion = GitHubLspBinaryVersion;
    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<Self::BinaryVersion> {
        let release =
            latest_github_release("astral-sh/ty", true, false, delegate.http_client()).await?;
        let (_, asset_name) = Self::build_asset_name()?;
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == asset_name)
            .with_context(|| format!("no asset found matching `{asset_name:?}`"))?;
        Ok(GitHubLspBinaryVersion {
            name: release.tag_name,
            url: asset.browser_download_url,
            digest: asset.digest,
        })
    }

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let ty_bin = delegate.which("ty".as_ref()).await?;
        let env = delegate.shell_env().await;
        Some(LanguageServerBinary {
            path: ty_bin,
            env: Some(env),
            arguments: vec!["server".into()],
        })
    }

    fn fetch_server_binary(
        &self,
        latest_version: Self::BinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();

        cx.background_executor().spawn(async move {
            let GitHubLspBinaryVersion {
                name,
                url,
                digest: expected_digest,
            } = latest_version;
            let destination_path = container_dir.join(format!("ty-{name}"));

            async_fs::create_dir_all(&destination_path).await?;

            let server_path = match Self::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => destination_path
                    .join(Self::build_asset_name()?.0)
                    .join("ty"),
                AssetKind::Zip => destination_path.clone().join("ty.exe"),
            };

            let binary = LanguageServerBinary {
                path: server_path.clone(),
                env: None,
                arguments: vec!["server".into()],
            };

            let metadata_path = destination_path.with_extension("metadata");
            let metadata = GithubBinaryMetadata::read_from_file(&metadata_path)
                .await
                .ok();
            if let Some(metadata) = metadata {
                let validity_check = async || {
                    delegate
                        .try_exec(LanguageServerBinary {
                            path: server_path.clone(),
                            arguments: vec!["--version".into()],
                            env: None,
                        })
                        .await
                        .inspect_err(|err| {
                            log::warn!(
                                "Unable to run {server_path:?} asset, redownloading: {err:#}",
                            )
                        })
                };
                if let (Some(actual_digest), Some(expected_digest)) =
                    (&metadata.digest, &expected_digest)
                {
                    if actual_digest == expected_digest {
                        if validity_check().await.is_ok() {
                            return Ok(binary);
                        }
                    } else {
                        log::info!(
                            "{destination_path:?} 资源的 SHA-256 校验和不匹配,正在下载新资源。预期: {expected_digest},实际: {actual_digest}"
                        );
                    }
                } else if validity_check().await.is_ok() {
                    return Ok(binary);
                }
            }

            download_server_binary(
                delegate.background_executor(),
                delegate.http_client(),
                &url,
                expected_digest.as_deref(),
                &destination_path,
                Self::GITHUB_ASSET_KIND,
            )
            .await?;
            make_file_executable(&server_path).await?;
            remove_matching(&container_dir, |path| path != destination_path).await;
            GithubBinaryMetadata::write_to_file(
                &GithubBinaryMetadata {
                    metadata_version: 1,
                    digest: expected_digest,
                },
                &metadata_path,
            )
            .await?;

            Ok(LanguageServerBinary {
                path: server_path,
                env: None,
                arguments: vec!["server".into()],
            })
        })
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        _: &dyn LspAdapterDelegate,
        _: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        maybe!(async {
            let mut last = None;
            let mut entries = self.fs.read_dir(&container_dir).await?;
            while let Some(entry) = entries.next().await {
                let path = entry?;
                if path.extension().is_some_and(|ext| ext == "metadata") {
                    continue;
                }
                last = Some(path);
            }

            let path = last.context("no cached binary")?;
            let path = match TyLspAdapter::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => {
                    path.join(Self::build_asset_name()?.0).join("ty")
                }
                AssetKind::Zip => path.join("ty.exe"),
            };

            anyhow::Ok(LanguageServerBinary {
                path,
                env: None,
                arguments: vec!["server".into()],
            })
        })
        .await
        .log_err()
    }
}

pub struct PyrightLspAdapter {
    node: Entity<ManagedResourceStore>,
}

impl PyrightLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("pyright");
    const SERVER_PATH: &str = "node_modules/pyright/langserver.index.js";
    const NODE_MODULE_RELATIVE_SERVER_PATH: &str = "pyright/langserver.index.js";

    pub fn new(node: Entity<ManagedResourceStore>) -> Self {
        PyrightLspAdapter { node }
    }

    async fn get_cached_server_binary(
        container_dir: PathBuf,
        node: &crate::npm::NpmInstaller,
    ) -> Option<LanguageServerBinary> {
        let server_path = container_dir.join(Self::SERVER_PATH);
        if server_path.exists() {
            Some(LanguageServerBinary {
                path: node.binary_path().await.log_err()?,
                env: None,
                arguments: vec![server_path.into(), "--stdio".into()],
            })
        } else {
            log::error!("missing executable in directory {:?}", server_path);
            None
        }
    }
}

#[async_trait(?Send)]
impl LspAdapter for PyrightLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        language == "Python"
    }

    async fn initialization_options(
        self: Arc<Self>,
        _: &Arc<dyn LspAdapterDelegate>,
        _: &mut AsyncApp,
    ) -> Result<Option<Value>> {
        Ok(Some(json!({
            "python": {
                "analysis": {
                    "autoSearchPaths": true,
                    "useLibraryCodeForTypes": true,
                    "autoImportCompletions": true
                }
            }
        })))
    }

    async fn process_completions(&self, items: &mut [lsp::CompletionItem]) {
        process_pyright_completions(items);
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_pyright_completion(item, language)
    }

    async fn label_for_symbol(
        &self,
        symbol: &language::Symbol,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_python_symbol(symbol, language)
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        adapter: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        Ok(cx.update(move |cx| {
            let mut user_settings =
                language_server_settings(adapter.as_ref(), &Self::SERVER_NAME, cx)
                    .and_then(|s| s.settings.clone())
                    .unwrap_or_default();

            if !user_settings.is_object() {
                user_settings = Value::Object(serde_json::Map::default());
            }
            normalize_pyright_analysis_configuration(&mut user_settings, "python");
            user_settings
        }))
    }
}

impl LspInstaller for PyrightLspAdapter {
    type BinaryVersion = Version;

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        cx: &mut AsyncApp,
    ) -> Result<Self::BinaryVersion> {
        crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx.clone())
            .npm_package_latest_version(Self::SERVER_NAME.as_ref())
            .await
    }

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        if let Some(pyright_bin) = delegate.which("pyright-langserver".as_ref()).await {
            let env = delegate.shell_env().await;
            Some(LanguageServerBinary {
                path: pyright_bin,
                env: Some(env),
                arguments: vec!["--stdio".into()],
            })
        } else {
            let (node_modules_path, _) = delegate
                .npm_package_installed_version(Self::SERVER_NAME.as_ref())
                .await
                .log_err()??;
            let node = delegate.which("node".as_ref()).await?;

            let path = node_modules_path.join(Self::NODE_MODULE_RELATIVE_SERVER_PATH);

            let env = delegate.shell_env().await;
            Some(LanguageServerBinary {
                path: node,
                env: Some(env),
                arguments: vec![path.into(), "--stdio".into()],
            })
        }
    }

    fn fetch_server_binary(
        &self,
        _latest_version: Self::BinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);

        async move {
            let server_path = container_dir.join(Self::SERVER_PATH);
            node.npm_install_latest_packages(&container_dir, &[Self::SERVER_NAME.as_ref()])
                .await?;

            let env = delegate.shell_env().await;
            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: Some(env),
                arguments: vec![server_path.into(), "--stdio".into()],
            })
        }
    }

    fn check_if_version_installed(
        &self,
        version: &Self::BinaryVersion,
        container_dir: &PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<Option<LanguageServerBinary>>> + use<> {
        let delegate = delegate.clone();
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);
        let version = version.clone();
        let container_dir = container_dir.clone();

        async move {
            let server_path = container_dir.join(Self::SERVER_PATH);

            let should_install_language_server = node
                .should_install_npm_package(
                    Self::SERVER_NAME.as_ref(),
                    &server_path,
                    &container_dir,
                    VersionStrategy::Latest(&version),
                )
                .await?;

            if should_install_language_server {
                Ok(None)
            } else {
                let env = delegate.shell_env().await;
                Ok(Some(LanguageServerBinary {
                    path: node.binary_path().await?,
                    env: Some(env),
                    arguments: vec![server_path.into(), "--stdio".into()],
                }))
            }
        }
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        cx: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let mut binary = Self::get_cached_server_binary(
            container_dir,
            &crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx),
        )
        .await?;
        binary.env = Some(delegate.shell_env().await);
        Some(binary)
    }
}

pub(crate) struct PythonContextProvider;

const PYTHON_TEST_TARGET_TASK_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("PYTHON_TEST_TARGET"));

const PYTHON_ACTIVE_TOOLCHAIN_PATH: VariableName =
    VariableName::Custom(Cow::Borrowed("PYTHON_ACTIVE_ZED_TOOLCHAIN"));

const PYTHON_MODULE_NAME_TASK_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("PYTHON_MODULE_NAME"));

impl ContextProvider for PythonContextProvider {
    fn build_context(
        &self,
        variables: &task::TaskVariables,
        location: ContextLocation<'_>,
        _: Option<HashMap<String, String>>,
        _: Arc<dyn LanguageToolchainStore>,
        cx: &mut gpui::App,
    ) -> Task<Result<task::TaskVariables>> {
        let test_target = match selected_test_runner(Some(&location.file_location.buffer), cx) {
            TestRunner::UNITTEST => self.build_unittest_target(variables),
            TestRunner::PYTEST => self.build_pytest_target(variables),
        };

        let module_target = self.build_module_target(variables);
        let interpreter = (PYTHON_ACTIVE_TOOLCHAIN_PATH, String::from("python3"));

        Task::ready(Ok(task::TaskVariables::from_iter(
            test_target
                .into_iter()
                .chain(module_target)
                .chain([interpreter]),
        )))
    }

    fn associated_tasks(
        &self,
        buffer: Option<Entity<Buffer>>,
        cx: &App,
    ) -> Task<Option<TaskTemplates>> {
        let test_runner = selected_test_runner(buffer.as_ref(), cx);

        let mut tasks = vec![
            // Execute a selection
            TaskTemplate {
                label: "执行选中内容".to_owned(),
                command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                args: vec![
                    "-c".to_owned(),
                    VariableName::SelectedText.template_value_with_whitespace(),
                ],
                cwd: Some(VariableName::WorktreeRoot.template_value()),
                ..TaskTemplate::default()
            },
            // Execute an entire file
            TaskTemplate {
                label: format!("运行 '{}'", VariableName::File.template_value()),
                command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                args: vec![VariableName::File.template_value_with_whitespace()],
                cwd: Some(VariableName::WorktreeRoot.template_value()),
                ..TaskTemplate::default()
            },
            // Execute a file as module
            TaskTemplate {
                label: format!("运行模块 '{}'", VariableName::File.template_value()),
                command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                args: vec![
                    "-m".to_owned(),
                    PYTHON_MODULE_NAME_TASK_VARIABLE.template_value(),
                ],
                cwd: Some(VariableName::WorktreeRoot.template_value()),
                tags: vec!["python-module-main-method".to_owned()],
                ..TaskTemplate::default()
            },
        ];

        tasks.extend(match test_runner {
            TestRunner::UNITTEST => {
                [
                    // Run tests for an entire file
                    TaskTemplate {
                        label: format!("对 '{}' 运行 unittest", VariableName::File.template_value()),
                        command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                        args: vec![
                            "-m".to_owned(),
                            "unittest".to_owned(),
                            VariableName::File.template_value_with_whitespace(),
                        ],
                        cwd: Some(VariableName::WorktreeRoot.template_value()),
                        ..TaskTemplate::default()
                    },
                    // Run test(s) for a specific target within a file
                    TaskTemplate {
                        label: "对 $ZED_CUSTOM_PYTHON_TEST_TARGET 运行 unittest".to_owned(),
                        command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                        args: vec![
                            "-m".to_owned(),
                            "unittest".to_owned(),
                            PYTHON_TEST_TARGET_TASK_VARIABLE.template_value_with_whitespace(),
                        ],
                        tags: vec![
                            "python-unittest-class".to_owned(),
                            "python-unittest-method".to_owned(),
                        ],
                        cwd: Some(VariableName::WorktreeRoot.template_value()),
                        ..TaskTemplate::default()
                    },
                ]
            }
            TestRunner::PYTEST => {
                [
                    // Run tests for an entire file
                    TaskTemplate {
                        label: format!("对 '{}' 运行 pytest", VariableName::File.template_value()),
                        command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                        args: vec![
                            "-m".to_owned(),
                            "pytest".to_owned(),
                            VariableName::File.template_value_with_whitespace(),
                        ],
                        cwd: Some(VariableName::WorktreeRoot.template_value()),
                        ..TaskTemplate::default()
                    },
                    // Run test(s) for a specific target within a file
                    TaskTemplate {
                        label: "对 $ZED_CUSTOM_PYTHON_TEST_TARGET 运行 pytest".to_owned(),
                        command: PYTHON_ACTIVE_TOOLCHAIN_PATH.template_value(),
                        args: vec![
                            "-m".to_owned(),
                            "pytest".to_owned(),
                            PYTHON_TEST_TARGET_TASK_VARIABLE.template_value_with_whitespace(),
                        ],
                        cwd: Some(VariableName::WorktreeRoot.template_value()),
                        tags: vec![
                            "python-pytest-class".to_owned(),
                            "python-pytest-method".to_owned(),
                        ],
                        ..TaskTemplate::default()
                    },
                ]
            }
        });

        Task::ready(Some(TaskTemplates(tasks)))
    }
}

fn selected_test_runner(location: Option<&Entity<Buffer>>, cx: &App) -> TestRunner {
    const TEST_RUNNER_VARIABLE: &str = "TEST_RUNNER";
    let language = LanguageName::new_static("Python");
    let settings = LanguageSettings::resolve(location.map(|b| b.read(cx)), Some(&language), cx);
    settings
        .tasks
        .variables
        .get(TEST_RUNNER_VARIABLE)
        .and_then(|val| TestRunner::from_str(val).ok())
        .unwrap_or(TestRunner::PYTEST)
}

impl PythonContextProvider {
    fn build_unittest_target(
        &self,
        variables: &task::TaskVariables,
    ) -> Option<(VariableName, String)> {
        let python_module_name =
            python_module_name_from_relative_path(variables.get(&VariableName::RelativeFile)?)?;

        let unittest_class_name =
            variables.get(&VariableName::Custom(Cow::Borrowed("_unittest_class_name")));

        let unittest_method_name = variables.get(&VariableName::Custom(Cow::Borrowed(
            "_unittest_method_name",
        )));

        let unittest_target_str = match (unittest_class_name, unittest_method_name) {
            (Some(class_name), Some(method_name)) => {
                format!("{python_module_name}.{class_name}.{method_name}")
            }
            (Some(class_name), None) => format!("{python_module_name}.{class_name}"),
            (None, None) => python_module_name,
            // should never happen, a TestCase class is the unit of testing
            (None, Some(_)) => return None,
        };

        Some((
            PYTHON_TEST_TARGET_TASK_VARIABLE.clone(),
            unittest_target_str,
        ))
    }

    fn build_pytest_target(
        &self,
        variables: &task::TaskVariables,
    ) -> Option<(VariableName, String)> {
        let file_path = variables.get(&VariableName::RelativeFile)?;

        let pytest_class_name =
            variables.get(&VariableName::Custom(Cow::Borrowed("_pytest_class_name")));

        let pytest_method_name =
            variables.get(&VariableName::Custom(Cow::Borrowed("_pytest_method_name")));

        let pytest_target_str = match (pytest_class_name, pytest_method_name) {
            (Some(class_name), Some(method_name)) => {
                format!("{file_path}::{class_name}::{method_name}")
            }
            (Some(class_name), None) => {
                format!("{file_path}::{class_name}")
            }
            (None, Some(method_name)) => {
                format!("{file_path}::{method_name}")
            }
            (None, None) => file_path.to_string(),
        };

        Some((PYTHON_TEST_TARGET_TASK_VARIABLE.clone(), pytest_target_str))
    }

    fn build_module_target(
        &self,
        variables: &task::TaskVariables,
    ) -> Result<(VariableName, String)> {
        let python_module_name = variables
            .get(&VariableName::RelativeFile)
            .and_then(|module| python_module_name_from_relative_path(module))
            .unwrap_or_default();

        let module_target = (PYTHON_MODULE_NAME_TASK_VARIABLE.clone(), python_module_name);

        Ok(module_target)
    }
}

fn python_module_name_from_relative_path(relative_path: &str) -> Option<String> {
    let rel_path = RelPath::new(relative_path.as_ref(), PathStyle::local()).ok()?;
    let path_with_dots = rel_path.display(PathStyle::Unix).replace('/', ".");
    Some(path_with_dots.trim_suffix(".py").to_owned())
}

pub(crate) struct PyLspAdapter {
    python_venv_base: OnceCell<Result<Arc<Path>, String>>,
}
impl PyLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("pylsp");
    pub(crate) fn new() -> Self {
        Self {
            python_venv_base: OnceCell::new(),
        }
    }
    async fn ensure_venv(delegate: &dyn LspAdapterDelegate) -> Result<Arc<Path>> {
        let python_path = Self::find_base_python(delegate)
            .await
            .with_context(|| {
                let mut message = "找不到 PyLSP 的 Python 安装".to_owned();
                if cfg!(windows){
                    message.push_str("。请从 Microsoft Store 安装 Python,或手动从 https://www.python.org/downloads/windows/ 安装。")
                }
                message
            })?;
        let work_dir = delegate
            .language_server_download_dir(&Self::SERVER_NAME)
            .await
            .context("Could not get working directory for PyLSP")?;
        let mut path = PathBuf::from(work_dir.as_ref());
        path.push("pylsp-venv");
        if !path.exists() {
            util::command::new_command(python_path)
                .arg("-m")
                .arg("venv")
                .arg("pylsp-venv")
                .current_dir(work_dir)
                .spawn()?
                .output()
                .await?;
        }

        Ok(path.into())
    }
    // Find "baseline", user python version from which we'll create our own venv.
    async fn find_base_python(delegate: &dyn LspAdapterDelegate) -> Option<PathBuf> {
        for path in ["python3", "python"] {
            let Some(path) = delegate.which(path.as_ref()).await else {
                continue;
            };
            // Try to detect situations where `python3` exists but is not a real Python interpreter.
            // Notably, on fresh Windows installs, `python3` is a shim that opens the Microsoft Store app
            // when run with no arguments, and just fails otherwise.
            let Some(output) = new_command(&path)
                .args(["-c", "print(1 + 2)"])
                .output()
                .await
                .ok()
            else {
                continue;
            };
            if output.stdout.trim_ascii() != b"3" {
                continue;
            }
            return Some(path);
        }
        None
    }

    async fn base_venv(&self, delegate: &dyn LspAdapterDelegate) -> Result<Arc<Path>, String> {
        self.python_venv_base
            .get_or_init(move || async move {
                Self::ensure_venv(delegate)
                    .await
                    .map_err(|e| format!("{e}"))
            })
            .await
            .clone()
    }
}

const BINARY_DIR: &str = if cfg!(target_os = "windows") {
    "Scripts"
} else {
    "bin"
};

#[async_trait(?Send)]
impl LspAdapter for PyLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        language == "Python"
    }

    async fn process_completions(&self, items: &mut [lsp::CompletionItem]) {
        for item in items {
            let is_named_argument = item.label.ends_with('=');
            let priority = if is_named_argument { '0' } else { '1' };
            let sort_text = item.sort_text.take().unwrap_or_else(|| item.label.clone());
            item.sort_text = Some(format!("{}{}", priority, sort_text));
        }
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        let label = &item.label;
        let label_len = label.len();
        let grammar = language.grammar()?;
        let highlight_id = highlight_id_for_completion(item.kind?, grammar)??;
        Some(language::CodeLabel::filtered(
            label.clone(),
            label_len,
            item.filter_text.as_deref(),
            vec![(0..label.len(), highlight_id)],
        ))
    }

    async fn label_for_symbol(
        &self,
        symbol: &language::Symbol,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_python_symbol(symbol, language)
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        adapter: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        Ok(cx.update(move |cx| {
            let mut user_settings =
                language_server_settings(adapter.as_ref(), &Self::SERVER_NAME, cx)
                    .and_then(|s| s.settings.clone())
                    .unwrap_or_else(|| {
                        json!({
                            "plugins": {
                                "pycodestyle": {"enabled": false},
                                "rope_autoimport": {"enabled": true, "memory": true},
                                "pylsp_mypy": {"enabled": false}
                            },
                            "rope": {
                                "ropeFolder": null
                            },
                        })
                    });

            user_settings = Value::Object(serde_json::Map::from_iter([(
                "pylsp".to_string(),
                user_settings,
            )]));

            user_settings
        }))
    }
}

impl LspInstaller for PyLspAdapter {
    type BinaryVersion = ();
    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        if let Some(pylsp_bin) = delegate.which(Self::SERVER_NAME.as_ref()).await {
            let env = delegate.shell_env().await;
            delegate
                .try_exec(LanguageServerBinary {
                    path: pylsp_bin.clone(),
                    arguments: vec!["--version".into()],
                    env: Some(env.clone()),
                })
                .await
                .inspect_err(|err| {
                    log::warn!("无法验证位于 {pylsp_bin:?} 的用户安装 pylsp:{err:#}")
                })
                .ok()?;
            Some(LanguageServerBinary {
                path: pylsp_bin,
                env: Some(env),
                arguments: vec![],
            })
        } else {
            None
        }
    }

    async fn fetch_latest_server_version(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<()> {
        Ok(())
    }

    fn fetch_server_binary(
        &self,
        _: (),
        _: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();

        cx.background_executor().spawn(async move {
            let venv = Self::ensure_venv(delegate.as_ref()).await?;
            let pip_path = venv.join(BINARY_DIR).join("pip3");
            ensure!(
                util::command::new_command(pip_path.as_path())
                    .arg("install")
                    .arg("python-lsp-server[all]")
                    .arg("--upgrade")
                    .output()
                    .await?
                    .status
                    .success(),
                "python-lsp-server[all] 安装失败"
            );
            ensure!(
                util::command::new_command(pip_path)
                    .arg("install")
                    .arg("pylsp-mypy")
                    .arg("--upgrade")
                    .output()
                    .await?
                    .status
                    .success(),
                "pylsp-mypy 安装失败"
            );
            let pylsp = venv.join(BINARY_DIR).join("pylsp");
            ensure!(
                delegate.which(pylsp.as_os_str()).await.is_some(),
                "pylsp 安装未完成"
            );
            Ok(LanguageServerBinary {
                path: pylsp,
                env: None,
                arguments: vec![],
            })
        })
    }

    async fn cached_server_binary(
        &self,
        _: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        _: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let venv = self.base_venv(delegate).await.ok()?;
        let pylsp = venv.join(BINARY_DIR).join("pylsp");
        delegate.which(pylsp.as_os_str()).await?;
        Some(LanguageServerBinary {
            path: pylsp,
            env: None,
            arguments: vec![],
        })
    }
}

pub(crate) struct BasedPyrightLspAdapter {
    node: Entity<ManagedResourceStore>,
}

impl BasedPyrightLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("basedpyright");
    const BINARY_NAME: &'static str = "basedpyright-langserver";
    const SERVER_PATH: &str = "node_modules/basedpyright/langserver.index.js";
    const NODE_MODULE_RELATIVE_SERVER_PATH: &str = "basedpyright/langserver.index.js";

    pub(crate) fn new(node: Entity<ManagedResourceStore>) -> Self {
        BasedPyrightLspAdapter { node }
    }

    async fn get_cached_server_binary(
        container_dir: PathBuf,
        node: &crate::npm::NpmInstaller,
    ) -> Option<LanguageServerBinary> {
        let server_path = container_dir.join(Self::SERVER_PATH);
        if server_path.exists() {
            Some(LanguageServerBinary {
                path: node.binary_path().await.log_err()?,
                env: None,
                arguments: vec![server_path.into(), "--stdio".into()],
            })
        } else {
            log::error!("missing executable in directory {:?}", server_path);
            None
        }
    }
}

#[async_trait(?Send)]
impl LspAdapter for BasedPyrightLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    async fn initialization_options(
        self: Arc<Self>,
        _: &Arc<dyn LspAdapterDelegate>,
        _: &mut AsyncApp,
    ) -> Result<Option<Value>> {
        Ok(Some(json!({
            "python": {
                "analysis": {
                    "autoSearchPaths": true,
                    "useLibraryCodeForTypes": true,
                    "autoImportCompletions": true
                }
            }
        })))
    }

    async fn process_completions(&self, items: &mut [lsp::CompletionItem]) {
        process_pyright_completions(items);
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_pyright_completion(item, language)
    }

    async fn label_for_symbol(
        &self,
        symbol: &Symbol,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_python_symbol(symbol, language)
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        adapter: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        Ok(cx.update(move |cx| {
            let mut user_settings =
                language_server_settings(adapter.as_ref(), &Self::SERVER_NAME, cx)
                    .and_then(|s| s.settings.clone())
                    .unwrap_or_default();
            if !user_settings.is_object() {
                user_settings = Value::Object(serde_json::Map::default());
            }
            let object = user_settings.as_object_mut().unwrap();

            // Basedpyright by default uses `strict` type checking, we tone it down as to not surpris users
            maybe!({
                let analysis = object
                    .entry("basedpyright.analysis")
                    .or_insert(Value::Object(serde_json::Map::default()));
                if let serde_json::map::Entry::Vacant(v) =
                    analysis.as_object_mut()?.entry("typeCheckingMode")
                {
                    v.insert(Value::String("standard".to_owned()));
                }
                Some(())
            });

            // Disable basedpyright's organizeImports so ruff handles it instead
            maybe!({
                let basedpyright = object
                    .entry("basedpyright")
                    .or_insert(Value::Object(serde_json::Map::default()))
                    .as_object_mut()?;
                if let serde_json::map::Entry::Vacant(v) =
                    basedpyright.entry("disableOrganizeImports")
                {
                    v.insert(Value::Bool(true));
                }
                Some(())
            });

            normalize_pyright_analysis_configuration(&mut user_settings, "basedpyright");
            user_settings
        }))
    }
}

impl LspInstaller for BasedPyrightLspAdapter {
    type BinaryVersion = Version;

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        cx: &mut AsyncApp,
    ) -> Result<Self::BinaryVersion> {
        crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx.clone())
            .npm_package_latest_version(Self::SERVER_NAME.as_ref())
            .await
    }

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        if let Some(path) = delegate.which(Self::BINARY_NAME.as_ref()).await {
            let env = delegate.shell_env().await;
            Some(LanguageServerBinary {
                path,
                env: Some(env),
                arguments: vec!["--stdio".into()],
            })
        } else {
            let (node_modules_path, _) = delegate
                .npm_package_installed_version(Self::SERVER_NAME.as_ref())
                .await
                .log_err()??;
            let node = delegate.which("node".as_ref()).await?;

            let path = node_modules_path.join(Self::NODE_MODULE_RELATIVE_SERVER_PATH);

            let env = delegate.shell_env().await;
            Some(LanguageServerBinary {
                path: node,
                env: Some(env),
                arguments: vec![path.into(), "--stdio".into()],
            })
        }
    }

    fn fetch_server_binary(
        &self,
        _latest_version: Self::BinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);

        async move {
            let server_path = container_dir.join(Self::SERVER_PATH);
            node.npm_install_latest_packages(&container_dir, &[Self::SERVER_NAME.as_ref()])
                .await?;

            let env = delegate.shell_env().await;
            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: Some(env),
                arguments: vec![server_path.into(), "--stdio".into()],
            })
        }
    }

    fn check_if_version_installed(
        &self,
        version: &Self::BinaryVersion,
        container_dir: &PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<Option<LanguageServerBinary>>> + use<> {
        let delegate = delegate.clone();
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);
        let version = version.clone();
        let container_dir = container_dir.clone();

        async move {
            let server_path = container_dir.join(Self::SERVER_PATH);

            let should_install_language_server = node
                .should_install_npm_package(
                    Self::SERVER_NAME.as_ref(),
                    &server_path,
                    &container_dir,
                    VersionStrategy::Latest(&version),
                )
                .await?;

            if should_install_language_server {
                Ok(None)
            } else {
                let env = delegate.shell_env().await;
                Ok(Some(LanguageServerBinary {
                    path: node.binary_path().await?,
                    env: Some(env),
                    arguments: vec![server_path.into(), "--stdio".into()],
                }))
            }
        }
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        cx: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let mut binary = Self::get_cached_server_binary(
            container_dir,
            &crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx),
        )
        .await?;
        binary.env = Some(delegate.shell_env().await);
        Some(binary)
    }
}

pub(crate) struct RuffLspAdapter {
    fs: Arc<dyn Fs>,
}

impl RuffLspAdapter {
    fn convert_ruff_schema(raw_schema: &serde_json::Value) -> serde_json::Value {
        let Some(schema_object) = raw_schema.as_object() else {
            return raw_schema.clone();
        };

        let mut root_properties = serde_json::Map::new();

        for (key, value) in schema_object {
            let parts: Vec<&str> = key.split('.').collect();

            if parts.is_empty() {
                continue;
            }

            let mut current = &mut root_properties;

            for (i, part) in parts.iter().enumerate() {
                let is_last = i == parts.len() - 1;

                if is_last {
                    let mut schema_entry = serde_json::Map::new();

                    if let Some(doc) = value.get("doc").and_then(|d| d.as_str()) {
                        schema_entry.insert(
                            "markdownDescription".to_string(),
                            serde_json::Value::String(doc.to_string()),
                        );
                    }

                    if let Some(default_val) = value.get("default") {
                        schema_entry.insert("default".to_string(), default_val.clone());
                    }

                    if let Some(value_type) = value.get("value_type").and_then(|v| v.as_str()) {
                        if value_type.contains('|') {
                            let enum_values: Vec<serde_json::Value> = value_type
                                .split('|')
                                .map(|s| s.trim().trim_matches('"'))
                                .filter(|s| !s.is_empty())
                                .map(|s| serde_json::Value::String(s.to_string()))
                                .collect();

                            if !enum_values.is_empty() {
                                schema_entry
                                    .insert("type".to_string(), serde_json::json!("string"));
                                schema_entry.insert(
                                    "enum".to_string(),
                                    serde_json::Value::Array(enum_values),
                                );
                            }
                        } else if value_type.starts_with("list[") {
                            schema_entry.insert("type".to_string(), serde_json::json!("array"));
                            if let Some(item_type) = value_type
                                .strip_prefix("list[")
                                .and_then(|s| s.strip_suffix(']'))
                            {
                                let json_type = match item_type {
                                    "str" => "string",
                                    "int" => "integer",
                                    "bool" => "boolean",
                                    _ => "string",
                                };
                                schema_entry.insert(
                                    "items".to_string(),
                                    serde_json::json!({"type": json_type}),
                                );
                            }
                        } else if value_type.starts_with("dict[") {
                            schema_entry.insert("type".to_string(), serde_json::json!("object"));
                        } else {
                            let json_type = match value_type {
                                "bool" => "boolean",
                                "int" | "usize" => "integer",
                                "str" => "string",
                                _ => "string",
                            };
                            schema_entry.insert(
                                "type".to_string(),
                                serde_json::Value::String(json_type.to_string()),
                            );
                        }
                    }

                    current.insert(part.to_string(), serde_json::Value::Object(schema_entry));
                } else {
                    let next_current = current
                        .entry(part.to_string())
                        .or_insert_with(|| {
                            serde_json::json!({
                                "type": "object",
                                "properties": {}
                            })
                        })
                        .as_object_mut()
                        .expect("should be an object")
                        .entry("properties")
                        .or_insert_with(|| serde_json::json!({}))
                        .as_object_mut()
                        .expect("properties should be an object");

                    current = next_current;
                }
            }
        }

        serde_json::json!({
            "type": "object",
            "properties": root_properties
        })
    }
}

#[cfg(target_os = "macos")]
impl RuffLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "apple-darwin";
}

#[cfg(target_os = "linux")]
impl RuffLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "unknown-linux-gnu";
}

#[cfg(target_os = "freebsd")]
impl RuffLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "unknown-freebsd";
}

#[cfg(target_os = "windows")]
impl RuffLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::Zip;
    const ARCH_SERVER_NAME: &str = "pc-windows-msvc";
}

impl RuffLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("ruff");

    pub fn new(fs: Arc<dyn Fs>) -> RuffLspAdapter {
        RuffLspAdapter { fs }
    }

    fn build_asset_name() -> Result<(String, String)> {
        let arch = match consts::ARCH {
            "x86" => "i686",
            _ => consts::ARCH,
        };
        let os = Self::ARCH_SERVER_NAME;
        let suffix = match consts::OS {
            "windows" => "zip",
            _ => "tar.gz",
        };
        let asset_name = format!("ruff-{arch}-{os}.{suffix}");
        let asset_stem = format!("ruff-{arch}-{os}");
        Ok((asset_stem, asset_name))
    }
}

#[async_trait(?Send)]
impl LspAdapter for RuffLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    async fn initialization_options_schema(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cached_binary: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        cx: &mut AsyncApp,
    ) -> Option<serde_json::Value> {
        let binary = self
            .get_language_server_command(
                delegate.clone(),
                None,
                LanguageServerBinaryOptions {
                    allow_path_lookup: true,
                    allow_binary_download: false,
                    pre_release: false,
                },
                cached_binary,
                cx.clone(),
            )
            .await
            .0
            .ok()?;

        let mut command = util::command::new_command(&binary.path);
        command
            .args(&["config", "--output-format", "json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let cmd = command
            .spawn()
            .map_err(|e| log::debug!("failed to spawn command {command:?}: {e}"))
            .ok()?;
        let output = cmd
            .output()
            .await
            .map_err(|e| log::debug!("failed to execute command {command:?}: {e}"))
            .ok()?;
        if !output.status.success() {
            return None;
        }

        let raw_schema: serde_json::Value = serde_json::from_slice(output.stdout.as_slice())
            .map_err(|e| log::debug!("failed to parse ruff's JSON schema output: {e}"))
            .ok()?;

        let converted_schema = Self::convert_ruff_schema(&raw_schema);
        Some(converted_schema)
    }
}

impl LspInstaller for RuffLspAdapter {
    type BinaryVersion = GitHubLspBinaryVersion;
    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let ruff_bin = delegate.which("ruff".as_ref()).await?;
        let env = delegate.shell_env().await;
        Some(LanguageServerBinary {
            path: ruff_bin,
            env: Some(env),
            arguments: vec!["server".into()],
        })
    }

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<GitHubLspBinaryVersion> {
        let release =
            latest_github_release("astral-sh/ruff", true, false, delegate.http_client()).await?;
        let (_, asset_name) = Self::build_asset_name()?;
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == asset_name)
            .with_context(|| format!("no asset found matching `{asset_name:?}`"))?;
        Ok(GitHubLspBinaryVersion {
            name: release.tag_name,
            url: asset.browser_download_url,
            digest: asset.digest,
        })
    }

    fn fetch_server_binary(
        &self,
        latest_version: GitHubLspBinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();

        cx.background_executor().spawn(async move {
            let GitHubLspBinaryVersion {
                name,
                url,
                digest: expected_digest,
            } = latest_version;
            let destination_path = container_dir.join(format!("ruff-{name}"));
            let server_path = match Self::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => destination_path
                    .join(Self::build_asset_name()?.0)
                    .join("ruff"),
                AssetKind::Zip => destination_path.clone().join("ruff.exe"),
            };

            let binary = LanguageServerBinary {
                path: server_path.clone(),
                env: None,
                arguments: vec!["server".into()],
            };

            let metadata_path = destination_path.with_extension("metadata");
            let metadata = GithubBinaryMetadata::read_from_file(&metadata_path)
                .await
                .ok();
            if let Some(metadata) = metadata {
                let validity_check = async || {
                    delegate
                        .try_exec(LanguageServerBinary {
                            path: server_path.clone(),
                            arguments: vec!["--version".into()],
                            env: None,
                        })
                        .await
                        .inspect_err(|err| {
                            log::warn!(
                                "Unable to run {server_path:?} asset, redownloading: {err:#}",
                            )
                        })
                };
                if let (Some(actual_digest), Some(expected_digest)) =
                    (&metadata.digest, &expected_digest)
                {
                    if actual_digest == expected_digest {
                        if validity_check().await.is_ok() {
                            return Ok(binary);
                        }
                    } else {
                        log::info!(
                            "{destination_path:?} 资源的 SHA-256 校验和不匹配,正在下载新资源。预期: {expected_digest},实际: {actual_digest}"
                        );
                    }
                } else if validity_check().await.is_ok() {
                    return Ok(binary);
                }
            }

            download_server_binary(
                delegate.background_executor(),
                delegate.http_client(),
                &url,
                expected_digest.as_deref(),
                &destination_path,
                Self::GITHUB_ASSET_KIND,
            )
            .await?;
            make_file_executable(&server_path).await?;
            remove_matching(&container_dir, |path| path != destination_path).await;
            GithubBinaryMetadata::write_to_file(
                &GithubBinaryMetadata {
                    metadata_version: 1,
                    digest: expected_digest,
                },
                &metadata_path,
            )
            .await?;

            Ok(LanguageServerBinary {
                path: server_path,
                env: None,
                arguments: vec!["server".into()],
            })
        })
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        _: &dyn LspAdapterDelegate,
        _: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        maybe!(async {
            let mut last = None;
            let mut entries = self.fs.read_dir(&container_dir).await?;
            while let Some(entry) = entries.next().await {
                let path = entry?;
                if path.extension().is_some_and(|ext| ext == "metadata") {
                    continue;
                }
                last = Some(path);
            }

            let path = last.context("no cached binary")?;
            let path = match Self::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => {
                    path.join(Self::build_asset_name()?.0).join("ruff")
                }
                AssetKind::Zip => path.join("ruff.exe"),
            };

            anyhow::Ok(LanguageServerBinary {
                path,
                env: None,
                arguments: vec!["server".into()],
            })
        })
        .await
        .log_err()
    }
}

pub(crate) struct PyreflyLspAdapter {
    fs: Arc<dyn Fs>,
}

#[cfg(target_os = "macos")]
impl PyreflyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "macos";
}

#[cfg(target_os = "linux")]
impl PyreflyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::TarGz;
    const ARCH_SERVER_NAME: &str = "linux";
}

#[cfg(target_os = "windows")]
impl PyreflyLspAdapter {
    const GITHUB_ASSET_KIND: AssetKind = AssetKind::Zip;
    const ARCH_SERVER_NAME: &str = "windows";
}

impl PyreflyLspAdapter {
    const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("pyrefly");

    pub(crate) fn new(fs: Arc<dyn Fs>) -> Self {
        Self { fs }
    }

    fn build_asset_name() -> Result<(String, String)> {
        let arch = match consts::ARCH {
            "aarch64" => "arm64",
            "x86" => "i686",
            _ => consts::ARCH,
        };
        let os = Self::ARCH_SERVER_NAME;
        let suffix = match consts::OS {
            "windows" => "zip",
            _ => "tar.gz",
        };
        let asset_name = format!("pyrefly-{os}-{arch}.{suffix}");
        let asset_stem = format!("pyrefly-{os}-{arch}");
        Ok((asset_stem, asset_name))
    }
}

#[async_trait(?Send)]
impl LspAdapter for PyreflyLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        language == "Python"
    }

    async fn process_completions(&self, _items: &mut [lsp::CompletionItem]) {}

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        let label = &item.label;
        let label_len = label.len();
        let grammar = language.grammar()?;
        let highlight_id = match item.kind? {
            lsp::CompletionItemKind::METHOD => grammar.highlight_id_for_name("function.method")?,
            lsp::CompletionItemKind::FUNCTION => grammar.highlight_id_for_name("function")?,
            lsp::CompletionItemKind::CLASS => grammar.highlight_id_for_name("type")?,
            lsp::CompletionItemKind::CONSTANT => grammar.highlight_id_for_name("constant")?,
            _ => return None,
        };
        Some(language::CodeLabel::filtered(
            label.clone(),
            label_len,
            item.filter_text.as_deref(),
            vec![(0..label.len(), highlight_id)],
        ))
    }

    async fn label_for_symbol(
        &self,
        symbol: &Symbol,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        label_for_python_symbol(symbol, language)
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        adapter: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let user_settings = cx
            .update(move |cx| {
                language_server_settings(adapter.as_ref(), &Self::SERVER_NAME, cx)
                    .and_then(|s| s.settings.clone())
            })
            .unwrap_or_default();

        Ok(user_settings)
    }
}

impl LspInstaller for PyreflyLspAdapter {
    type BinaryVersion = GitHubLspBinaryVersion;

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let pyrefly_bin = delegate.which("pyrefly".as_ref()).await?;
        let env = delegate.shell_env().await;
        Some(LanguageServerBinary {
            path: pyrefly_bin,
            env: Some(env),
            arguments: vec!["lsp".into()],
        })
    }

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<GitHubLspBinaryVersion> {
        let release =
            latest_github_release("facebook/pyrefly", true, false, delegate.http_client()).await?;
        let (_, asset_name) = Self::build_asset_name()?;
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == asset_name)
            .with_context(|| format!("no asset found matching `{asset_name:?}`"))?;
        Ok(GitHubLspBinaryVersion {
            name: release.tag_name,
            url: asset.browser_download_url,
            digest: asset.digest,
        })
    }

    fn fetch_server_binary(
        &self,
        latest_version: GitHubLspBinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let delegate = delegate.clone();

        cx.background_executor().spawn(async move {
            let GitHubLspBinaryVersion {
                name,
                url,
                digest: expected_digest,
            } = latest_version;
            let destination_path = container_dir.join(format!("pyrefly-{name}"));

            async_fs::create_dir_all(&destination_path).await?;

            let server_path = match Self::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => {
                    destination_path.join("pyrefly")
                }
                AssetKind::Zip => destination_path.join("pyrefly.exe"),
            };

            let binary = LanguageServerBinary {
                path: server_path.clone(),
                env: None,
                arguments: vec!["lsp".into()],
            };

            let metadata_path = destination_path.with_extension("metadata");
            let metadata = GithubBinaryMetadata::read_from_file(&metadata_path)
                .await
                .ok();
            if let Some(metadata) = metadata {
                let validity_check = async || {
                    delegate
                        .try_exec(LanguageServerBinary {
                            path: server_path.clone(),
                            arguments: vec!["--version".into()],
                            env: None,
                        })
                        .await
                        .inspect_err(|err| {
                            log::warn!(
                                "Unable to run {server_path:?} asset, redownloading: {err:#}",
                            )
                        })
                };
                if let (Some(actual_digest), Some(expected_digest)) =
                    (&metadata.digest, &expected_digest)
                {
                    if actual_digest == expected_digest {
                        if validity_check().await.is_ok() {
                            return Ok(binary);
                        }
                    } else {
                        log::info!(
                            "{destination_path:?} 资源的 SHA-256 校验和不匹配,正在下载新资源。预期: {expected_digest},实际: {actual_digest}"
                        );
                    }
                } else if validity_check().await.is_ok() {
                    return Ok(binary);
                }
            }

            download_server_binary(
                delegate.background_executor(),
                delegate.http_client(),
                &url,
                expected_digest.as_deref(),
                &destination_path,
                Self::GITHUB_ASSET_KIND,
            )
            .await?;
            make_file_executable(&server_path).await?;
            remove_matching(&container_dir, |path| path != destination_path).await;
            GithubBinaryMetadata::write_to_file(
                &GithubBinaryMetadata {
                    metadata_version: 1,
                    digest: expected_digest,
                },
                &metadata_path,
            )
            .await?;

            Ok(LanguageServerBinary {
                path: server_path,
                env: None,
                arguments: vec!["lsp".into()],
            })
        })
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        _: &dyn LspAdapterDelegate,
        _: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        maybe!(async {
            let mut last = None;
            let mut entries = self.fs.read_dir(&container_dir).await?;
            while let Some(entry) = entries.next().await {
                let path = entry?;
                if path.extension().is_some_and(|ext| ext == "metadata") {
                    continue;
                }
                last = Some(path);
            }

            let path = last.context("no cached binary")?;
            let path = match Self::GITHUB_ASSET_KIND {
                AssetKind::TarGz | AssetKind::TarBz2 | AssetKind::Gz => path.join("pyrefly"),
                AssetKind::Zip => path.join("pyrefly.exe"),
            };

            anyhow::Ok(LanguageServerBinary {
                path,
                env: None,
                arguments: vec!["lsp".into()],
            })
        })
        .await
        .log_err()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, BorrowAppContext, Context, TestAppContext};
    use language::{AutoindentMode, Buffer};
    use settings::SettingsStore;
    use std::num::NonZeroU32;

    use crate::python::{
        normalize_pyright_analysis_configuration, python_module_name_from_relative_path,
    };

    #[test]
    fn test_normalize_legacy_basedpyright_analysis_configuration() {
        let mut workspace_configuration = serde_json::json!({
            "basedpyright.analysis": {
                "diagnosticMode": "workspace",
                "typeCheckingMode": "basic"
            }
        });

        normalize_pyright_analysis_configuration(&mut workspace_configuration, "basedpyright");

        assert_eq!(
            workspace_configuration,
            serde_json::json!({
                "basedpyright": {
                    "analysis": {
                        "diagnosticMode": "workspace",
                        "typeCheckingMode": "basic"
                    }
                },
                "basedpyright.analysis": {
                    "diagnosticMode": "workspace",
                    "typeCheckingMode": "basic"
                }
            })
        );
    }

    #[test]
    fn test_normalize_nested_basedpyright_analysis_configuration() {
        let mut workspace_configuration = serde_json::json!({
            "basedpyright": {
                "analysis": {
                    "diagnosticMode": "workspace"
                },
                "unrelated": true
            }
        });

        normalize_pyright_analysis_configuration(&mut workspace_configuration, "basedpyright");

        assert_eq!(
            workspace_configuration,
            serde_json::json!({
                "basedpyright": {
                    "analysis": {
                        "diagnosticMode": "workspace"
                    },
                    "unrelated": true
                },
                "basedpyright.analysis": {
                    "diagnosticMode": "workspace"
                }
            })
        );
    }

    #[test]
    fn test_normalize_merges_both_analysis_configuration_with_conflicts() {
        let mut workspace_configuration = serde_json::json!({
            "basedpyright": {
                "analysis": {
                    "diagnosticMode": "workspace",
                }
            },
            "basedpyright.analysis": {
                "typeCheckingMode": "standard",
                "diagnosticMode": "openFilesOnly"
            }
        });

        normalize_pyright_analysis_configuration(&mut workspace_configuration, "basedpyright");

        // Settings from both forms survive, with the nested form winning on conflicting keys.
        assert_eq!(
            workspace_configuration,
            serde_json::json!({
                "basedpyright": {
                    "analysis": {
                        "diagnosticMode": "workspace",
                        "typeCheckingMode": "standard",
                    }
                },
                "basedpyright.analysis": {
                    "diagnosticMode": "workspace",
                    "typeCheckingMode": "standard",
                }
            })
        );
    }

    #[test]
    fn test_normalize_pyright_analysis_configuration() {
        let mut workspace_configuration = serde_json::json!({
            "python.analysis": {
                "diagnosticMode": "workspace",
                "typeCheckingMode": "basic"
            }
        });

        normalize_pyright_analysis_configuration(&mut workspace_configuration, "python");

        assert_eq!(
            workspace_configuration,
            serde_json::json!({
                "python": {
                    "analysis": {
                        "diagnosticMode": "workspace",
                        "typeCheckingMode": "basic"
                    }
                },
                "python.analysis": {
                    "diagnosticMode": "workspace",
                    "typeCheckingMode": "basic"
                }
            })
        );
    }

    #[gpui::test]
    async fn test_python_autoindent(cx: &mut TestAppContext) {
        cx.executor().set_block_on_ticks(usize::MAX..=usize::MAX);
        let language = crate::language("python", tree_sitter_python::LANGUAGE.into());
        cx.update(|cx| {
            let test_settings = SettingsStore::test(cx);
            cx.set_global(test_settings);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.project.all_languages.defaults.tab_size = NonZeroU32::new(2);
                });
            });
        });

        cx.new(|cx| {
            let mut buffer = Buffer::local("", cx).with_language(language, cx);
            let append = |buffer: &mut Buffer, text: &str, cx: &mut Context<Buffer>| {
                let ix = buffer.len();
                buffer.edit([(ix..ix, text)], Some(AutoindentMode::EachLine), cx);
            };

            // indent after "def():"
            append(&mut buffer, "def a():\n", cx);
            assert_eq!(buffer.text(), "def a():\n  ");

            // preserve indent after blank line
            append(&mut buffer, "\n  ", cx);
            assert_eq!(buffer.text(), "def a():\n  \n  ");

            // indent after "if"
            append(&mut buffer, "if a:\n  ", cx);
            assert_eq!(buffer.text(), "def a():\n  \n  if a:\n    ");

            // preserve indent after statement
            append(&mut buffer, "b()\n", cx);
            assert_eq!(buffer.text(), "def a():\n  \n  if a:\n    b()\n    ");

            // preserve indent after statement
            append(&mut buffer, "else", cx);
            assert_eq!(buffer.text(), "def a():\n  \n  if a:\n    b()\n    else");

            // dedent "else""
            append(&mut buffer, ":", cx);
            assert_eq!(buffer.text(), "def a():\n  \n  if a:\n    b()\n  else:");

            // indent lines after else
            append(&mut buffer, "\n", cx);
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    "
            );

            // indent after an open paren. the closing paren is not indented
            // because there is another token before it on the same line.
            append(&mut buffer, "foo(\n1)", cx);
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    foo(\n      1)"
            );

            // dedent the closing paren if it is shifted to the beginning of the line
            let argument_ix = buffer.text().find('1').unwrap();
            buffer.edit(
                [(argument_ix..argument_ix + 1, "")],
                Some(AutoindentMode::EachLine),
                cx,
            );
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    foo(\n    )"
            );

            // preserve indent after the close paren
            append(&mut buffer, "\n", cx);
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    foo(\n    )\n    "
            );

            // manually outdent the last line
            let end_whitespace_ix = buffer.len() - 4;
            buffer.edit(
                [(end_whitespace_ix..buffer.len(), "")],
                Some(AutoindentMode::EachLine),
                cx,
            );
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    foo(\n    )\n"
            );

            // preserve the newly reduced indentation on the next newline
            append(&mut buffer, "\n", cx);
            assert_eq!(
                buffer.text(),
                "def a():\n  \n  if a:\n    b()\n  else:\n    foo(\n    )\n\n"
            );

            // reset to a for loop statement
            let statement = "for i in range(10):\n  print(i)\n";
            buffer.edit([(0..buffer.len(), statement)], None, cx);

            // insert single line comment after each line
            let eol_ixs = statement
                .char_indices()
                .filter_map(|(ix, c)| if c == '\n' { Some(ix) } else { None })
                .collect::<Vec<usize>>();
            let editions = eol_ixs
                .iter()
                .enumerate()
                .map(|(i, &eol_ix)| (eol_ix..eol_ix, format!(" # comment {}", i + 1)))
                .collect::<Vec<(std::ops::Range<usize>, String)>>();
            buffer.edit(editions, Some(AutoindentMode::EachLine), cx);
            assert_eq!(
                buffer.text(),
                "for i in range(10): # comment 1\n  print(i) # comment 2\n"
            );

            // reset to a simple if statement
            buffer.edit([(0..buffer.len(), "if a:\n  b(\n  )")], None, cx);

            // dedent "else" on the line after a closing paren
            append(&mut buffer, "\n  else:\n", cx);
            assert_eq!(buffer.text(), "if a:\n  b(\n  )\nelse:\n  ");

            buffer
        });
    }

    #[test]
    fn test_python_module_name_from_relative_path() {
        assert_eq!(
            python_module_name_from_relative_path("foo/bar.py"),
            Some("foo.bar".to_string())
        );
        assert_eq!(
            python_module_name_from_relative_path("foo/bar"),
            Some("foo.bar".to_string())
        );
        if cfg!(windows) {
            assert_eq!(
                python_module_name_from_relative_path("foo\\bar.py"),
                Some("foo.bar".to_string())
            );
            assert_eq!(
                python_module_name_from_relative_path("foo\\bar"),
                Some("foo.bar".to_string())
            );
        } else {
            assert_eq!(
                python_module_name_from_relative_path("foo\\bar.py"),
                Some("foo\\bar".to_string())
            );
            assert_eq!(
                python_module_name_from_relative_path("foo\\bar"),
                Some("foo\\bar".to_string())
            );
        }
    }

    #[test]
    fn test_convert_ruff_schema() {
        use super::RuffLspAdapter;

        let raw_schema = serde_json::json!({
            "line-length": {
                "doc": "强制执行长行违规时使用的行长",
                "default": "88",
                "value_type": "int",
                "scope": null,
                "example": "line-length = 120",
                "deprecated": null
            },
            "lint.select": {
                "doc": "要启用的规则代码或前缀列表",
                "default": "[\"E4\", \"E7\", \"E9\", \"F\"]",
                "value_type": "list[RuleSelector]",
                "scope": null,
                "example": "select = [\"E4\", \"E7\", \"E9\", \"F\", \"B\", \"Q\"]",
                "deprecated": null
            },
            "lint.isort.case-sensitive": {
                "doc": "排序导入时考虑大小写。",
                "default": "false",
                "value_type": "bool",
                "scope": null,
                "example": "case-sensitive = true",
                "deprecated": null
            },
            "format.quote-style": {
                "doc": "配置字符串的首选引号字符。",
                "default": "\"double\"",
                "value_type": "\"double\" | \"single\" | \"preserve\"",
                "scope": null,
                "example": "quote-style = \"single\"",
                "deprecated": null
            }
        });

        let converted = RuffLspAdapter::convert_ruff_schema(&raw_schema);

        assert!(converted.is_object());
        assert_eq!(
            converted.get("type").and_then(|v| v.as_str()),
            Some("object")
        );

        let properties = converted
            .get("properties")
            .expect("should have properties")
            .as_object()
            .expect("properties should be an object");

        assert!(properties.contains_key("line-length"));
        assert!(properties.contains_key("lint"));
        assert!(properties.contains_key("format"));

        let line_length = properties
            .get("line-length")
            .expect("should have line-length")
            .as_object()
            .expect("line-length should be an object");

        assert_eq!(
            line_length.get("type").and_then(|v| v.as_str()),
            Some("integer")
        );
        assert_eq!(
            line_length.get("default").and_then(|v| v.as_str()),
            Some("88")
        );

        let lint = properties
            .get("lint")
            .expect("should have lint")
            .as_object()
            .expect("lint should be an object");

        let lint_props = lint
            .get("properties")
            .expect("lint should have properties")
            .as_object()
            .expect("lint properties should be an object");

        assert!(lint_props.contains_key("select"));
        assert!(lint_props.contains_key("isort"));

        let select = lint_props.get("select").expect("should have select");
        assert_eq!(select.get("type").and_then(|v| v.as_str()), Some("array"));

        let isort = lint_props
            .get("isort")
            .expect("should have isort")
            .as_object()
            .expect("isort should be an object");

        let isort_props = isort
            .get("properties")
            .expect("isort should have properties")
            .as_object()
            .expect("isort properties should be an object");

        let case_sensitive = isort_props
            .get("case-sensitive")
            .expect("should have case-sensitive");

        assert_eq!(
            case_sensitive.get("type").and_then(|v| v.as_str()),
            Some("boolean")
        );
        assert!(case_sensitive.get("markdownDescription").is_some());

        let format = properties
            .get("format")
            .expect("should have format")
            .as_object()
            .expect("format should be an object");

        let format_props = format
            .get("properties")
            .expect("format should have properties")
            .as_object()
            .expect("format properties should be an object");

        let quote_style = format_props
            .get("quote-style")
            .expect("should have quote-style");

        assert_eq!(
            quote_style.get("type").and_then(|v| v.as_str()),
            Some("string")
        );

        let enum_values = quote_style
            .get("enum")
            .expect("should have enum")
            .as_array()
            .expect("enum should be an array");

        assert_eq!(enum_values.len(), 3);
        assert!(enum_values.contains(&serde_json::json!("double")));
        assert!(enum_values.contains(&serde_json::json!("single")));
        assert!(enum_values.contains(&serde_json::json!("preserve")));
    }

    mod pyproject_manifest_tests {
        use std::collections::HashSet;
        use std::sync::Arc;

        use language::{ManifestDelegate, ManifestProvider, ManifestQuery};
        use settings::WorktreeId;
        use util::rel_path::RelPath;

        use crate::python::PyprojectTomlManifestProvider;

        struct FakeManifestDelegate {
            existing_files: HashSet<&'static str>,
        }

        impl ManifestDelegate for FakeManifestDelegate {
            fn worktree_id(&self) -> WorktreeId {
                WorktreeId::from_usize(0)
            }

            fn exists(&self, path: &RelPath, _is_dir: Option<bool>) -> bool {
                self.existing_files.contains(path.as_unix_str())
            }
        }

        fn search(files: &[&'static str], query_path: &str) -> Option<Arc<RelPath>> {
            let delegate = Arc::new(FakeManifestDelegate {
                existing_files: files.iter().copied().collect(),
            });
            let provider = PyprojectTomlManifestProvider;
            provider.search(ManifestQuery {
                path: RelPath::from_unix_str(query_path).unwrap().into(),
                depth: 10,
                delegate,
            })
        }

        #[test]
        fn test_simple_project_no_lockfile() {
            let result = search(&["project/pyproject.toml"], "project/src/main.py");
            assert_eq!(result.as_deref(), RelPath::from_unix_str("project").ok());
        }

        #[test]
        fn test_uv_workspace_returns_root() {
            let result = search(
                &[
                    "pyproject.toml",
                    "uv.lock",
                    "packages/subproject/pyproject.toml",
                ],
                "packages/subproject/src/main.py",
            );
            assert_eq!(result.as_deref(), RelPath::from_unix_str("").ok());
        }

        #[test]
        fn test_poetry_workspace_returns_root() {
            let result = search(
                &["pyproject.toml", "poetry.lock", "libs/mylib/pyproject.toml"],
                "libs/mylib/src/main.py",
            );
            assert_eq!(result.as_deref(), RelPath::from_unix_str("").ok());
        }

        #[test]
        fn test_pdm_workspace_returns_root() {
            let result = search(
                &[
                    "pyproject.toml",
                    "pdm.lock",
                    "packages/mypackage/pyproject.toml",
                ],
                "packages/mypackage/src/main.py",
            );
            assert_eq!(result.as_deref(), RelPath::from_unix_str("").ok());
        }

        #[test]
        fn test_independent_subprojects_no_lockfile_at_root() {
            let result_a = search(
                &["project-a/pyproject.toml", "project-b/pyproject.toml"],
                "project-a/src/main.py",
            );
            assert_eq!(
                result_a.as_deref(),
                RelPath::from_unix_str("project-a").ok()
            );

            let result_b = search(
                &["project-a/pyproject.toml", "project-b/pyproject.toml"],
                "project-b/src/main.py",
            );
            assert_eq!(
                result_b.as_deref(),
                RelPath::from_unix_str("project-b").ok()
            );
        }

        #[test]
        fn test_no_pyproject_returns_none() {
            let result = search(&[], "src/main.py");
            assert_eq!(result, None);
        }

        #[test]
        fn test_subproject_with_own_lockfile_and_workspace_root() {
            // Both root and subproject have lockfiles; should return root (outermost)
            let result = search(
                &[
                    "pyproject.toml",
                    "uv.lock",
                    "packages/sub/pyproject.toml",
                    "packages/sub/uv.lock",
                ],
                "packages/sub/src/main.py",
            );
            assert_eq!(result.as_deref(), RelPath::from_unix_str("").ok());
        }

        #[test]
        fn test_depth_limits_search() {
            let delegate = Arc::new(FakeManifestDelegate {
                existing_files: ["pyproject.toml", "uv.lock", "deep/nested/pyproject.toml"]
                    .into_iter()
                    .collect(),
            });
            let provider = PyprojectTomlManifestProvider;
            // depth=3 from "deep/nested/src/main.py" searches:
            //   "deep/nested/src/main.py", "deep/nested/src", and "deep/nested"
            // It won't reach "deep" or root ""
            let result = provider.search(ManifestQuery {
                path: RelPath::from_unix_str("deep/nested/src/main.py")
                    .unwrap()
                    .into(),
                depth: 3,
                delegate,
            });
            assert_eq!(
                result.as_deref(),
                RelPath::from_unix_str("deep/nested").ok()
            );
        }
    }
}
