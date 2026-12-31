//! Paths to locations used by Zed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use util::paths::SanitizedPath;
pub use util::paths::home_dir;
use util::rel_path::RelPath;

/// A default editorconfig file name to use when resolving project settings.
pub const EDITORCONFIG_NAME: &str = ".editorconfig";

/// The application name, used to derive platform-specific data, config, cache,
/// and state directory paths.
///
/// Forks should change this to avoid colliding with Zed's user data.
pub const APP_NAME: &str = "Weft";

/// Lowercased form of [`APP_NAME`], for use in XDG-style paths on
/// Linux/FreeBSD and the macOS `~/.config` fallback.
pub const APP_NAME_LOWERCASE: &str = {
    assert!(!APP_NAME.is_empty(), "APP_NAME 不能为空");
    assert!(APP_NAME.as_bytes().is_ascii(), "APP_NAME 必须为 ASCII 字符");
    const BYTES: [u8; APP_NAME.len()] = {
        let mut bytes = [0u8; APP_NAME.len()];
        let mut i = 0;
        while i < APP_NAME.len() {
            assert!(
                APP_NAME.as_bytes()[i] != b'/' && APP_NAME.as_bytes()[i] != b'\\',
                "APP_NAME 不能包含路径分隔符",
            );
            assert!(
                APP_NAME.as_bytes()[i] >= 0x20,
                "APP_NAME 不能包含控制字符"
            );
            bytes[i] = APP_NAME.as_bytes()[i];
            i += 1;
        }
        bytes.make_ascii_lowercase();
        bytes
    };
    match std::str::from_utf8(&BYTES) {
        Ok(s) => s,
        Err(_) => unreachable!(),
    }
};

const WINDOWS_DATA_FOLDER: &str = const_format::concatcp!(".", APP_NAME_LOWERCASE);

/// A custom data directory override, set only by `set_custom_data_dir` or `try_set_custom_data_dir`.
/// This is used to override the default data directory location.
/// The directory will be created if it doesn't exist when set.
static CUSTOM_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Whether `CUSTOM_DATA_DIR` was explicitly set via `--user-data-dir` CLI flag.
static CLI_DATA_DIR_OVERRIDE: OnceLock<bool> = OnceLock::new();

/// The resolved data directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is `~/Library/Application Support/Weft`.
/// On Linux/FreeBSD, this is `$XDG_DATA_HOME/weft`.
/// On Windows, this is `%USERPROFILE%\.weft`.
static CURRENT_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The resolved config directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is `~/.config/weft`.
/// On Linux/FreeBSD, this is `$XDG_CONFIG_HOME/weft`.
/// On Windows, this is `%USERPROFILE%\.weft\config`.
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Returns the relative path to the weft_server directory on the ssh host.
pub fn remote_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".weft_server").unwrap());
    *CACHED
}

// Remove this once 223 goes stable
/// Returns the relative path to the weft_wsl_server directory on the wsl host.
pub fn remote_wsl_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".weft_wsl_server").unwrap());
    *CACHED
}

pub fn is_cli_data_dir_override() -> bool {
    CLI_DATA_DIR_OVERRIDE.get().copied().unwrap_or(false)
}

pub fn is_using_custom_data_dir() -> bool {
    CUSTOM_DATA_DIR.get().is_some()
}

/// Sets a custom directory for all user data, overriding the default data directory.
/// This function must be called before any other path operations that depend on the data directory.
/// The directory's path will be canonicalized to an absolute path by a blocking FS operation.
/// The directory will be created if it doesn't exist.
///
/// # Arguments
///
/// * `dir` - The path to use as the custom data directory. This will be used as the base
///   directory for all user data, including databases, extensions, and logs.
///
/// # Returns
///
/// A reference to the static `PathBuf` containing the custom data directory path.
///
/// # Panics
///
/// Panics if:
/// * Called after the data directory has been initialized (e.g., via `data_dir` or `config_dir`)
/// * The directory's path cannot be canonicalized to an absolute path
/// * The directory cannot be created
pub fn set_custom_data_dir(dir: &str) -> &'static PathBuf {
    try_set_custom_data_dir(Path::new(dir))
        .expect("failed to initialize custom data directory")
}

/// Fallible version of [`set_custom_data_dir`].
pub fn try_set_custom_data_dir(dir: &Path) -> anyhow::Result<&'static PathBuf> {
    if CURRENT_DATA_DIR.get().is_some() || CONFIG_DIR.get().is_some() {
        anyhow::bail!("set_custom_data_dir called after data_dir or config_dir was initialized");
    }
    if let Some(existing) = CUSTOM_DATA_DIR.get() {
        return Ok(existing);
    }
    fs::create_dir_all(dir).with_context(|| {
        format!("创建自定义数据目录 {} 失败", dir.display())
    })?;
    let canonicalized = dir.canonicalize().with_context(|| {
        format!("规范化自定义数据目录 {} 失败", dir.display())
    })?;
    // On Windows, `canonicalize` produces extended-length paths prefixed
    // with `\\?\`. Strip that prefix so downstream consumers (e.g.
    // Node.js language servers) that receive derived paths as arguments
    // don't choke on the verbatim syntax.
    let sanitized = SanitizedPath::new(&canonicalized).as_path().to_path_buf();
    let _already_set = CUSTOM_DATA_DIR.set(sanitized);
    CUSTOM_DATA_DIR
        .get()
        .context("custom data directory OnceLock was unexpectedly empty")
}

/// Returns the platform default data directory path without consulting overrides.
pub fn default_data_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        home_dir()
            .join("Library/Application Support")
            .join(APP_NAME)
    } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        if let Ok(flatpak_xdg_data) = std::env::var("FLATPAK_XDG_DATA_HOME") {
            flatpak_xdg_data.into()
        } else {
            dirs::data_local_dir().expect("failed to determine XDG_DATA_HOME directory")
        }
        .join(APP_NAME_LOWERCASE)
    } else if cfg!(target_os = "windows") {
        home_dir().join(WINDOWS_DATA_FOLDER)
    } else {
        home_dir().join(".config").join(APP_NAME_LOWERCASE)
    }
}

