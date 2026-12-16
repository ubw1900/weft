use std::sync::Arc;

use collections::HashMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};
use util::serde::default_true;

#[with_fallible_options]
#[derive(Debug, PartialEq, Clone, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct ExtensionSettingsContent {
    /// The extensions that should be automatically installed by Weft.
    ///
    /// This is used to make functionality provided by extensions (e.g., language support)
    /// available out-of-the-box.
    ///
    /// Default: { "html": true }
    #[serde(default)]
    pub auto_install_extensions: HashMap<Arc<str>, bool>,
    #[serde(default)]
    pub auto_update_extensions: HashMap<Arc<str>, bool>,
    /// Whether to suggest installing extensions based on the files you open.
    ///
    /// Default: true
    #[serde(default = "default_true")]
    pub suggest_extensions: bool,
    /// Local editor extensions, keyed by extension ID. Project settings never grant access.
    #[serde(default)]
    pub editor_extensions: HashMap<Arc<str>, EditorExtensionSettings>,
    /// The capabilities granted to extensions.
    pub granted_extension_capabilities: Option<Vec<ExtensionCapabilityContent>>,
}

impl Default for ExtensionSettingsContent {
    fn default() -> Self {
        Self {
            auto_install_extensions: HashMap::default(),
            auto_update_extensions: HashMap::default(),
            suggest_extensions: true,
            granted_extension_capabilities: None,
            editor_extensions: HashMap::default(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct EditorExtensionSettings {
    pub port: Option<u16>,
    #[serde(default)]
    pub options: serde_json::Value,
    pub approved: Option<EditorExtensionGrant>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct EditorExtensionGrant {
    pub source: String,
    pub languages: Vec<String>,
    pub read_project_files: bool,
    pub port: Option<u16>,
}

/// A capability for an extension.
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensionCapabilityContent {
    #[serde(rename = "process:exec")]
    ProcessExec {
        /// The command to execute.
        command: String,
        /// The arguments to pass to the command. Use `*` for a single wildcard argument.
        /// If the last element is `**`, then any trailing arguments are allowed.
        args: Vec<String>,
    },
    DownloadFile {
        host: String,
        path: Vec<String>,
    },
    #[serde(rename = "npm:install")]
    NpmInstallPackage {
        package: String,
    },
}
