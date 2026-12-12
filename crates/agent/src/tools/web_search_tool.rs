use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, bail};
use async_compression::futures::bufread::GzipDecoder;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::{AsyncReadExt as _, FutureExt as _, future::join_all};
use gpui::{App, AppContext as _, Task};
use html5ever::{Attribute, parse_document, tendril::TendrilSink as _};
use http_client::{
    AsyncBody, HttpClient as _, HttpClientWithUrl, HttpRequestExt as _, RedirectPolicy, Request,
    StatusCode,
};
use language_model::LanguageModelToolResultContent;
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use settings::Settings as _;
use ui::SharedString;
use url::Url;
use util::markdown::{MarkdownEscaped, MarkdownInlineCode};

use crate::{AgentTool, ToolCallEventStream, ToolInput};

/// 部分搜索引擎会对非浏览器标识返回验证页或精简页面。
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 倒数排名融合(RRF)的平滑常数。
const RRF_K: f64 = 60.0;
const MAX_RESULTS_PER_ENGINE: usize = 10;
const MAX_RESULTS: usize = 10;
/// 免费源的摘要上限;Tavily 的结果不经过截断。
const MAX_SNIPPET_CHARS: usize = 300;

const TAVILY_URL: &str = "https://api.tavily.com/search";

struct SearchEngine {
    name: &'static str,
    /// `{query}` 会被替换为 URL 编码后的查询词。
    url: &'static str,
    format: ResponseFormat,
}

enum ResponseFormat {
    /// CSS 选择器:结果块,以及结果块内的标题、链接、摘要。
    Html {
        result: &'static str,
        title: &'static str,
        link: &'static str,
        snippet: &'static str,
    },
    /// JSON Pointer:结果数组,以及每项内的标题、链接、摘要。
    /// `link_template` 中的 `{value}` 会被替换为链接字段的值。
    Json {
        items: &'static str,
        title: &'static str,
        link: &'static str,
        snippet: &'static str,
        link_template: Option<&'static str>,
    },
}

const fn html(
    name: &'static str,
    url: &'static str,
    result: &'static str,
    title: &'static str,
    link: &'static str,
    snippet: &'static str,
) -> SearchEngine {
    SearchEngine {
        name,
        url,
        format: ResponseFormat::Html {
            result,
            title,
            link,
            snippet,
        },
    }
}

const fn json(
    name: &'static str,
    url: &'static str,
    items: &'static str,
    title: &'static str,
    link: &'static str,
    snippet: &'static str,
    link_template: Option<&'static str>,
) -> SearchEngine {
    SearchEngine {
        name,
        url,
        format: ResponseFormat::Json {
            items,
            title,
            link,
            snippet,
            link_template,
        },
    }
}

const ENGINES: &[SearchEngine] = &[
    html(
        "bing",
        "https://www.bing.com/search?q={query}&count=10",
        "li.b_algo",
        "h2",
        "h2 a",
        ".b_caption p",
    ),
    json(
        "wikipedia",
        "https://en.wikipedia.org/w/api.php?action=query&list=search&srsearch={query}&srlimit=10&format=json",
        "/query/search",
        "/title",
        "/pageid",
        "/snippet",
        Some("https://en.wikipedia.org/?curid={value}"),
    ),
    html(
        "github",
        "https://github.com/search?q={query}&type=repositories",
        "[data-testid='results-list'] > div",
        "h3",
        "h3 a",
        "p",
    ),
    json(
        "stackoverflow",
        "https://api.stackexchange.com/2.3/search/advanced?site=stackoverflow&q={query}&pagesize=10&filter=withbody",
        "/items",
        "/title",
        "/link",
        "/body",
        None,
    ),
    json(
        "crates_io",
        "https://crates.io/api/v1/crates?q={query}&per_page=10",
        "/crates",
        "/name",
        "/id",
        "/description",
        Some("https://crates.io/crates/{value}"),
    ),
    json(
        "npm",
        "https://registry.npmjs.org/-/v1/search?text={query}&size=10",
        "/objects",
        "/package/name",
        "/package/links/npm",
        "/package/description",
        None,
    ),
    html(
        "arxiv",
        "https://arxiv.org/search/?query={query}&searchtype=all",
        "li.arxiv-result",
        "p.title",
        "p.list-title a",
        "span.abstract-full",
    ),
];