fn default_config_dir(data_dir: &Path) -> PathBuf {
    if cfg!(target_os = "windows") {
        data_dir.join("config")
    } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        if let Ok(flatpak_xdg_config) = std::env::var("FLATPAK_XDG_CONFIG_HOME") {
            flatpak_xdg_config.into()
        } else {
            dirs::config_dir().expect("failed to determine XDG_CONFIG_HOME directory")
        }
        .join(APP_NAME_LOWERCASE)
    } else {
        home_dir().join(".config").join(APP_NAME_LOWERCASE)
    }
}

/// Returns the path to the configuration directory used by Zed.
pub fn config_dir() -> &'static PathBuf {
    CONFIG_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            custom_dir.join("config")
        } else {
            default_config_dir(data_dir())
        }
    })
}

/// Returns the path to the data directory used by Zed.
pub fn data_dir() -> &'static PathBuf {
    CURRENT_DATA_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            custom_dir.clone()
        } else {
            default_data_dir()
        }
    })
}

pub fn state_dir() -> &'static PathBuf {
    if cfg!(target_os = "windows") {
        return data_dir();
    }

    static STATE_DIR: OnceLock<PathBuf> = OnceLock::new();
    STATE_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") {
            return home_dir().join(".local").join("state").join(APP_NAME);
        }

        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            return if let Ok(flatpak_xdg_state) = std::env::var("FLATPAK_XDG_STATE_HOME") {
                flatpak_xdg_state.into()
            } else {
                dirs::state_dir().expect("无法确定 XDG_STATE_HOME 目录")
            }
            .join(APP_NAME_LOWERCASE);
        } else {
            return dirs::data_local_dir()
                .expect("failed to determine local data directory")
                .join(APP_NAME);
        }
    })
}

/// Returns the path to the temp directory used by Zed.
pub fn temp_dir() -> &'static PathBuf {
    static TEMP_DIR: OnceLock<PathBuf> = OnceLock::new();
    TEMP_DIR.get_or_init(|| {
        if cfg!(target_os = "windows") {
            return data_dir().join("temp");
        }
        if cfg!(target_os = "macos") {
            return dirs::cache_dir()
                .expect("failed to determine cachesDirectory directory")
                .join(APP_NAME);
        }

        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            return if let Ok(flatpak_xdg_cache) = std::env::var("FLATPAK_XDG_CACHE_HOME") {
                flatpak_xdg_cache.into()
            } else {
                dirs::cache_dir().expect("failed to determine XDG_CACHE_HOME directory")
            }
            .join(APP_NAME_LOWERCASE);
        }

        home_dir().join(".cache").join(APP_NAME_LOWERCASE)
    })
}

/// Returns the path to the hang traces directory.
pub fn hang_traces_dir() -> &'static PathBuf {
    static LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOGS_DIR.get_or_init(|| logs_dir().join("hang-traces"))
}

/// Returns the path to the logs directory.
pub fn logs_dir() -> &'static PathBuf {
    static LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOGS_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") {
            home_dir().join("Library/Logs").join(APP_NAME)
        } else {
            data_dir().join("logs")
        }
    })
}

/// Returns the path to the Zed server directory on this SSH host.
pub fn remote_server_state_dir() -> &'static PathBuf {
    static REMOTE_SERVER_STATE: OnceLock<PathBuf> = OnceLock::new();
    REMOTE_SERVER_STATE.get_or_init(|| data_dir().join("server_state"))
}

/// Returns the path to the `Weft.log` file.
pub fn log_file() -> &'static PathBuf {
    static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    LOG_FILE.get_or_init(|| logs_dir().join(format!("{}.log", APP_NAME)))
}

/// Returns the path to the `Weft.log.old` file.
pub fn old_log_file() -> &'static PathBuf {
    static OLD_LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    OLD_LOG_FILE.get_or_init(|| logs_dir().join(format!("{}.log.old", APP_NAME)))
}

/// Returns the path to the database directory.
pub fn database_dir() -> &'static PathBuf {
    static DATABASE_DIR: OnceLock<PathBuf> = OnceLock::new();
    DATABASE_DIR.get_or_init(|| data_dir().join("db"))
}

/// Returns the path to the `settings.json` file.
pub fn settings_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings.json"))
}

/// Returns the path to the global settings file.
pub fn global_settings_file() -> &'static PathBuf {
    static GLOBAL_SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    GLOBAL_SETTINGS_FILE.get_or_init(|| config_dir().join("global_settings.json"))
}

/// Returns the path to the `settings_backup.json` file.
pub fn settings_backup_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings_backup.json"))
}

/// Returns the path to the `keymap.json` file.
pub fn keymap_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap.json"))
}

/// Returns the path to the `keymap_backup.json` file.
pub fn keymap_backup_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap_backup.json"))
}

/// Returns the path to the `tasks.json` file.
pub fn tasks_file() -> &'static PathBuf {
    static TASKS_FILE: OnceLock<PathBuf> = OnceLock::new();
    TASKS_FILE.get_or_init(|| config_dir().join("tasks.json"))
}

/// Returns the path to the user-global `AGENTS.md` file.
///
/// This file holds personal agent instructions that apply to every project the
/// user opens, and is loaded into the native Zed agent's system prompt.
pub fn agents_file() -> &'static PathBuf {
    static AGENTS_FILE: OnceLock<PathBuf> = OnceLock::new();
    AGENTS_FILE.get_or_init(|| config_dir().join("AGENTS.md"))
}

/// User-facing display form of the user-global `AGENTS.md` file path —
/// i.e. what a human should see in messages and prompts, with the
/// platform's native path separator and home/config directory shorthand.
///
/// The display path uses the default location, which can differ from `agents_file()`
/// when the user overrides the data or configuration directory.
#[cfg(target_os = "windows")]
pub const GLOBAL_AGENTS_FILE_DISPLAY: &str =
    const_format::concatcp!("%USERPROFILE%\\", WINDOWS_DATA_FOLDER, "\\config\\AGENTS.md");
