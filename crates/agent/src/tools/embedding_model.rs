use anyhow::Result;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, Global, Task};
use semble_core::{StaticEmbedder, embedding::model_assets};
use std::sync::Arc;

type SharedTask<T> = Shared<Task<Result<T, Arc<anyhow::Error>>>>;

/// The model is shared by every thread.
#[derive(Default)]
struct GlobalEmbeddingModel {
    extraction: Option<SharedTask<()>>,
    model: Option<SharedTask<Arc<StaticEmbedder>>>,
}

impl Global for GlobalEmbeddingModel {}

/// Extracts the embedded model into the data folder in the background, without loading it.
pub fn init_embedding_model(cx: &mut App) {
    let extraction = extract_model(cx);
    cx.spawn(async move |_| {
        if let Err(error) = extraction.await {
            log::error!("failed to extract the embedding model: {error:#}");
        }
    })
    .detach();
}

/// Shared, so startup and the first search never write the model files at the same time.
fn extract_model(cx: &mut App) -> SharedTask<()> {
    if let Some(task) = cx
        .default_global::<GlobalEmbeddingModel>()
        .extraction
        .clone()
    {
        return task;
    }
    let extraction = cx.background_spawn(async {
        for asset in model_assets(paths::embedding_model_dir()) {
            asset.ensure_installed()?;
        }
        anyhow::Ok(())
    });
    let task = cx
        .spawn(async move |cx| {
            let result = extraction.await.map_err(Arc::new);
            if result.is_err() {
                // Let the next search retry.
                cx.update(|cx| cx.global_mut::<GlobalEmbeddingModel>().extraction = None);
            }
            result
        })
        .shared();
    cx.global_mut::<GlobalEmbeddingModel>().extraction = Some(task.clone());
    task
}

/// The first call loads the model, extracting it first if startup has not.
pub(crate) fn embedding_model(cx: &mut App) -> SharedTask<Arc<StaticEmbedder>> {
    if let Some(task) = cx.default_global::<GlobalEmbeddingModel>().model.clone() {
        return task;
    }
    let extraction = extract_model(cx);
    let task = cx
        .spawn(async move |cx| {
            let result = load_model(extraction, cx).await.map_err(Arc::new);
            if result.is_err() {
                // Extract again on the next search, in case the files were removed or damaged.
                cx.update(|cx| *cx.global_mut::<GlobalEmbeddingModel>() = Default::default());
            }
            result
        })
        .shared();
    cx.global_mut::<GlobalEmbeddingModel>().model = Some(task.clone());
    task
}

async fn load_model(extraction: SharedTask<()>, cx: &mut AsyncApp) -> Result<Arc<StaticEmbedder>> {
    extraction
        .await
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    cx.background_spawn(async {
        let [model, tokenizer] = model_assets(paths::embedding_model_dir());
        Ok(Arc::new(StaticEmbedder::load(
            &model.path,
            &tokenizer.path,
        )?))
    })
    .await
}
