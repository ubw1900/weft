use anyhow::Result;
use serde_json::Value;

use crate::migrations::migrate_settings;

/// Font family and size settings that now follow the UI or buffer font.
const REMOVED_KEYS: &[&str] = &[

    "agent_buffer_font_family",
    "agent_buffer_font_size",
    "mermaid_font_family",
];
const REMOVED_MARKDOWN_PREVIEW_KEYS: &[&str] = &["font_family", "code_font_family"];

pub fn remove_inherited_font_settings(value: &mut Value) -> Result<()> {
    migrate_settings(value, &mut migrate_one)
}

fn migrate_one(object: &mut serde_json::Map<String, Value>) -> Result<()> {
    for key in REMOVED_KEYS {
        object.remove(*key);
    }
    if let Some(Value::Object(markdown_preview)) = object.get_mut("markdown_preview") {
        for key in REMOVED_MARKDOWN_PREVIEW_KEYS {
            markdown_preview.remove(*key);
        }
    }
    Ok(())
}