#[cfg(not(target_os = "windows"))]
pub const GLOBAL_AGENTS_FILE_DISPLAY: &str =
    const_format::concatcp!("~/.config/", APP_NAME_LOWERCASE, "/AGENTS.md");

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored.
pub fn extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("extensions"))
}

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored on a remote.
pub fn remote_extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("remote_extensions"))
}

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored on a remote.
pub fn remote_extensions_uploads_dir() -> &'static PathBuf {
    static UPLOAD_DIR: OnceLock<PathBuf> = OnceLock::new();
    UPLOAD_DIR.get_or_init(|| remote_extensions_dir().join("uploads"))
}

/// Returns the path to the themes directory.
///
/// This is where themes that are not provided by extensions are stored.
pub fn themes_dir() -> &'static PathBuf {
    static THEMES_DIR: OnceLock<PathBuf> = OnceLock::new();
    THEMES_DIR.get_or_init(|| config_dir().join("themes"))
}

const AI_FOLDER: &str = "ai";

pub fn ai_dir() -> &'static PathBuf {
    static AI_DIR: LazyLock<PathBuf> = LazyLock::new(|| data_dir().join(AI_FOLDER));
    &AI_DIR
}

pub fn sessions_dir() -> PathBuf {
    ai_dir().join("sessions")
}

pub fn plans_dir() -> PathBuf {
    ai_dir().join("plans")
}

pub fn model_calls_dir() -> PathBuf {
    ai_dir().join("model-calls")
}

pub fn collaboration_dir(data_root: &Path) -> PathBuf {
    data_root.join(AI_FOLDER).join("collaboration")
}

pub fn search_index_dir() -> &'static PathBuf {
    static INDEX: LazyLock<PathBuf> = LazyLock::new(|| ai_dir().join("cache").join("search-index"));
    &INDEX
}

/// The prompt library database, separate from editable template overrides.
pub fn prompts_dir() -> &'static PathBuf {
    static PROMPTS_DIR: OnceLock<PathBuf> = OnceLock::new();
    PROMPTS_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") {
            config_dir().join("prompts")
        } else {
            ai_dir().join("prompts")
        }
    })
}

/// Returns the path to the prompt templates directory.
///
/// This is where the prompt templates for core features can be overridden with templates.
///
/// # Arguments
///
/// * `dev_mode` - If true, assumes the current working directory is the Zed repository.
pub fn prompt_overrides_dir(repo_path: Option<&Path>) -> PathBuf {
    if let Some(path) = repo_path {
        let dev_path = path.join("assets").join("prompts");
        if dev_path.exists() {
            return dev_path;
        }
    }

    static PROMPT_TEMPLATES_DIR: OnceLock<PathBuf> = OnceLock::new();
    PROMPT_TEMPLATES_DIR
        .get_or_init(|| {
            if cfg!(target_os = "macos") {
                config_dir().join("prompt_overrides")
            } else {
                ai_dir().join("prompt-templates")
            }
        })
        .clone()
}

fn tools_dir() -> &'static PathBuf {
    static TOOLS_DIR: LazyLock<PathBuf> = LazyLock::new(|| data_dir().join("tools"));
    &TOOLS_DIR
}

pub fn node_dir() -> PathBuf {
    tools_dir().join("node")
}

/// Returns the path to the languages directory.
///
/// This is where language servers are downloaded to for languages built-in to Zed.
pub fn languages_dir() -> &'static PathBuf {
    static LANGUAGES_DIR: OnceLock<PathBuf> = OnceLock::new();
    LANGUAGES_DIR.get_or_init(|| tools_dir().join("language-servers"))
}

/// Returns the path to the external agents directory
///
/// This is where agent servers are downloaded to
pub fn external_agents_dir() -> &'static PathBuf {
    static EXTERNAL_AGENTS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTERNAL_AGENTS_DIR.get_or_init(|| ai_dir().join("external-agents"))
}

/// Returns the path to the Copilot directory.
pub fn copilot_dir() -> &'static PathBuf {
    static COPILOT_DIR: OnceLock<PathBuf> = OnceLock::new();
    COPILOT_DIR.get_or_init(|| ai_dir().join("copilot"))
}

/// Returns the path to the default Prettier directory.
pub fn default_prettier_dir() -> &'static PathBuf {
    static DEFAULT_PRETTIER_DIR: OnceLock<PathBuf> = OnceLock::new();
    DEFAULT_PRETTIER_DIR.get_or_init(|| tools_dir().join("prettier"))
}

/// Returns the path to the directory that holds the embedding model used to
/// rank the results of the `grep` agent tool.
pub fn embedding_model_dir() -> &'static PathBuf {
    static EMBEDDING_MODEL_DIR: OnceLock<PathBuf> = OnceLock::new();
    EMBEDDING_MODEL_DIR.get_or_init(|| ai_dir().join("cache").join("embedding-model"))
}

/// Returns the path to the remote server binaries directory.
pub fn remote_servers_dir() -> &'static PathBuf {
    static REMOTE_SERVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
    REMOTE_SERVERS_DIR.get_or_init(|| tools_dir().join("remote-servers"))
}

/// Returns the relative path to a `.weft` folder within a project.
pub fn local_settings_folder_name() -> &'static str {
    ".weft"
}

/// Returns the relative path to a `.vscode` folder within a project.
pub fn local_vscode_folder_name() -> &'static str {
    ".vscode"
}

/// Returns the relative path to a `settings.json` file within a project.
pub fn local_settings_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".weft/settings.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `tasks.json` file within a project.
pub fn local_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".weft/tasks.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/tasks.json` file within a project.
pub fn local_vscode_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".vscode/tasks.json").unwrap());
    *CACHED
}

pub fn task_file_name() -> &'static str {
    "tasks.json"
}

pub fn user_ssh_config_file() -> PathBuf {
    home_dir().join(".ssh/config")
}

