use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, bail, ensure};
use encoding_rs::{Encoding, UTF_8};
use futures::{AsyncReadExt as _, FutureExt as _};
use gpui::{App, AppContext as _, Task};
use html_to_markdown_rs::{
    ConversionOptions, HiddenContent, InlineDataMedia, PreprocessingOptions, PreprocessingPreset,
    TierStrategy, WarningKind, convert,
};
use html5ever::{parse_document, tendril::TendrilSink as _};
use http_client::{
    AsyncBody, HttpClient as _, HttpClientWithUrl, HttpRequestExt as _, RedirectPolicy, Request,
    Response, ResponseUrl, StatusCode,
};
use markup5ever_rcdom::{NodeData, RcDom};
use mime::Mime;
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use ui::SharedString;
use url::Url;
use util::markdown::{MarkdownEscaped, MarkdownInlineCode};
use util::{truncate_lines_to_byte_limit, truncate_to_byte_limit};

use crate::{AgentTool, ToolCallEventStream, ToolInput};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ALTERNATE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 50 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = 64 * 1024;
const DEFAULT_PREVIEW_LINES: u32 = 300;
const MIN_READER_CHARS: usize = 100;
const HTML_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const MARKDOWN_ACCEPT: &str = "text/markdown,text/plain;q=0.9,text/html;q=0.8";
const USER_AGENTS: &[&str] = &[
    "curl/8.0",
    "Mozilla/5.0 (compatible; TextBot/1.0)",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentKind {
    Html,
    Text,
    Json,
    Xml,
}

struct Page {
    url: Url,
    content_type: Option<Mime>,
    kind: ContentKind,
    content: String,
}

struct Document {
    url: Url,
    content_type: String,
    method: &'static str,
    content: String,
    notes: Vec<String>,
}

impl Document {
    fn from_page(page: Page, method: &'static str) -> Self {
        Self {
            url: page.url,
            content_type: page
                .content_type
                .map(|content_type| content_type.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            method,
            content: page.content,
            notes: Vec::new(),
        }
    }
}

/// Fetches a URL and returns readable Markdown, text, JSON, or XML.
/// HTML is cleaned locally, preserving links, tables, code, and reachable hidden content.
/// Results default to a 300-line, 64 KiB preview; use start_line/end_line to read further.
/// Subsequent calls fetch the URL again, so live pages may have changed.
/// Set raw to return decoded response text without extraction or formatting.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FetchToolInput {
    /// The HTTP(S) URL to fetch.
    url: String,
    /// Return decoded response text instead of extracted content. Defaults to false.
    #[serde(default)]
    raw: bool,
    /// First line to return, 1-based. Defaults to 1.
    start_line: Option<u32>,
    /// Last line to return, inclusive. Defaults to 300 lines from start_line.
    end_line: Option<u32>,
}

#[derive(Deserialize)]
struct TavilyExtractResponse {
    results: Vec<TavilyExtractResult>,
    failed_results: Vec<TavilyExtractFailure>,
}

#[derive(Deserialize)]
struct TavilyExtractResult {
    raw_content: String,
}

#[derive(Deserialize)]
struct TavilyExtractFailure {
    error: String,
}

pub struct FetchTool {
    http_client: Arc<HttpClientWithUrl>,
}

impl FetchTool {
    pub fn new(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self { http_client }
    }

    async fn fetch(
        http_client: Arc<HttpClientWithUrl>,
        input: &FetchToolInput,
        tavily_api_key: Option<&str>,
    ) -> Result<String> {
        let normalized = if input.url.contains("://") {
            Cow::Borrowed(input.url.as_str())
        } else {
            Cow::Owned(format!("https://{}", input.url))
        };
        let url = Url::parse(&normalized).context("invalid fetch URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "fetch requires an HTTP(S) URL"
        );
        let start_line = input.start_line.unwrap_or(1);
        ensure!(start_line > 0, "start_line must be at least 1");
        if let Some(end_line) = input.end_line {
            ensure!(
                end_line >= start_line,
                "end_line must not precede start_line"
            );
        }

        if !input.raw
            && let Some(api_key) = tavily_api_key
        {
            match Self::extract_tavily(&http_client, &url, api_key).await {
                Ok(content) => {
                    return preview(
                        Document {
                            url,
                            content_type: "text/markdown".to_string(),
                            method: "tavily",
                            content,
                            notes: Vec::new(),
                        },
                        input,
                    );
                }
                Err(error) => {
                    log::warn!("Tavily extraction failed, falling back to direct fetch: {error:#}");
                }
            }
        }

        let page = load_page(&http_client, &url, HTML_ACCEPT, REQUEST_TIMEOUT).await?;
        if input.raw {
            return preview(Document::from_page(page, "raw"), input);
        }

        let document = match page.kind {
            ContentKind::Html => render_html(&http_client, page).await?,
            ContentKind::Json => {
                let json: serde_json::Value =
                    serde_json::from_str(&page.content).context("invalid JSON response")?;
                let content = format!("```json\n{}\n```", serde_json::to_string_pretty(&json)?);
                let mut document = Document::from_page(page, "json");
                document.content = content;
                document
            }
            ContentKind::Xml => {
                let content = format!("```xml\n{}\n```", page.content.trim());
                let mut document = Document::from_page(page, "xml");
                document.content = content;
                document
            }
            ContentKind::Text => Document::from_page(page, "text"),
        };
        preview(document, input)
    }

    async fn extract_tavily(
        http_client: &HttpClientWithUrl,
        url: &Url,
        api_key: &str,
    ) -> Result<String> {
        let body = serde_json::json!({
            "urls": url.as_str(),
            "extract_depth": "basic",
            "format": "markdown",
        });
        let request = Request::post("https://api.tavily.com/extract")
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(10))
            .body(AsyncBody::from(body.to_string()))?;
        let mut response = http_client.send(request).await?;
        let status = response.status();
        ensure!(
            status == StatusCode::OK,
            "Tavily extraction returned status {}",
            status.as_u16()
        );
        let body = read_response_body(&mut response).await?;
        let response: TavilyExtractResponse = serde_json::from_slice(&body)?;
        if let Some(result) = response.results.into_iter().next()
            && !result.raw_content.trim().is_empty()
        {
            ensure!(
                !is_javascript_gated(&result.raw_content),
                "Tavily returned a JavaScript gate instead of page content"
            );
            return Ok(result.raw_content);
        }
        if let Some(failure) = response.failed_results.into_iter().next() {
            bail!("Tavily extraction failed: {}", failure.error);
        }
        bail!("Tavily extraction returned no textual content");
    }
}