/// Searches the web; returns up to 10 results with title, URL and snippet.
/// - Use for docs, changelogs, errors and facts not in the project or newer than your training data. For project code use `grep`; for a known URL use `fetch`.
/// - Query with short English keywords and exact names, versions or error text, e.g. `tokio spawn_blocking panic`.
/// - Don't guess dates or versions; search `<library> changelog` for the latest.
/// - Snippets are partial: `fetch` the best URLs before relying on details.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebSearchToolInput {
    /// A short keyword query, not a full sentence.
    query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchToolOutput {
    Results { results: Vec<WebSearchResult> },
    Error { error: String },
}

impl From<WebSearchToolOutput> for LanguageModelToolResultContent {
    fn from(value: WebSearchToolOutput) -> Self {
        match value {
            WebSearchToolOutput::Results { results } => results
                .iter()
                .enumerate()
                .map(|(index, result)| {
                    let mut entry = format!("{}. {}\nURL: {}", index + 1, result.title, result.url);
                    if !result.snippet.is_empty() {
                        entry.push('\n');
                        entry.push_str(&result.snippet);
                    }
                    entry
                })
                .collect::<Vec<_>>()
                .join("\n\n")
                .into(),
            WebSearchToolOutput::Error { error } => error.into(),
        }
    }
}

pub struct WebSearchTool {
    http_client: Arc<HttpClientWithUrl>,
}

impl WebSearchTool {
    pub fn new(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self { http_client }
    }

    /// 配置了 Tavily 时先查询 Tavily,有结果就直接返回;
    /// 未配置、请求失败或没有结果时,才并发查询所有免费源。
    /// 单个免费源失败不影响整体,全部失败才报错。
    async fn search(
        http_client: Arc<HttpClientWithUrl>,
        query: &str,
        tavily_api_key: Option<&str>,
    ) -> Result<Vec<WebSearchResult>> {
        let mut failures = Vec::new();
        if let Some(api_key) = tavily_api_key {
            match search_tavily(&http_client, api_key, query).await {
                Ok(results) if !results.is_empty() => return Ok(results),
                Ok(_) => failures.push("tavily: no results".to_string()),
                Err(error) => {
                    log::warn!("Tavily search failed, falling back to free sources: {error:#}");
                    failures.push(format!("tavily: {error:#}"));
                }
            }
        }

        let responses = join_all(
            ENGINES
                .iter()
                .map(|engine| search_engine(&http_client, engine, query)),
        )
        .await;
        let mut merged = HashMap::new();
        for (engine, response) in ENGINES.iter().zip(responses) {
            match response {
                Ok(results) if !results.is_empty() => merge(&mut merged, engine.name, results),
                Ok(_) => failures.push(format!("{}: no results", engine.name)),
                Err(error) => {
                    log::warn!("web search engine {} failed: {error:#}", engine.name);
                    failures.push(format!("{}: {error:#}", engine.name));
                }
            }
        }
        if merged.is_empty() {
            bail!("All search engines failed:\n{}", failures.join("\n"));
        }

        let mut ranked = merged.into_values().collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.result.url.cmp(&right.result.url))
        });
        Ok(ranked
            .into_iter()
            .take(MAX_RESULTS)
            .map(|ranked| ranked.result)
            .collect())
    }
}

async fn search_engine(
    http_client: &HttpClientWithUrl,
    engine: &SearchEngine,
    query: &str,
) -> Result<Vec<WebSearchResult>> {
    let encoded_query = url::form_urlencoded::byte_serialize(query.as_bytes()).collect::<String>();
    let url = Url::parse(&engine.url.replace("{query}", &encoded_query))?;
    let accept = match engine.format {
        ResponseFormat::Html { .. } => "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
        ResponseFormat::Json { .. } => "application/json",
    };
    let request = Request::get(url.as_str())
        .header("User-Agent", USER_AGENT)
        .header("Accept", accept)
        .timeout(REQUEST_TIMEOUT)
        .follow_redirects(RedirectPolicy::FollowAll)
        .body(AsyncBody::default())?;
    let body = send(http_client, request).await?;

    match engine.format {
        ResponseFormat::Html {
            result,
            title,
            link,
            snippet,
        } => Ok(parse_html_results(&body, &url, result, title, link, snippet)),
        ResponseFormat::Json {
            items,
            title,
            link,
            snippet,
            link_template,
        } => parse_json_results(&body, &url, items, title, link, snippet, link_template),
    }
}

#[derive(Deserialize)]
struct TavilyResponse {
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    title: String,
    url: String,
    #[serde(default)]
    content: String,
}