pub fn global_ssh_config_file() -> Option<&'static Path> {
    if cfg!(windows) {
        None
    } else {
        Some(Path::new("/etc/ssh/ssh_config"))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn global_gitignore_path() -> Option<PathBuf> {
    Some(home_dir().join(".config").join("git").join("ignore"))
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn global_gitignore_path() -> Option<PathBuf> {
    static GLOBAL_GITIGNORE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    GLOBAL_GITIGNORE_PATH
        .get_or_init(::ignore::gitignore::gitconfig_excludes_path)
        .clone()
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DataDirBootstrapConfig {
    custom_data_dir: Option<PathBuf>,
    pending_migration: Option<PendingDataDirMigration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingDataDirMigration {
    source_dir: PathBuf,
    target_dir: PathBuf,
    reset_to_default: bool,
}

/// Returns the fixed path outside `.weft` used to persist a custom data directory
/// location and any pending migration scheduled before restart.
pub fn bootstrap_config_file() -> PathBuf {
    if cfg!(target_os = "windows") {
        dirs::data_local_dir()
            .unwrap_or_else(|| home_dir().clone())
            .join(APP_NAME)
            .join("data_dir.json")
    } else {
        dirs::config_dir()
            .unwrap_or_else(|| home_dir().join(".config"))
            .join(format!("{APP_NAME_LOWERCASE}-data-dir.json"))
    }
}

fn normalize_for_comparison(path: &Path) -> PathBuf {
    let mut current: Option<&Path> = Some(path);
    let mut suffix_components = Vec::new();
    while let Some(ancestor) = current {
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut result = SanitizedPath::new(&canonical).as_path().to_path_buf();
            for component in suffix_components.into_iter().rev() {
                result.push(component);
            }
            return result;
        }
        if let Some(file_name) = ancestor.file_name() {
            suffix_components.push(file_name.to_os_string());
        }
        current = ancestor.parent();
    }
    SanitizedPath::new(path).as_path().to_path_buf()
}

fn read_bootstrap_config(bootstrap_path: &Path) -> anyhow::Result<DataDirBootstrapConfig> {
    match fs::read_to_string(bootstrap_path) {
        Ok(content) => serde_json::from_str(&content).with_context(|| {
            format!(
                "解析数据目录引导配置 {} 失败",
                bootstrap_path.display()
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(DataDirBootstrapConfig::default())
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "读取数据目录引导配置 {} 失败",
                bootstrap_path.display()
            )
        }),
    }
}

fn write_bootstrap_config(
    bootstrap_path: &Path,
    config: &DataDirBootstrapConfig,
) -> anyhow::Result<()> {
    if let Some(parent) = bootstrap_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "创建引导配置目录 {} 失败",
                parent.display()
            )
        })?;
    }
    let serialized = serde_json::to_string_pretty(config)
        .context("序列化数据目录引导配置失败")?;
    let temp_path = bootstrap_path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&temp_path, serialized).with_context(|| {
        format!("写入临时引导配置 {} 失败", temp_path.display())
    })?;
    if let Err(rename_error) = fs::rename(&temp_path, bootstrap_path) {
        if let Err(remove_error) = fs::remove_file(&temp_path) {
            return Err(rename_error).context(format!(
                "替换引导配置 {} 失败（清理临时文件也失败: {remove_error}）",
                bootstrap_path.display()
            ));
        }
        return Err(rename_error).with_context(|| {
            format!("替换引导配置 {} 失败", bootstrap_path.display())
        });
    }
    Ok(())
}

/// Resolves `<parent_dir>/.weft` and validates it as a migration target.
pub fn resolve_and_validate_migration_target(parent_dir: &Path) -> anyhow::Result<PathBuf> {
    let target_dir = parent_dir.join(local_settings_folder_name());
    validate_migration_target_with_source(data_dir(), &target_dir)
}

/// Validates an exact target directory path (such as [`default_data_dir`]) as a migration target.
pub fn validate_migration_target(target_dir: &Path) -> anyhow::Result<PathBuf> {
    validate_migration_target_with_source(data_dir(), target_dir)
}

fn validate_migration_target_with_source(
    source_dir: &Path,
    target_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let target_parent = target_dir.parent().with_context(|| {
        format!("目标路径 {} 没有有效的父目录", target_dir.display())
    })?;
    if !target_parent.is_dir() {
        anyhow::bail!("目标父目录不存在或不是有效目录：{}", target_parent.display());
    }

    let normalized_source = normalize_for_comparison(source_dir);
    let normalized_target = normalize_for_comparison(target_dir);

    if normalized_target == normalized_source {
        anyhow::bail!("目标位置与当前数据目录相同，无需迁移");
    }
    if directories_overlap(&normalized_source, &normalized_target) {
        anyhow::bail!("目标目录不能位于当前数据目录内部，也不能包含当前数据目录");
    }

    ensure_empty_migration_target(&normalized_target)?;
    tempfile::tempdir_in(target_parent)
        .with_context(|| format!("目标父目录不可写：{}", target_parent.display()))?
        .close()
        .context("清理权限测试目录失败")?;

    Ok(normalized_target)
}

fn directories_overlap(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

fn directory_is_empty(path: &Path) -> anyhow::Result<bool> {
    let mut entries = fs::read_dir(path)
        .with_context(|| format!("无法读取目录 {}", path.display()))?;
    let first = entries
        .next()
        .transpose()
        .with_context(|| format!("无法遍历目录 {}", path.display()))?;
    Ok(first.is_none())
}

fn ensure_empty_migration_target(target: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            anyhow::ensure!(metadata.is_dir(), "迁移目标不是目录：{}", target.display());
            anyhow::ensure!(
                directory_is_empty(target)?,
                "目标目录已存在且不为空：{}。请先清空该目录或选择其他位置。",
                target.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("无法检查目标目录 {}", target.display())),
    }
}

/// Schedules a `.weft` directory migration to execute on next launch before paths, logs, and DBs initialize.
pub fn schedule_data_dir_migration(target_dir: PathBuf, reset_to_default: bool) -> anyhow::Result<()> {
    schedule_data_dir_migration_at(&bootstrap_config_file(), data_dir(), target_dir, reset_to_default)
}

