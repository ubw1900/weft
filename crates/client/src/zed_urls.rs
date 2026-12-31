//! URLs for documentation hosted on zed.dev.

use gpui::App;
use release_channel::ReleaseChannel;
use settings::Settings;

use crate::ClientSettings;

fn server_url(cx: &App) -> &str {
    &ClientSettings::get_global(cx).server_url
}

fn docs_url(cx: &App) -> String {
    let server_url = server_url(cx);
    match ReleaseChannel::try_global(cx).unwrap_or_default() {
        ReleaseChannel::Stable => format!("{server_url}/docs"),
        ReleaseChannel::Preview => format!("{server_url}/docs/preview"),
        ReleaseChannel::Dev | ReleaseChannel::Nightly => format!("{server_url}/docs/nightly"),
    }
}

pub fn ai_privacy_and_security(cx: &App) -> String {
    format!("{}/ai/privacy-and-security", docs_url(cx))
}

pub fn edit_prediction_docs(cx: &App) -> String {
    format!("{}/ai/edit-prediction", docs_url(cx))
}

pub fn skills_docs(cx: &App) -> String {
    format!("{}/ai/skills", docs_url(cx))
}

pub fn sandboxing_docs(section: Option<&str>, cx: &App) -> String {
    let base = release_channel::docs_url("ai/sandboxing", cx);
    match section {
        Some(section) => format!("{base}#{section}"),
        None => base,
    }
}

pub fn llm_provider_docs(cx: &App) -> String {
    format!("{}/ai/llm-providers", docs_url(cx))
}

pub fn acp_registry_blog(cx: &App) -> String {
    format!("{}/blog/acp-registry", server_url(cx))
}