/// 调用 Tavily Search API,结果原样返回。`content` 是网页中与查询最相关的片段,
/// 长度由 Tavily 按 `chunks_per_source` 控制(每段约 500 字符)。
async fn search_tavily(
    http_client: &HttpClientWithUrl,
    api_key: &str,
    query: &str,
) -> Result<Vec<WebSearchResult>> {
    let body = serde_json::json!({
        "query": query,
        "search_depth": "basic",
        "max_results": MAX_RESULTS,
        "chunks_per_source": 1,
    });
    let request = Request::post(TAVILY_URL)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .timeout(REQUEST_TIMEOUT)
        .body(AsyncBody::from(body.to_string()))?;
    let response: TavilyResponse = serde_json::from_slice(&send(http_client, request).await?)?;
    Ok(response
        .results
        .into_iter()
        .map(|result| WebSearchResult {
            title: result.title,
            url: result.url,
            snippet: result.content,
        })
        .collect())
}

/// 发送请求并读取响应体。
async fn send(http_client: &HttpClientWithUrl, request: Request<AsyncBody>) -> Result<Vec<u8>> {
    let mut response = http_client.send(request).await?;

    // 触发反爬时常见 202 或 429 加验证页面,只有 200 才是真正的结果页。
    // Tavily 用 401 表示 Key 无效,432/433 表示额度用尽。
    let status = response.status();
    if status != StatusCode::OK {
        bail!("status {}", status.as_u16());
    }
    // Stack Exchange API 总是返回 gzip 压缩内容,而 HTTP 客户端未启用自动解压。
    let gzipped = response
        .headers()
        .get("content-encoding")
        .is_some_and(|encoding| encoding.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .context("error reading response body")?;
    if gzipped {
        let mut decoded = Vec::new();
        GzipDecoder::new(body.as_slice())
            .read_to_end(&mut decoded)
            .await
            .context("error decoding gzip body")?;
        body = decoded;
    }
    Ok(body)
}

fn parse_html_results(
    body: &[u8],
    base: &Url,
    result: &'static str,
    title: &'static str,
    link: &'static str,
    snippet: &'static str,
) -> Vec<WebSearchResult> {
    let (result, title, link, snippet) = (
        Selector::parse(result),
        Selector::parse(title),
        Selector::parse(link),
        Selector::parse(snippet),
    );
    select(&parse_html(body), &result)
        .iter()
        .filter_map(|item| {
            let title = select_first(item, &title).map(|title| text(&title))?;
            let href = select_first(item, &link).and_then(|link| attr(&link, "href"))?;
            let snippet = select_first(item, &snippet)
                .map(|snippet| text(&snippet))
                .unwrap_or_default();
            search_result(base, title, &href, snippet)
        })
        .take(MAX_RESULTS_PER_ENGINE)
        .collect()
}

fn parse_json_results(
    body: &[u8],
    base: &Url,
    items: &'static str,
    title: &'static str,
    link: &'static str,
    snippet: &'static str,
    link_template: Option<&'static str>,
) -> Result<Vec<WebSearchResult>> {
    let body: Value = serde_json::from_slice(body)?;
    let items = body
        .pointer(items)
        .and_then(Value::as_array)
        .with_context(|| format!("missing result array {items}"))?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let title = plain_text(&json_text(item.pointer(title)?));
            let mut href = json_text(item.pointer(link)?);
            if let Some(template) = link_template {
                let value = url::form_urlencoded::byte_serialize(href.as_bytes()).collect::<String>();
                href = template.replace("{value}", &value);
            }
            let snippet = item
                .pointer(snippet)
                .map(|snippet| plain_text(&json_text(snippet)))
                .unwrap_or_default();
            search_result(base, title, &href, snippet)
        })
        .take(MAX_RESULTS_PER_ENGINE)
        .collect())
}

struct RankedResult {
    result: WebSearchResult,
    score: f64,
    engines: Vec<&'static str>,
}