fn schedule_data_dir_migration_at(
    bootstrap_path: &Path,
    source_dir: &Path,
    target_dir: PathBuf,
    reset_to_default: bool,
) -> anyhow::Result<()> {
    let validated_target = validate_migration_target_with_source(source_dir, &target_dir)?;
    let mut config = read_bootstrap_config(bootstrap_path)?;
    config.pending_migration = Some(PendingDataDirMigration {
        source_dir: normalize_for_comparison(source_dir),
        target_dir: validated_target,
        reset_to_default,
    });
    write_bootstrap_config(bootstrap_path, &config)
}

fn is_transient_socket_entry(file_name: &std::ffi::OsStr, file_type: &fs::FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if file_type.is_socket() {
            return true;
        }
    }
    #[cfg(not(unix))]
    let _ = file_type;

    file_name
        .to_str()
        .is_some_and(|name| name.starts_with("weft-") && name.ends_with(".sock"))
}

fn copy_symlink_or_file(source_path: &Path, target_path: &Path) -> anyhow::Result<()> {
    let link_target = fs::read_link(source_path).with_context(|| {
        format!("读取符号链接 {} 失败", source_path.display())
    })?;

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&link_target, target_path).with_context(|| {
            format!(
                "创建符号链接 {} -> {} 失败",
                target_path.display(),
                link_target.display()
            )
        })
    }

    #[cfg(windows)]
    {
        let resolved_is_dir = fs::metadata(source_path)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        let symlink_result = if resolved_is_dir {
            std::os::windows::fs::symlink_dir(&link_target, target_path)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target_path)
        };
        if let Err(symlink_error) = symlink_result {
            if !resolved_is_dir && source_path.is_file() {
                fs::copy(source_path, target_path).with_context(|| {
                    format!(
                        "创建符号链接失败 ({symlink_error})，回退复制文件 {} -> {} 也失败",
                        source_path.display(),
                        target_path.display()
                    )
                })?;
                return Ok(());
            }
            return Err(symlink_error).with_context(|| {
                format!(
                    "创建符号链接 {} -> {} 失败",
                    target_path.display(),
                    link_target.display()
                )
            });
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (link_target, target_path);
        Ok(())
    }
}

fn copy_dir_recursive(
    source_dir: &Path,
    target_dir: &Path,
    skip_config_dir: bool,
) -> anyhow::Result<()> {
    let entries = fs::read_dir(source_dir)
        .with_context(|| format!("读取源目录 {} 失败", source_dir.display()))?;
    fs::create_dir(target_dir)
        .with_context(|| format!("创建暂存目录 {} 失败", target_dir.display()))?;
    for entry_result in entries {
        let entry = entry_result.with_context(|| {
            format!("遍历源目录 {} 失败", source_dir.display())
        })?;
        let file_type = entry.file_type().with_context(|| {
            format!("获取文件类型 {} 失败", entry.path().display())
        })?;
        let file_name = entry.file_name();
        if (skip_config_dir && file_name == "config")
            || is_transient_socket_entry(&file_name, &file_type)
        {
            continue;
        }

        let source_path = entry.path();
        let target_path = target_dir.join(&file_name);

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &target_path, false)?;
        } else if file_type.is_symlink() {
            copy_symlink_or_file(&source_path, &target_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &target_path).with_context(|| {
                format!(
                    "复制文件 {} 到 {} 失败",
                    source_path.display(),
                    target_path.display()
                )
            })?;
        } else {
            anyhow::bail!("无法迁移此类型的文件：{}", source_path.display());
        }
    }

    #[cfg(unix)]
    fs::set_permissions(target_dir, fs::metadata(source_dir)?.permissions())
        .with_context(|| format!("无法保留目录权限 {}", target_dir.display()))?;
    Ok(())
}

fn open_data_dir_lock(bootstrap_path: &Path) -> anyhow::Result<fs::File> {
    let lock_path = bootstrap_path.with_extension("lock");
    let parent = lock_path.parent().context("数据目录锁没有父目录")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("无法创建数据目录锁的父目录 {}", parent.display()))?;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("无法打开数据目录锁 {}", lock_path.display()))
}

fn try_lock_data_dir(file: &fs::File, exclusive: bool) -> anyhow::Result<()> {
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match result {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) if exclusive => {
            anyhow::bail!("其他 Weft 实例仍在运行。请关闭所有实例后重新启动以迁移数据目录。")
        }
        Err(fs::TryLockError::WouldBlock) => anyhow::bail!("Weft 正在迁移数据目录，请稍后重试。"),
        Err(fs::TryLockError::Error(error)) => Err(error).context("无法锁定 Weft 数据目录"),
    }
}

fn layout_directory_exists(path: &Path) -> anyhow::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("无法检查目录 {}", path.display())),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        anyhow::ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "目录被重定向，无法自动整理：{}", path.display()
        );
    }
    anyhow::ensure!(metadata.is_dir(), "不是普通目录，无法自动整理：{}", path.display());
    Ok(true)
}