async fn read_response_body(response: &mut Response<AsyncBody>) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    response
        .body_mut()
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .await
        .context("error reading response body")?;
    ensure!(
        body.len() <= MAX_RESPONSE_BYTES,
        "response exceeds the 50 MiB download limit"
    );
    Ok(body)
}

async fn load_page(
    http_client: &HttpClientWithUrl,
    url: &Url,
    accept: &str,
    timeout: Duration,
) -> Result<Page> {
    for (index, user_agent) in USER_AGENTS.iter().enumerate() {
        let request = Request::get(url.as_str())
            .header("User-Agent", *user_agent)
            .header("Accept", accept)
            .header("Accept-Language", "en-US,en;q=0.5")
            // Some Markdown-for-Agents responses are corrupted when compression is negotiated.
            .header("Accept-Encoding", "identity")
            .follow_redirects(RedirectPolicy::FollowAll)
            .timeout(timeout)
            .body(AsyncBody::default())?;
        let last_attempt = index + 1 == USER_AGENTS.len();
        let mut response = match http_client.send(request).await {
            Ok(response) => response,
            Err(error) if !last_attempt => {
                log::warn!("Page request failed, retrying with another user agent: {error:#}");
                continue;
            }
            Err(error) => return Err(error.context("failed to fetch page")),
        };
        let status = response.status();
        if !last_attempt && matches!(status.as_u16(), 403 | 429 | 503 | 999) {
            continue;
        }
        ensure!(
            status.is_success(),
            "failed to fetch URL (HTTP {})",
            status.as_u16()
        );
        let final_url = response
            .extensions()
            .get::<ResponseUrl>()
            .map(|url| url.0.clone())
            .unwrap_or_else(|| url.clone());
        let content_type = response
            .headers()
            .get("content-type")
            .map(|value| -> Result<Mime> {
                value
                    .to_str()?
                    .parse()
                    .context("invalid Content-Type header")
            })
            .transpose()?;
        if let Some(content_type) = &content_type {
            ensure!(
                content_type.type_() == mime::TEXT
                    || matches!(content_type.subtype().as_str(), "json" | "xml")
                    || content_type.suffix() == Some(mime::JSON)
                    || content_type.suffix() == Some(mime::XML),
                "unsupported response type {content_type}; fetch reads textual content, not binary documents or images"
            );
        }
        let bytes = read_response_body(&mut response).await?;
        let content = decode_body(&bytes, content_type.as_ref())?;
        let kind = content_kind(content_type.as_ref(), &content);
        return Ok(Page {
            url: final_url,
            content_type,
            kind,
            content,
        });
    }
    bail!("no page request was attempted")
}