/// 按 URL 去重,用倒数排名融合累加分数:被越多引擎排在越前面的结果得分越高。
/// 同一引擎重复列出同一 URL 只计一次,摘要保留最长的一条。
fn merge(
    merged: &mut HashMap<String, RankedResult>,
    engine: &'static str,
    results: Vec<WebSearchResult>,
) {
    for (rank, result) in results.into_iter().enumerate() {
        let score = 1.0 / (RRF_K + rank as f64 + 1.0);
        match merged.entry(result.url.clone()) {
            Entry::Occupied(mut entry) => {
                let existing = entry.get_mut();
                if !existing.engines.contains(&engine) {
                    existing.score += score;
                    existing.engines.push(engine);
                }
                if result.snippet.len() > existing.result.snippet.len() {
                    existing.result.snippet = result.snippet;
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(RankedResult {
                    result,
                    score,
                    engines: vec![engine],
                });
            }
        }
    }
}

fn search_result(
    base: &Url,
    title: String,
    href: &str,
    snippet: String,
) -> Option<WebSearchResult> {
    if title.is_empty() {
        return None;
    }
    Some(WebSearchResult {
        title,
        url: result_url(base, href)?,
        snippet: snippet.chars().take(MAX_SNIPPET_CHARS).collect(),
    })
}

/// 解析为绝对地址并还原跳转链接,去掉锚点和末尾斜杠作为去重键。
fn result_url(base: &Url, href: &str) -> Option<String> {
    let mut url = unwrap_redirect(base.join(href).ok()?)?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // 指回搜索页本身的链接(相关搜索、翻页等)不是结果。
    if url.host_str() == base.host_str() && url.path() == base.path() {
        return None;
    }
    url.set_fragment(None);
    Some(String::from(url).trim_end_matches('/').to_string())
}

/// 还原 Bing 包装过的结果链接:`https://www.bing.com/ck/a?...&u=a1<base64url>`。
fn unwrap_redirect(url: Url) -> Option<Url> {
    let is_bing_redirect =
        url.host_str().is_some_and(|host| host.ends_with("bing.com")) && url.path() == "/ck/a";
    if !is_bing_redirect {
        return Some(url);
    }
    let (_, encoded) = url.query_pairs().find(|(name, _)| name == "u")?;
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded.strip_prefix("a1")?.trim_end_matches('='))
        .ok()?;
    Url::parse(&String::from_utf8(decoded).ok()?).ok()
}

/// CSS 选择器的最小子集:`tag`、`.class`、`[attr='value']` 组成的复合选择器,
/// 以空格(后代)或 ` > `(子元素)连接。
struct Selector {
    compounds: Vec<Compound>,
    /// `combinators[i]` 连接 `compounds[i]` 和 `compounds[i + 1]`。
    combinators: Vec<Combinator>,
}

#[derive(Clone, Copy)]
enum Combinator {
    Descendant,
    Child,
}

struct Compound {
    tag: Option<&'static str>,
    classes: Vec<&'static str>,
    attr: Option<(&'static str, &'static str)>,
}

impl Selector {
    fn parse(source: &'static str) -> Self {
        let mut compounds = Vec::new();
        let mut combinators = Vec::new();
        let mut combinator = Combinator::Descendant;
        for token in source.split_whitespace() {
            if token == ">" {
                combinator = Combinator::Child;
                continue;
            }
            if !compounds.is_empty() {
                combinators.push(combinator);
            }
            combinator = Combinator::Descendant;
            compounds.push(Compound::parse(token));
        }
        Self {
            compounds,
            combinators,
        }
    }

    /// `ancestors` 是 `element` 在查询范围内的祖先链,从外到内。
    fn matches(&self, element: &Handle, ancestors: &[Handle]) -> bool {
        self.matches_at(self.compounds.len() - 1, element, ancestors)
    }

    fn matches_at(&self, index: usize, element: &Handle, ancestors: &[Handle]) -> bool {
        if !self.compounds[index].matches(element) {
            return false;
        }
        if index == 0 {
            return true;
        }
        match self.combinators[index - 1] {
            Combinator::Child => ancestors
                .split_last()
                .is_some_and(|(parent, rest)| self.matches_at(index - 1, parent, rest)),
            Combinator::Descendant => (0..ancestors.len())
                .rev()
                .any(|ix| self.matches_at(index - 1, &ancestors[ix], &ancestors[..ix])),
        }
    }
}

impl Compound {
    fn parse(token: &'static str) -> Self {
        let (head, attr) = match token.split_once('[') {
            Some((head, attr)) => (
                head,
                attr.trim_end_matches(']').split_once('=').map(|(key, value)| {
                    (key, value.trim_matches(|c: char| c == '\'' || c == '"'))
                }),
            ),
            None => (token, None),
        };
        let mut parts = head.split('.');
        let tag = parts.next().filter(|tag| !tag.is_empty());
        Self {
            tag,
            classes: parts.collect(),
            attr,
        }
    }