fn upgrade_data_layout(lock: &fs::File, warnings: &mut Vec<String>) -> anyhow::Result<()> {
    let data = data_dir();
    let mut moves = vec![
        (data.join("threads"), sessions_dir()),
        (config_dir().join("plans"), plans_dir()),
        (data.join("collaboration"), collaboration_dir(data)),
        (data.join("model_calls"), model_calls_dir()),
        (data.join("external_agents"), external_agents_dir().clone()),
        (data.join("copilot"), copilot_dir().clone()),
        (data.join("semble"), embedding_model_dir().clone()),
        (data.join("tgrep-index"), search_index_dir().clone()),
        (data.join("node"), node_dir()),
        (data.join("prettier"), default_prettier_dir().clone()),
        (data.join("languages"), languages_dir().clone()),
        (data.join("remote_servers"), remote_servers_dir().clone()),
        (data.join("hang_traces"), hang_traces_dir().clone()),
    ];
    if !cfg!(target_os = "macos") {
        moves.push((data.join("prompts"), prompts_dir().clone()));
        moves.push((data.join("prompt_overrides"), prompt_overrides_dir(None)));
    }

    let mut pending = Vec::new();
    for (source, target) in moves {
        if !layout_directory_exists(&source)? {
            continue;
        }
        if source.starts_with(config_dir()) {
            layout_directory_exists(config_dir())?;
        }
        for parent in target.ancestors().skip(1) {
            if parent == data || !parent.starts_with(data) {
                break;
            }
            layout_directory_exists(parent)?;
        }
        // Older builds can recreate legacy folders after an upgrade. Keep both copies
        // intact without requiring an exclusive lock on every subsequent launch.
        if layout_directory_exists(&target)? && !directory_is_empty(&target)? {
            warnings.push(format!(
                "正在使用 {}，旧目录 {} 已原样保留，未合并数据。",
                target.display(),
                source.display()
            ));
            continue;
        }
        pending.push((source, target));
    }
    if pending.is_empty() {
        return Ok(());
    }
    // Never move similarly named user folders in a new --user-data-dir.
    anyhow::ensure!(
        !is_cli_data_dir_override() || (database_dir().is_dir() && config_dir().is_dir()),
        "指定目录 {} 包含与旧版 Weft 同名的文件夹，但无法确认是 Weft 数据目录。请指定空目录或原有的完整数据目录。",
        data.display()
    );

    lock.unlock().context("无法释放数据目录共享锁")?;
    try_lock_data_dir(lock, true)?;
    // Renaming a whole directory keeps SQLite sidecars and workspace identities intact.
    for (source, target) in pending {
        let parent = target.parent().context("目标目录没有父目录")?;
        fs::create_dir_all(parent).with_context(|| format!("无法创建目录 {}", parent.display()))?;
        publish_migration_directory(&source, &target).with_context(|| {
            format!(
                "无法将 {} 移至 {}，请检查文件占用及目录权限后重试",
                source.display(),
                target.display()
            )
        })?;
    }
    lock.unlock().context("无法释放数据目录独占锁")?;
    try_lock_data_dir(lock, false)
}

/// Initializes the GUI's data directory before opening files. Keep the returned lock until exit.
pub fn initialize_app_data_dir(
    cli_override: Option<&str>,
) -> anyhow::Result<(fs::File, Option<String>)> {
    let bootstrap_path = bootstrap_config_file();
    let lock = open_data_dir_lock(&bootstrap_path)?;
    try_lock_data_dir(&lock, false)?;

    let mut warning = None;
    if let Some(directory) = cli_override {
        try_set_custom_data_dir(Path::new(directory))?;
        let _set = CLI_DATA_DIR_OVERRIDE.set(true);
    } else {
        loop {
            let config = read_bootstrap_config(&bootstrap_path)?;
            if config.pending_migration.is_none() {
                if let Some(directory) = config.custom_data_dir {
                    require_migration_source(&directory)?;
                    try_set_custom_data_dir(&directory)?;
                }
                break;
            }

            // Taking an exclusive lock proves no running instance is using the old directory.
            lock.unlock().context("无法释放数据目录共享锁")?;
            try_lock_data_dir(&lock, true)?;
            warning = apply_pending_data_dir_migration(
                &bootstrap_path,
                &default_config_dir(&default_data_dir()),
            )?;
            lock.unlock().context("无法释放数据目录独占锁")?;
            try_lock_data_dir(&lock, false)?;
        }
    }
    let mut warnings: Vec<_> = warning.into_iter().collect();
    upgrade_data_layout(&lock, &mut warnings)?;
    Ok((lock, (!warnings.is_empty()).then(|| warnings.join("\n"))))
}

/// Applies the persisted directory for CLI routing without running migration.
pub fn apply_persisted_data_dir_readonly() -> anyhow::Result<()> {
    let bootstrap_path = bootstrap_config_file();
    let lock = open_data_dir_lock(&bootstrap_path)?;
    try_lock_data_dir(&lock, false)?;
    if let Some(directory) = read_bootstrap_config(&bootstrap_path)?.custom_data_dir {
        require_migration_source(&directory)?;
        try_set_custom_data_dir(&directory)?;
    }
    Ok(())
}

fn require_migration_source(source: &Path) -> anyhow::Result<()> {
    let metadata = fs::metadata(source)
        .with_context(|| format!("无法访问源目录 {}", source.display()))?;
    anyhow::ensure!(metadata.is_dir(), "源路径不是目录：{}", source.display());
    Ok(())
}

fn publish_migration_directory(staged: &Path, target: &Path) -> anyhow::Result<()> {
    if ensure_empty_migration_target(target)? {
        fs::remove_dir(target)
            .with_context(|| format!("无法移除空目标目录 {}", target.display()))?;
    }
    fs::rename(staged, target)
        .with_context(|| format!("无法就地安装迁移后的目录 {}", target.display()))
}