fn decode_body(bytes: &[u8], content_type: Option<&Mime>) -> Result<String> {
    let mut encoding = content_type
        .and_then(|content_type| content_type.get_param(mime::CHARSET))
        .and_then(|charset| Encoding::for_label(charset.as_str().as_bytes()));
    if encoding.is_none()
        && content_type
            .is_none_or(|content_type| matches!(content_type.subtype().as_str(), "html" | "xhtml"))
    {
        let prefix = String::from_utf8_lossy(bytes.get(..2048).unwrap_or(bytes));
        let charset = Regex::new(r#"(?i)<meta\b[^>]*\bcharset\s*=\s*["']?([a-z0-9_-]+)"#)?;
        encoding = charset
            .captures(&prefix)
            .and_then(|captures| captures.get(1))
            .and_then(|label| Encoding::for_label(label.as_str().as_bytes()));
    }
    let (content, _, _) = encoding.unwrap_or(UTF_8).decode(bytes);
    Ok(content.into_owned())
}

fn looks_like_html(content: &str) -> bool {
    let prefix = content.trim_start();
    ["<!doctype html", "<html", "<head", "<body"]
        .iter()
        .any(|tag| {
            prefix
                .get(..tag.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(tag))
        })
}

fn content_kind(content_type: Option<&Mime>, content: &str) -> ContentKind {
    if let Some(content_type) = content_type {
        let subtype = content_type.subtype();
        let suffix = content_type.suffix();
        if subtype == mime::JSON || suffix == Some(mime::JSON) {
            return ContentKind::Json;
        }
        if matches!(subtype.as_str(), "html" | "xhtml") {
            return ContentKind::Html;
        }
        if subtype == mime::XML || suffix == Some(mime::XML) {
            return ContentKind::Xml;
        }
    }
    if looks_like_html(content) {
        ContentKind::Html
    } else {
        ContentKind::Text
    }
}

async fn render_html(http_client: &HttpClientWithUrl, page: Page) -> Result<Document> {
    let mut notes = Vec::new();
    if let Some(alternate) = markdown_alternate(&page.content, &page.url)
        && let Some(document) =
            try_text_page(http_client, &alternate, "alternate-markdown", &mut notes).await
    {
        return Ok(document);
    }
    if let Some(document) =
        try_text_page(http_client, &page.url, "content-negotiation", &mut notes).await
    {
        return Ok(document);
    }

    let options = ConversionOptions {
        base_url: Some(page.url.to_string()),
        hidden_content: HiddenContent::Reachable,
        inline_data_media: InlineDataMedia::AltTextOnly,
        preprocessing: PreprocessingOptions {
            enabled: true,
            preset: PreprocessingPreset::Aggressive,
            remove_navigation: true,
            remove_forms: true,
        },
        tier_strategy: TierStrategy::Tier2,
        ..Default::default()
    };
    let rendered =
        convert(&page.content, Some(options)).context("failed to convert HTML to Markdown");
    let mut document = match rendered {
        Ok(result) => {
            let content = result.content.unwrap_or_default();
            for warning in result.warnings {
                if warning.kind == WarningKind::DepthLimitExceeded {
                    notes.push(format!(
                        "HTML conversion is incomplete: {}",
                        warning.message
                    ));
                }
            }
            let mut document = Document::from_page(page, "native");
            document.content = content;
            document
        }
        Err(error) => {
            notes.push(format!(
                "HTML conversion failed; returning source HTML: {error:#}"
            ));
            Document::from_page(page, "raw-html")
        }
    };
    if document.method == "raw-html"
        || document.content.trim().chars().count() <= MIN_READER_CHARS
        || is_javascript_gated(&document.content)
    {
        for candidate in llm_endpoint_candidates(&document.url) {
            if let Some(mut fallback) =
                try_text_page(http_client, &candidate, "llms.txt", &mut notes).await
            {
                fallback.notes.push(format!(
                    "This is an LLM index for {}, not the requested page body",
                    document.url
                ));
                return Ok(fallback);
            }
        }
    }
    if is_javascript_gated(&document.content) {
        notes.push(
            "Page appears to require JavaScript; this fetch does not execute page scripts"
                .to_string(),
        );
    }
    document.notes = notes;
    Ok(document)
}

async fn try_text_page(
    http_client: &HttpClientWithUrl,
    url: &Url,
    method: &'static str,
    notes: &mut Vec<String>,
) -> Option<Document> {
    match load_page(http_client, url, MARKDOWN_ACCEPT, ALTERNATE_TIMEOUT).await {
        Ok(page)
            if page.kind == ContentKind::Text
                && page.content.trim().chars().count() > MIN_READER_CHARS
                && !is_javascript_gated(&page.content) =>
        {
            let mut document = Document::from_page(page, method);
            document.notes = notes.clone();
            Some(document)
        }
        Ok(_) => None,
        Err(error) => {
            log::warn!("Optional {method} fetch failed: {error:#}");
            notes.push(format!("{method} unavailable: {error:#}"));
            None
        }
    }
}

fn markdown_alternate(html: &str, url: &Url) -> Option<Url> {
    let prefix = truncate_to_byte_limit(html, 256 * 1024);
    let dom = parse_document(RcDom::default(), Default::default()).one(prefix);
    let mut pending = vec![dom.document];
    let mut base_url = None;
    let mut alternate = None;
    while let Some(node) = pending.pop() {
        if let NodeData::Element { name, attrs, .. } = &node.data {
            if matches!(name.local.as_ref(), "body" | "script" | "style") {
                continue;
            }
            let attrs = attrs.borrow();
            let attribute = |name: &str| {
                attrs
                    .iter()
                    .find(|attribute| attribute.name.local.as_ref() == name)
                    .map(|attribute| attribute.value.to_string())
            };
            if name.local.as_ref() == "base" && base_url.is_none() {
                base_url = attribute("href").and_then(|href| url.join(&href).ok());
            }
            if name.local.as_ref() == "link"
                && alternate.is_none()
                && attribute("rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|value| value.eq_ignore_ascii_case("alternate"))
                })
                && attribute("type").is_some_and(|kind| {
                    matches!(
                        kind.to_ascii_lowercase().as_str(),
                        "text/markdown" | "text/x-markdown"
                    )
                })
            {
                alternate = attribute("href");
            }
        }
        pending.extend(node.children.borrow().iter().rev().cloned());
    }
    let alternate = base_url.as_ref().unwrap_or(url).join(&alternate?).ok()?;
    matches!(alternate.scheme(), "http" | "https").then_some(alternate)
}