    fn matches(&self, node: &Handle) -> bool {
        let NodeData::Element { name, attrs, .. } = &node.data else {
            return false;
        };
        if self.tag.is_some_and(|tag| &*name.local != tag) {
            return false;
        }
        let attrs = attrs.borrow();
        let classes = attr_value(&attrs, "class").unwrap_or_default();
        self.classes
            .iter()
            .all(|class| classes.split_whitespace().any(|candidate| candidate == *class))
            && self
                .attr
                .is_none_or(|(key, value)| attr_value(&attrs, key) == Some(value))
    }
}

/// 返回 `scope` 的所有匹配后代元素,按文档顺序排列。
fn select(scope: &Handle, selector: &Selector) -> Vec<Handle> {
    fn walk(
        node: &Handle,
        selector: &Selector,
        ancestors: &mut Vec<Handle>,
        found: &mut Vec<Handle>,
    ) {
        for child in node.children.borrow().iter() {
            if !matches!(child.data, NodeData::Element { .. }) {
                continue;
            }
            if selector.matches(child, ancestors) {
                found.push(child.clone());
            }
            ancestors.push(child.clone());
            walk(child, selector, ancestors, found);
            ancestors.pop();
        }
    }
    let mut found = Vec::new();
    walk(scope, selector, &mut Vec::new(), &mut found);
    found
}

fn select_first(scope: &Handle, selector: &Selector) -> Option<Handle> {
    select(scope, selector).into_iter().next()
}

fn attr_value<'a>(attrs: &'a [Attribute], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|attr| &*attr.name.local == name)
        .map(|attr| &*attr.value)
}

fn attr(node: &Handle, name: &str) -> Option<String> {
    let NodeData::Element { attrs, .. } = &node.data else {
        return None;
    };
    attr_value(&attrs.borrow(), name).map(str::to_string)
}

fn parse_html(body: &[u8]) -> Handle {
    parse_document(RcDom::default(), Default::default())
        .from_utf8()
        .one(body)
        .document
}

fn text(node: &Handle) -> String {
    fn collect(node: &Handle, text: &mut String) {
        match &node.data {
            NodeData::Text { contents } => text.push_str(&contents.borrow()),
            NodeData::Element { name, .. } if matches!(&*name.local, "script" | "style") => {}
            _ => {
                for child in node.children.borrow().iter() {
                    collect(child, text);
                }
            }
        }
    }
    let mut text = String::new();
    collect(node, &mut text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// JSON 接口的标题和摘要可能带 HTML 标签和实体(如 Wikipedia 的高亮、Stack Overflow 的正文)。
fn plain_text(html: &str) -> String {
    text(&parse_html(html.as_bytes()))
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    }
}

fn emit_results(results: &[WebSearchResult], event_stream: &ToolCallEventStream) {
    let content: Vec<acp::ToolCallContent> = results
        .iter()
        .map(|result| {
            acp::ToolCallContent::from(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                result.title.clone(),
                result.url.clone(),
            )))
        })
        .collect();
    event_stream.update_fields(|update| update.content(content));
}

impl AgentTool for WebSearchTool {
    type Input = WebSearchToolInput;
    type Output = WebSearchToolOutput;

    const NAME: &'static str = "search_web";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Fetch
    }

    fn retains_raw_output_in_ui() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("Search the web: {}", MarkdownEscaped(&input.query)).into(),
            Err(_) => "Search the web".into(),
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
            let error = |error: String| WebSearchToolOutput::Error { error };
            let input: WebSearchToolInput =
                input.recv().await.map_err(|e| error(e.to_string()))?;

            let authorize = cx.update(|cx| {
                let context =
                    crate::ToolPermissionContext::new(Self::NAME, vec![input.query.clone()]);
                event_stream.authorize(
                    format!("Search the web for {}", MarkdownInlineCode(&input.query)),
                    context,
                    cx,
                )
            });
            futures::select! {
                result = authorize.fuse() => result.map_err(|e| error(e.to_string()))?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err(error("Web search cancelled by user".to_string()));
                }
            };

            let search_task = cx.background_spawn({
                let query = input.query.clone();
                async move { Self::search(http_client, &query, tavily_api_key.as_deref()).await }
            });
            let results = futures::select! {
                result = search_task.fuse() => result.map_err(|e| error(format!("{e:#}")))?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err(error("Web search cancelled by user".to_string()));
                }
            };

            emit_results(&results, &event_stream);
            Ok(WebSearchToolOutput::Results { results })
        })
    }

    fn replay(
        &self,
        _input: Self::Input,
        output: Self::Output,
        event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        if let WebSearchToolOutput::Results { results } = output {
            emit_results(&results, &event_stream);
        }
        Ok(())
    }
}