fn transfer_migration_directories(
    migration: &PendingDataDirMigration,
    source_is_custom: bool,
    default_config: &Path,
    bootstrap_path: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let source = &migration.source_dir;
    let target = &migration.target_dir;
    anyhow::ensure!(
        normalize_for_comparison(source) == *source
            && validate_migration_target_with_source(source, target)? == *target,
        "源目录或目标目录已指向其他位置，请重新安排迁移"
    );

    // Moving the directory a config symlink points to would break the link on reset.
    if !source_is_custom || migration.reset_to_default {
        anyhow::ensure!(
            !fs::symlink_metadata(default_config).is_ok_and(|metadata| metadata.is_symlink()),
            "默认配置目录是符号链接，无法安全迁移：{}",
            default_config.display()
        );
    }
    let default_config = normalize_for_comparison(default_config);
    let source_config = if source_is_custom {
        source.join("config")
    } else {
        default_config.clone()
    };
    let target_config = if migration.reset_to_default {
        default_config
    } else {
        target.join("config")
    };
    let source_config_separate = source_config != source.join("config");
    let target_config_separate = target_config != target.join("config");
    let move_config_separately = source_config_separate || target_config_separate;
    for (separate, configuration) in [
        (source_config_separate, &source_config),
        (target_config_separate, &target_config),
    ] {
        if separate {
            anyhow::ensure!(
                !directories_overlap(configuration, source)
                    && !directories_overlap(configuration, target),
                "独立配置目录 {} 与源数据目录或目标数据目录重叠",
                configuration.display()
            );
        }
    }
    let bootstrap_path = normalize_for_comparison(bootstrap_path);
    anyhow::ensure!(
        ![source, target, &source_config, &target_config]
            .iter()
            .any(|directory| bootstrap_path.starts_with(directory)),
        "引导配置和数据目录锁必须位于迁移目录之外"
    );

    let target_parent = target.parent().context("目标数据目录没有父目录")?;
    let staging = tempfile::tempdir_in(target_parent)
        .with_context(|| format!("无法创建数据暂存目录：{}", target_parent.display()))?;
    let staged_data = staging.path().join("data");
    copy_dir_recursive(
        source,
        &staged_data,
        move_config_separately && !source_config_separate,
    )?;

    let mut sources = vec![source.clone()];
    let staged_config = if target_config_separate {
        anyhow::ensure!(
            !directories_overlap(&source_config, &target_config),
            "源配置目录与目标配置目录重叠"
        );
        ensure_empty_migration_target(&target_config)?;
        let parent = target_config.parent().context("目标配置目录没有父目录")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建配置目录的父目录 {}", parent.display()))?;
        let staging = tempfile::tempdir_in(parent)
            .with_context(|| format!("无法创建配置暂存目录：{}", parent.display()))?;
        copy_dir_recursive(&source_config, &staging.path().join("config"), false)?;
        Some(staging)
    } else {
        if source_config_separate {
            copy_dir_recursive(&source_config, &staged_data.join("config"), false)?;
        }
        None
    };
    if source_config_separate {
        sources.push(source_config);
    }

    publish_migration_directory(&staged_data, target)?;
    if let Some(staging) = staged_config {
        publish_migration_directory(&staging.path().join("config"), &target_config)?;
    }
    Ok(sources)
}