fn llm_endpoint_candidates(url: &Url) -> Vec<Url> {
    let mut candidates = Vec::new();
    let mut add = |path: &str| {
        let mut candidate = url.clone();
        candidate.set_path(path);
        candidate.set_query(None);
        candidate.set_fragment(None);
        candidates.push(candidate);
    };
    if url.path() == "/" {
        for path in ["/.well-known/llms.txt", "/llms.txt", "/llms.md"] {
            add(path);
        }
    } else {
        let segments: Vec<_> = url.path().trim_matches('/').split('/').collect();
        let depth = if url.path().ends_with('/') {
            segments.len()
        } else {
            segments.len().saturating_sub(1).max(1)
        };
        for depth in (1..=depth).rev() {
            let scope = segments
                .iter()
                .take(depth)
                .copied()
                .collect::<Vec<_>>()
                .join("/");
            add(&format!("/{scope}/llms.txt"));
            add(&format!("/{scope}/llms.md"));
        }
    }
    candidates
}

fn is_javascript_gated(content: &str) -> bool {
    if content.len() >= 1024 {
        return false;
    }
    let content = content.to_ascii_lowercase();
    [
        "enable javascript",
        "javascript required",
        "turn on javascript",
        "browser not supported",
    ]
    .iter()
    .any(|marker| content.contains(marker))
}

