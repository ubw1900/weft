use anyhow::{Context as _, Result, ensure};
use collections::{BTreeMap, HashMap};
use db::kvp::KeyValueStore;
use futures::{AsyncReadExt as _, FutureExt as _};
use gpui::{App, AppContext as _, Global, SharedString};
use http_client::{AsyncBody, HttpClient};
use language_model::{
    Event, LanguageModel, LanguageModelCostInfo, LanguageModelProvider, LanguageModelRegistry,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use util::ResultExt as _;

const NAMESPACE: &str = "model-pricing-v1";
const SOURCES: &[(&str, &[&str])] = &[
    ("openai", &["gpt", "chatgpt", "codex", "o1", "o3", "o4"]),
    ("deepseek", &["deepseek"]),
    ("google", &["gemini"]),
    ("anthropic", &["claude"]),
];

const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
// Older v1 caches also contain null entries for unknown models.
type Prices = BTreeMap<String, Option<LanguageModelCostInfo>>;

#[derive(Clone, Default)]
struct Catalog {
    prices: Arc<Prices>,
    loading: bool,
    last_request: Option<Instant>,
    error: Option<SharedString>,
}

impl Catalog {
    fn price(&self, name: &str) -> Option<&LanguageModelCostInfo> {
        let lookup = |name: &str| self.prices.get(name).and_then(Option::as_ref);
        lookup(name).or_else(|| {
            name.strip_suffix("-free")
                .or_else(|| name.strip_suffix(":free"))
                .and_then(lookup)
        })
    }
}

#[derive(Clone, Default)]
pub struct ModelPricing(HashMap<&'static str, Catalog>);

impl Global for ModelPricing {}

impl ModelPricing {
    pub fn price(&self, id: &str) -> Option<LanguageModelCostInfo> {
        let (source, name) = price_key(id)?;
        self.0.get(source)?.price(&name).cloned()
    }

    pub fn error(&self, id: &str) -> Option<SharedString> {
        let (source, _) = price_key(id)?;
        self.0.get(source)?.error.clone()
    }
}

pub(crate) fn init(cx: &mut App) {
    let database = KeyValueStore::global(cx);
    let mut pricing = ModelPricing::default();
    for &(source, _) in SOURCES {
        let prices = database
            .scoped(NAMESPACE)
            .read(source)
            .and_then(|value| Ok(value.map(|json| serde_json::from_str(&json)).transpose()?))
            .with_context(|| format!("无法读取 {source} 模型价格缓存"))
            .log_err()
            .flatten();
        if let Some(prices) = prices {
            pricing.0.entry(source).or_default().prices = Arc::new(prices);
        }
    }
    cx.set_global(pricing);

    let registry = LanguageModelRegistry::global(cx);
    for provider in registry.read(cx).providers() {
        load_provider_prices(provider.as_ref(), cx);
    }
    cx.subscribe(&registry, |registry, event: &Event, cx| {
        if let Event::AddedProvider(id) | Event::ProviderStateChanged(id) = event
            && let Some(provider) = registry.read(cx).provider(id)
        {
            load_provider_prices(provider.as_ref(), cx);
        }
    })
    .detach();
}

fn catalog_id(model: &LanguageModel) -> Option<&str> {
    (!matches!(model.provider_id.0.as_str(), "ollama" | "llama.cpp"))
        .then_some(model.id.0.as_str())
}

// A compatible endpoint can serve several families. Only public catalog names go into URLs.
fn price_key(id: &str) -> Option<(&'static str, String)> {
    let id = id.to_ascii_lowercase();
    if let Some((source, name)) = id.split_once('/') {
        let &(source, _) = SOURCES.iter().find(|&&(known, _)| known == source)?;
        return Some((source, name.to_owned()));
    }
    let family = id.split('-').next()?;
    let &(source, _) = SOURCES
        .iter()
        .find(|(_, families)| families.contains(&family))?;
    Some((source, id))
}

pub(crate) fn with_price(mut model: LanguageModel, cx: &App) -> LanguageModel {
    if model.cost_info.is_none()
        && let Some(pricing) = cx.try_global::<ModelPricing>()
        && let Some(id) = catalog_id(&model)
    {
        model.cost_info = pricing.price(id);
    }
    model
}

pub fn load_error(models: &[LanguageModel], cx: &App) -> Option<SharedString> {
    let pricing = cx.try_global::<ModelPricing>()?;
    models
        .iter()
        .filter(|model| model.cost_info.is_none())
        .filter_map(catalog_id)
        .find_map(|id| pricing.error(id))
}

fn load_provider_prices(provider: &dyn LanguageModelProvider, cx: &mut App) {
    if !provider.is_added(cx) {
        return;
    }
    for model in provider.provided_models(cx) {
        let Some((source, name)) = catalog_id(&model).and_then(price_key) else {
            continue;
        };
        // ObservedProvider may already have filled cost_info from the disk cache.
        if let Some(cost) = &model.cost_info {
            let cached = cx
                .global::<ModelPricing>()
                .0
                .get(source)
                .and_then(|catalog| catalog.price(&name));
            if cached != Some(cost) {
                continue;
            }
        }
        load_source(source, false, cx);
    }
}

pub fn load_price(id: &str, refresh: bool, cx: &mut App) {
    if let Some((source, _)) = price_key(id) {
        load_source(source, refresh, cx);
    }
}

fn load_source(source: &'static str, refresh: bool, cx: &mut App) {
    let Some(pricing) = cx.try_global::<ModelPricing>() else {
        return;
    };
    if let Some(catalog) = pricing.0.get(source) {
        let recent = catalog.last_request.is_some_and(|time| time.elapsed() < REFRESH_INTERVAL);
        if catalog.loading || (!refresh && recent) {
            return;
        }
    }
    let catalog = cx.global_mut::<ModelPricing>().0.entry(source).or_default();
    catalog.loading = true;
    catalog.last_request = Some(Instant::now());
    catalog.error = None;
    let client = cx.http_client();
    let database = KeyValueStore::global(cx);
    let timeout = cx.background_executor().timer(Duration::from_secs(15));
    cx.spawn(async move |cx| {
        let result = async {
            let prices = futures::select! {
                result = cx.background_spawn(fetch_prices(source, client)).fuse() => result?,
                () = timeout.fuse() => anyhow::bail!("模型价格请求超时"),
            };
            database
                .scoped(NAMESPACE)
                .write(source.to_owned(), serde_json::to_string(&prices)?)
                .await
                .context("无法保存模型价格")?;
            Ok(prices)
        }
        .await;
        cx.update(|cx| finish_loading(source, result, cx));
    })
    .detach();
}

fn finish_loading(source: &'static str, result: Result<Prices>, cx: &mut App) {
    let catalog = cx.global_mut::<ModelPricing>().0.entry(source).or_default();
    catalog.loading = false;
    match result {
        Ok(prices) => catalog.prices = Arc::new(prices),
        Err(error) => {
            log::warn!("无法加载 {source} 模型价格: {error:#}");
            catalog.error = Some(format!("{source} 模型价格加载失败：{error}").into());
        }
    }
    let registry = LanguageModelRegistry::global(cx);
    for provider in registry.read(cx).providers() {
        if provider.is_added(cx)
            && provider.provided_models(cx).iter().any(|model| {
                catalog_id(model)
                    .and_then(price_key)
                    .is_some_and(|(model_source, _)| model_source == source)
            })
        {
            registry.update(cx, |_, cx| cx.emit(Event::ProviderStateChanged(provider.id())));
        }
    }
}

async fn fetch_prices(source: &str, client: Arc<dyn HttpClient>) -> Result<Prices> {
    let url = format!("https://models.dev/experimental/v2.0/providers/{source}.json");
    let mut response = client.get(&url, AsyncBody::empty(), true).await?;
    ensure!(
        response.status().is_success(),
        "models.dev 返回 {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response
        .body_mut()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .await?;
    let document: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        document.get("id").and_then(|id| id.as_str()) == Some(source),
        "模型价格来源不匹配"
    );
    let models = document
        .get("models")
        .and_then(|models| models.as_object())
        .context("缺少模型目录")?;
    let mut prices = Prices::new();
    let mut aliases = Prices::new();
    for (name, model) in models {
        let Some(input) = model.pointer("/cost/text/input") else {
            continue;
        };
        let (Some(input_price), Some(output_price)) = (
            input.get("price").and_then(|price| price.as_f64()),
            model
                .pointer("/cost/text/output/price")
                .and_then(|price| price.as_f64()),
        ) else {
            continue;
        };
        let cost = LanguageModelCostInfo::TokenCost {
            input_token_cost_per_1m: input_price,
            output_token_cost_per_1m: output_price,
            cache_read_token_cost_per_1m: input
                .pointer("/cache/read")
                .and_then(|price| price.as_f64()),
            cache_write_token_cost_per_1m: input
                .pointer("/cache/write")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?,
        };
        if let Some((provider, canonical)) = model
            .get("canonical_id")
            .and_then(|id| id.as_str())
            .and_then(|id| id.split_once('/'))
            && provider == source
        {
            add_price_alias(&mut aliases, canonical, &cost);
            // DeepSeek appends an MMDD snapshot date to canonical IDs, e.g. deepseek-v4.1-flash-1214.
            if source == "deepseek"
                && let Some((base, date)) = canonical.rsplit_once('-')
                && date.len() == 4
                && date.bytes().all(|byte| byte.is_ascii_digit())
            {
                add_price_alias(&mut aliases, base, &cost);
            }
        }
        prices.insert(name.to_ascii_lowercase(), Some(cost));
    }
    for (alias, cost) in aliases {
        prices.entry(alias).or_insert(cost);
    }
    ensure!(!prices.is_empty(), "缺少可用的模型价格");
    Ok(prices)
}

fn add_price_alias(aliases: &mut Prices, name: &str, cost: &LanguageModelCostInfo) {
    // Keep conflicting aliases unresolved regardless of catalog order.
    aliases
        .entry(name.to_ascii_lowercase())
        .and_modify(|existing| {
            if existing.as_ref() != Some(cost) {
                *existing = None;
            }
        })
        .or_insert_with(|| Some(cost.clone()));
}
