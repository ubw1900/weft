use anyhow::{Context as _, Result, ensure};
use collections::{BTreeMap, HashMap};
use db::kvp::KeyValueStore;
use futures::{AsyncReadExt as _, FutureExt as _};
use gpui::{App, AppContext as _, Global, SharedString};
use http_client::{AsyncBody, HttpClient};
use language_model::{
    Event, LanguageModel, LanguageModelCostInfo, LanguageModelProvider, LanguageModelRegistry,
};
use std::{sync::Arc, time::Duration};
use util::ResultExt as _;

const NAMESPACE: &str = "model-pricing-v1";
const SOURCES: &[(&str, &[&str])] = &[
    ("openai", &["gpt", "chatgpt", "codex", "o1", "o3", "o4"]),
    ("deepseek", &["deepseek"]),
    ("google", &["gemini"]),
    ("anthropic", &["claude"]),
];

// Persist a miss only after a successful catalog download. An unknown price is not zero.
type Prices = BTreeMap<String, Option<LanguageModelCostInfo>>;

#[derive(Default)]
struct Catalog {
    prices: Prices,
    requested: bool,
    error: Option<SharedString>,
}

#[derive(Default)]
struct ModelPricing(HashMap<&'static str, Catalog>);

impl Global for ModelPricing {}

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
            pricing.0.entry(source).or_default().prices = prices;
        }
    }
    cx.set_global(pricing);

    let registry = LanguageModelRegistry::global(cx);
    for provider in registry.read(cx).providers() {
        load_missing(provider.as_ref(), cx);
    }
    cx.subscribe(&registry, |registry, event: &Event, cx| {
        if let Event::AddedProvider(id) | Event::ProviderStateChanged(id) = event
            && let Some(provider) = registry.read(cx).provider(id)
        {
            load_missing(provider.as_ref(), cx);
        }
    })
    .detach();
}

// A compatible endpoint can serve several families. Only public catalog names go into URLs;
// the actual model ID must match an entry in the chosen catalog.
fn price_key(model: &LanguageModel) -> Option<(&'static str, String)> {
    let mut id = model.id.0.as_str();
    match model.provider_id.0.as_str() {
        "ollama" | "llama.cpp" => return None,
        "opencode" => id = id.split_once('/')?.1,
        _ => {}
    }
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
        && let Some((source, name)) = price_key(&model)
        && let Some(catalog) = pricing.0.get(source)
    {
        model.cost_info = catalog.prices.get(&name).cloned().flatten();
    }
    model
}

pub fn load_error(models: &[LanguageModel], cx: &App) -> Option<SharedString> {
    let pricing = cx.try_global::<ModelPricing>()?;
    models
        .iter()
        .filter(|model| model.cost_info.is_none())
        .find_map(|model| {
            let (source, _) = price_key(model)?;
            pricing.0.get(source)?.error.clone()
        })
}

fn load_missing(provider: &dyn LanguageModelProvider, cx: &mut App) {
    if !provider.is_added(cx) {
        return;
    }
    for model in provider.provided_models(cx) {
        if model.cost_info.is_some() {
            continue;
        }
        let Some((source, name)) = price_key(&model) else {
            continue;
        };
        let catalog = cx.global_mut::<ModelPricing>().0.entry(source).or_default();
        if catalog.prices.contains_key(&name) {
            continue;
        }
        catalog.prices.insert(name, None);
        // The response contains the entire source, even when several providers need it at once.
        if catalog.requested {
            continue;
        }
        catalog.requested = true;
        let client = cx.http_client();
        let database = KeyValueStore::global(cx);
        let timeout = cx.background_executor().timer(Duration::from_secs(15));
        cx.spawn(async move |cx| {
            let result = async {
                let mut prices = futures::select! {
                    result = cx.background_spawn(fetch_prices(source, client)).fuse() => result?,
                    () = timeout.fuse() => anyhow::bail!("模型价格请求超时"),
                };
                cx.update(|cx| {
                    if let Some(catalog) = cx.global::<ModelPricing>().0.get(source) {
                        for (name, saved) in &catalog.prices {
                            if saved.is_some() || !prices.contains_key(name) {
                                prices.insert(name.clone(), saved.clone());
                            }
                        }
                    }
                });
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
}

fn finish_loading(source: &'static str, result: Result<Prices>, cx: &mut App) {
    let catalog = cx.global_mut::<ModelPricing>().0.entry(source).or_default();
    match result {
        Ok(prices) => catalog.prices = prices,
        Err(error) => {
            log::warn!("无法加载 {source} 模型价格: {error:#}");
            catalog.error = Some(format!("{source} 模型价格加载失败：{error}").into());
        }
    }
    let registry = LanguageModelRegistry::global(cx);
    for provider in registry.read(cx).providers() {
        if provider.is_added(cx)
            && provider.provided_models(cx).iter().any(|model| {
                price_key(model).is_some_and(|(model_source, _)| model_source == source)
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
        prices.insert(
            name.to_ascii_lowercase(),
            Some(LanguageModelCostInfo::TokenCost {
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
            }),
        );
    }
    ensure!(!prices.is_empty(), "缺少可用的模型价格");
    Ok(prices)
}