fn preview(mut document: Document, input: &FetchToolInput) -> Result<String> {
    ensure!(
        !document.content.trim().is_empty(),
        "no textual content found"
    );
    let start = input.start_line.unwrap_or(1);
    let end = input
        .end_line
        .unwrap_or_else(|| start.saturating_add(DEFAULT_PREVIEW_LINES - 1));
    let total_lines = document.content.split_inclusive('\n').count();
    ensure!(
        start as usize <= total_lines,
        "start_line {start} exceeds the document's {total_lines} lines"
    );
    let selected = document
        .content
        .split_inclusive('\n')
        .skip((start - 1) as usize)
        .take((end - start) as usize + 1)
        .collect::<String>();
    let content = truncate_lines_to_byte_limit(&selected, MAX_PREVIEW_BYTES);
    let shown_lines = content.split_inclusive('\n').count();
    let last_line = start as usize + shown_lines.saturating_sub(1);
    let partial_line = content.len() < selected.len() && !content.ends_with('\n');
    if partial_line {
        document.notes.push(
            "A single line exceeded the 64 KiB preview limit and was cut at a UTF-8 boundary"
                .to_string(),
        );
    }
    if last_line < total_lines {
        document.notes.push(format!(
            "Content preview truncated; fetch the same URL with start_line: {}{} to continue",
            last_line + 1,
            if input.raw { ", raw: true" } else { "" }
        ));
    }
    let mut output = if input.raw {
        content.to_string()
    } else {
        format!(
            "URL: {}\nContent-Type: {}\nMethod: {}\nLines: {start}-{last_line} of {total_lines}\n\n---\n\n{content}",
            document.url, document.content_type, document.method
        )
    };
    for note in document.notes {
        output.push_str(&format!("\n\nNote: {note}"));
    }
    Ok(output)
}

impl AgentTool for FetchTool {
    type Input = FetchToolInput;
    type Output = String;

    const NAME: &'static str = "fetch";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Fetch
    }

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("Fetch {}", MarkdownEscaped(&input.url)).into(),
            Err(_) => "Fetch URL".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let http_client = self.http_client.clone();
        let tavily_api_key = AgentSettings::get_global(cx).tavily_api_key.clone();
        cx.spawn(async move |cx| {
            let input: FetchToolInput = input.recv().await.map_err(|error| error.to_string())?;
            let authorize = cx.update(|cx| {
                let context =
                    crate::ToolPermissionContext::new(Self::NAME, vec![input.url.clone()]);
                event_stream.authorize(
                    format!("Fetch {}", MarkdownInlineCode(&input.url)),
                    context,
                    cx,
                )
            });
            futures::select! {
                result = authorize.fuse() => result.map_err(|error| error.to_string())?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err("Fetch cancelled by user".to_string());
                }
            };

            let timeout_task = cx.background_executor().timer(FETCH_TIMEOUT);
            let fetch_task = cx.background_spawn({
                let http_client = http_client.clone();
                async move { Self::fetch(http_client, &input, tavily_api_key.as_deref()).await }
            });
            futures::select! {
                result = fetch_task.fuse() => result.map_err(|error| format!("{error:#}")),
                _ = timeout_task.fuse() => {
                    Err("Fetch timed out after 60 seconds".to_string())
                }
                _ = event_stream.cancelled_by_user().fuse() => {
                    Err("Fetch cancelled by user".to_string())
                }
            }
        })
    }
}