fn apply_pending_data_dir_migration(
    bootstrap_path: &Path,
    default_config: &Path,
) -> anyhow::Result<Option<String>> {
    let mut config = read_bootstrap_config(bootstrap_path)?;
    let Some(migration) = config.pending_migration.take() else {
        return Ok(None);
    };
    // An unplugged source can be retried without falling back to an empty directory.
    require_migration_source(&migration.source_dir)
        .context("未切换数据位置；源目录恢复后可重新启动以继续迁移")?;
    let sources = match transfer_migration_directories(
        &migration,
        config.custom_data_dir.is_some(),
        default_config,
        bootstrap_path,
    ) {
        Ok(sources) => sources,
        Err(error) => {
            write_bootstrap_config(bootstrap_path, &config)
                .with_context(|| format!("迁移失败（{error:#}），且无法清除待迁移记录"))?;
            return Err(error).context("迁移数据目录失败，未切换数据位置，原目录未清理");
        }
    };

    config.custom_data_dir = (!migration.reset_to_default).then_some(migration.target_dir);
    // A failed bootstrap write must leave the current directory usable on the next launch.
    write_bootstrap_config(bootstrap_path, &config)
        .context("无法保存新的数据位置，原目录未清理")?;

    let mut warnings = Vec::new();
    for source in sources {
        if let Err(error) = fs::remove_dir_all(&source) {
            warnings.push(format!("数据已迁移，但无法清理原目录 {}：{error}", source.display()));
        }
    }
    Ok((!warnings.is_empty()).then(|| warnings.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_bootstrap_config_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("Weft").join("data_dir.json");

        let empty = read_bootstrap_config(&bootstrap_path).unwrap();
        assert_eq!(empty, DataDirBootstrapConfig::default());

        let config = DataDirBootstrapConfig {
            custom_data_dir: Some(temp_dir.path().join("custom").join(".weft")),
            pending_migration: Some(PendingDataDirMigration {
                source_dir: temp_dir.path().join("old").join(".weft"),
                target_dir: temp_dir.path().join("custom").join(".weft"),
                reset_to_default: false,
            }),
        };
        write_bootstrap_config(&bootstrap_path, &config).unwrap();

        let loaded = read_bootstrap_config(&bootstrap_path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn test_validate_migration_target_rejects_invalid_targets() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("current").join(".weft");
        fs::create_dir_all(source_dir.join("config")).unwrap();

        // Same directory
        assert!(validate_migration_target_with_source(&source_dir, &source_dir).is_err());

        // Nested inside source
        let nested_inside = source_dir.join("sub").join(".weft");
        fs::create_dir_all(nested_inside.parent().unwrap()).unwrap();
        assert!(validate_migration_target_with_source(&source_dir, &nested_inside).is_err());

        // Parent of source
        assert!(
            validate_migration_target_with_source(&source_dir, source_dir.parent().unwrap())
                .is_err()
        );

        // Non-empty existing target
        let existing_parent = temp_dir.path().join("existing");
        let existing_target = existing_parent.join(".weft");
        fs::create_dir_all(&existing_target).unwrap();
        fs::write(existing_target.join("settings.json"), "{}").unwrap();
        assert!(validate_migration_target_with_source(&source_dir, &existing_target).is_err());

        // Empty existing target succeeds
        fs::remove_file(existing_target.join("settings.json")).unwrap();
        assert!(validate_migration_target_with_source(&source_dir, &existing_target).is_ok());

        // Valid fresh target under existing parent succeeds
        let fresh_parent = temp_dir.path().join("fresh");
        fs::create_dir_all(&fresh_parent).unwrap();
        let fresh_target = fresh_parent.join(".weft");
        assert!(validate_migration_target_with_source(&source_dir, &fresh_target).is_ok());
    }

    #[test]
    fn test_schedule_migrate_and_reset_flow() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("bootstrap").join("data_dir.json");
        let default_dir = temp_dir.path().join("home").join(".weft");
        let custom_parent = temp_dir.path().join("drive_d");
        fs::create_dir_all(&custom_parent).unwrap();
        let custom_dir = custom_parent.join(".weft");
        let default_config = default_dir.join("config");

        fs::create_dir_all(&default_config).unwrap();
        fs::create_dir_all(default_dir.join("db")).unwrap();
        fs::write(default_dir.join("config").join("settings.json"), "{\"theme\":\"dark\"}").unwrap();
        fs::write(default_dir.join("db").join("db.sqlite"), "sqlite-bytes").unwrap();
        fs::write(default_dir.join("weft-stable.sock"), "socket").unwrap();

        schedule_data_dir_migration_at(&bootstrap_path, &default_dir, custom_dir.clone(), false)
            .unwrap();

        assert_eq!(
            apply_pending_data_dir_migration(&bootstrap_path, &default_config).unwrap(),
            None
        );
        assert_eq!(
            read_bootstrap_config(&bootstrap_path).unwrap().custom_data_dir,
            Some(normalize_for_comparison(&custom_dir))
        );
        assert!(!default_dir.exists());
        assert_eq!(
            fs::read_to_string(custom_dir.join("config").join("settings.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
        assert_eq!(
            fs::read_to_string(custom_dir.join("db").join("db.sqlite")).unwrap(),
            "sqlite-bytes"
        );

        // Now schedule reset back to default
        schedule_data_dir_migration_at(&bootstrap_path, &custom_dir, default_dir.clone(), true)
            .unwrap();
        assert_eq!(
            apply_pending_data_dir_migration(&bootstrap_path, &default_config).unwrap(),
            None
        );
        assert_eq!(read_bootstrap_config(&bootstrap_path).unwrap().custom_data_dir, None);
        assert!(!custom_dir.exists());
        assert_eq!(
            fs::read_to_string(default_dir.join("config").join("settings.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
    }

    #[test]
    fn test_migration_rejects_a_target_filled_after_scheduling() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("data_dir.json");
        let source = temp_dir.path().join("source");
        let target = temp_dir.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("session.db"), "source data").unwrap();
        schedule_data_dir_migration_at(&bootstrap_path, &source, target.clone(), false).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("session.db"), "existing target data").unwrap();

        assert!(apply_pending_data_dir_migration(&bootstrap_path, &source.join("config")).is_err());
        assert_eq!(fs::read_to_string(target.join("session.db")).unwrap(), "existing target data");
        assert_eq!(fs::read_to_string(source.join("session.db")).unwrap(), "source data");
        assert_eq!(read_bootstrap_config(&bootstrap_path).unwrap().custom_data_dir, None);
    }

    #[test]
    fn test_migration_can_retry_when_the_source_returns() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("data_dir.json");
        let source = temp_dir.path().join("source");
        let target = temp_dir.path().join("target");
        let disconnected_source = temp_dir.path().join("disconnected");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("session.db"), "source data").unwrap();
        schedule_data_dir_migration_at(&bootstrap_path, &source, target.clone(), false).unwrap();
        fs::rename(&source, &disconnected_source).unwrap();

        assert!(apply_pending_data_dir_migration(&bootstrap_path, &source.join("config")).is_err());
        assert!(!target.exists());
        let config = read_bootstrap_config(&bootstrap_path).unwrap();
        assert!(config.pending_migration.is_some());
        assert_eq!(config.custom_data_dir, None);

        fs::rename(disconnected_source, &source).unwrap();
        apply_pending_data_dir_migration(&bootstrap_path, &source.join("config")).unwrap();
        assert_eq!(fs::read_to_string(target.join("session.db")).unwrap(), "source data");
    }

    #[test]
    fn test_migration_roundtrip_with_separate_default_config() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("data_dir.json");
        let default_data = temp_dir.path().join("default-data");
        let default_config = temp_dir.path().join("default-config");
        let custom_data = temp_dir.path().join("custom-data");
        fs::create_dir(&default_data).unwrap();
        fs::create_dir(&default_config).unwrap();
        fs::create_dir(&custom_data).unwrap();
        fs::write(default_data.join("session.db"), "user data").unwrap();
        fs::write(default_config.join("settings.json"), "user settings").unwrap();

        schedule_data_dir_migration_at(&bootstrap_path, &default_data, custom_data.clone(), false)
            .unwrap();
        assert_eq!(apply_pending_data_dir_migration(&bootstrap_path, &default_config).unwrap(), None);
        assert!(!default_config.exists());
        assert_eq!(
            fs::read_to_string(custom_data.join("config/settings.json")).unwrap(),
            "user settings"
        );

        schedule_data_dir_migration_at(&bootstrap_path, &custom_data, default_data.clone(), true)
            .unwrap();
        assert_eq!(apply_pending_data_dir_migration(&bootstrap_path, &default_config).unwrap(), None);
        assert!(!custom_data.exists());
        assert!(!default_data.join("config").exists());
        assert_eq!(fs::read_to_string(default_data.join("session.db")).unwrap(), "user data");
        assert_eq!(fs::read_to_string(default_config.join("settings.json")).unwrap(), "user settings");
    }

    #[test]
    fn test_migration_lock_excludes_running_instances() {
        let temp_dir = TempDir::new().unwrap();
        let bootstrap_path = temp_dir.path().join("data_dir.json");
        let running_instance = open_data_dir_lock(&bootstrap_path).unwrap();
        let migrator = open_data_dir_lock(&bootstrap_path).unwrap();
        try_lock_data_dir(&running_instance, false).unwrap();
        assert!(try_lock_data_dir(&migrator, true).is_err());

        drop(running_instance);
        try_lock_data_dir(&migrator, true).unwrap();
        let starting_instance = open_data_dir_lock(&bootstrap_path).unwrap();
        assert!(try_lock_data_dir(&starting_instance, false).is_err());
    }

    #[test]
    fn test_copy_dir_recursive_skips_socket_and_copies_nested_files() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("src_weft");
        let target_dir = temp_dir.path().join("dst_weft");
        fs::create_dir_all(source_dir.join("extensions").join("foo")).unwrap();
        fs::write(source_dir.join("extensions").join("foo").join("ext.toml"), "name = \"foo\"")
            .unwrap();
        fs::write(source_dir.join("weft-stable.sock"), "ignore").unwrap();

        copy_dir_recursive(&source_dir, &target_dir, false).unwrap();

        assert!(target_dir.join("extensions").join("foo").join("ext.toml").exists());
        assert!(!target_dir.join("weft-stable.sock").exists());
    }
}
