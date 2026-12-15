mod db;

use crate::{AllLanguageModelSettings, model_pricing};
use anyhow::{Result, anyhow};
use collections::{HashMap, VecDeque};
use db::ModelCallDatabase;
use futures::{
    AsyncRead, FutureExt as _, StreamExt as _,
    channel::oneshot,
    future::{BoxFuture, Shared},
};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Context, Entity, Global, SharedString,
    Task, WeakEntity,
};
use http_client::{AsyncBody, HttpClient, Inner, Request, Response, Uri, Url, http::HeaderValue};
use language_model::{
    AuthenticateError, CompactionResult, FastModeConfirmation, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCompletionStream, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelProviderName, LanguageModelProviderState, LanguageModelRequest, ModelCall,
    ModelCallBodies, ModelCallEvent, ModelCallRecord, ModelCallStatus, ProviderSettingsView,
    current_model_call, scope_model_call, scope_model_call_sync,
};
use settings::Settings as _;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use util::ResultExt as _;
use uuid::Uuid;

const RETENTION: Duration = Duration::from_secs(3 * 24 * 60 * 60);

struct GlobalModelCallStore(Entity<ModelCallStore>);

impl Global for GlobalModelCallStore {}

/// The model calls of the last [`RETENTION`], newest first. Finished calls are
/// persisted; calls still running only exist here.
pub struct ModelCallStore {
    calls: VecDeque<ModelCallRecord>,
    database: Shared<Task<Result<Arc<ModelCallDatabase>, Arc<anyhow::Error>>>>,
    events: async_channel::Sender<ModelCallEvent>,
    // shortcut: one small entry per prompt that lives until restart, prune with `calls` if sessions get very long.
    sequences: HashMap<String, u32>,
    _process_events: Task<()>,
}

impl ModelCallStore {
    pub(crate) fn init(cx: &mut App) {
        let store = cx.new(Self::new);
        cx.set_global(GlobalModelCallStore(store));
        language_model::set_model_call_recorder(
            |record, cx| {
                let store = ModelCallStore::global(cx);
                store.update(cx, |store, cx| store.begin_record(record, cx))
            },
            cx,
        );
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalModelCallStore>().0.clone()
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let (events, receiver) = async_channel::unbounded();
        let database = cx
            .background_spawn(
                async move { ModelCallDatabase::open().map(Arc::new).map_err(Arc::new) },
            )
            .shared();
        let process_events = cx.spawn({
            let database = database.clone();
            async move |this, cx| {
                let database = database.await.log_err();
                Self::process_events(this, database, receiver, cx).await;
            }
        });

        Self {
            calls: VecDeque::default(),
            database,
            events,
            sequences: HashMap::default(),
            _process_events: process_events,
        }
    }

    /// Events wait until the stored calls are loaded, so they apply on top of them.
    async fn process_events(
        this: WeakEntity<Self>,
        database: Option<Arc<ModelCallDatabase>>,
        receiver: async_channel::Receiver<ModelCallEvent>,
        cx: &mut AsyncApp,
    ) {
        if let Some(database) = database.clone() {
            let calls = cx
                .background_spawn(async move { database.load_calls(retention_cutoff_ms()) })
                .await
                .log_err()
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                this.calls = calls.into();
                cx.notify();
            })
            .ok();
        }

        while let Ok(event) = receiver.recv().await {
            let record = match event {
                ModelCallEvent::Started(record) => record,
                ModelCallEvent::Finished { record, bodies } => match database.clone() {
                    // Saving first means a finished call in the list can always be read back.
                    Some(database) => {
                        cx.background_spawn(async move {
                            database
                                .save_call(&record, bodies.as_ref(), retention_cutoff_ms())
                                .log_err();
                            record
                        })
                        .await
                    }
                    None => record,
                },
            };
            if this
                .update(cx, |this, cx| this.apply_record(record, cx))
                .is_err()
            {
                return;
            }
        }
    }

    fn apply_record(&mut self, record: ModelCallRecord, cx: &mut Context<Self>) {
        match self.calls.iter_mut().find(|call| call.id == record.id) {
            Some(call) => *call = record,
            None => self.calls.push_front(record),
        }
        let cutoff_ms = retention_cutoff_ms();
        while self
            .calls
            .back()
            .is_some_and(|call| call.created_at_ms < cutoff_ms)
        {
            self.calls.pop_back();
        }
        cx.notify();
    }

    pub fn calls(&self) -> &VecDeque<ModelCallRecord> {
        &self.calls
    }

    pub fn call(&self, id: &str) -> Option<&ModelCallRecord> {
        self.calls.iter().find(|call| call.id == id)
    }

    /// Reads back what detailed mode saved for `call_id`, or `None` if it's gone.
    pub fn load_bodies(&self, call_id: String, cx: &App) -> Task<Result<Option<ModelCallBodies>>> {
        let database = self.database.clone();
        cx.spawn(async move |cx| {
            let database = database.await.map_err(|error| anyhow!("{error:#}"))?;
            cx.background_spawn(async move { database.load_bodies(call_id) })
                .await
        })
    }

    /// Deletes all finished calls. Running calls stay and are saved when they finish.
    pub fn clear(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.calls
            .retain(|call| call.status == ModelCallStatus::Running);
        cx.notify();
        let database = self.database.clone();
        cx.spawn(async move |_, cx| {
            let database = database.await.map_err(|error| anyhow!("{error:#}"))?;
            cx.background_spawn(async move { database.clear() }).await
        })
    }

    fn begin(
        &mut self,
        model: &LanguageModel,
        request: &LanguageModelRequest,
        cx: &App,
    ) -> Arc<ModelCall> {
        let upstream_sequence = match &request.prompt_id {
            Some(prompt_id) => {
                let sequence = self.sequences.entry(prompt_id.clone()).or_default();
                *sequence += 1;
                *sequence
            }
            None => 1,
        };
        let record = ModelCallRecord {
            id: Uuid::new_v4().to_string(),
            run_id: request.prompt_id.clone(),
            conversation_id: request.thread_id.clone(),
            upstream_sequence,
            provider_id: model.provider_id.0.to_string(),
            model_id: model.id.0.to_string(),
            created_at_ms: now_ms(),
            thinking_effort: request.thinking_effort.clone(),
            message_count: request.messages.len(),
            tool_count: request.tools.len(),
            detailed: AllLanguageModelSettings::get_global(cx)
                .request_monitor
                .detailed,
            ..ModelCallRecord::default()
        };
        ModelCall::new(record, self.events.clone())
    }

    pub fn begin_record(&mut self, mut record: ModelCallRecord, cx: &App) -> Arc<ModelCall> {
        if record.id.is_empty() {
            record.id = Uuid::new_v4().to_string();
        }
        if record.created_at_ms == 0 {
            record.created_at_ms = now_ms();
        }
        if record.upstream_sequence == 0 {
            let sequence_key = record.run_id.as_ref().or(record.conversation_id.as_ref());
            record.upstream_sequence = match sequence_key {
                Some(key) => {
                    let sequence = self.sequences.entry(key.clone()).or_default();
                    *sequence += 1;
                    *sequence
                }
                None => 1,
            };
        }
        record.detailed = AllLanguageModelSettings::get_global(cx)
            .request_monitor
            .detailed;
        ModelCall::new(record, self.events.clone())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn retention_cutoff_ms() -> i64 {
    now_ms() - RETENTION.as_millis() as i64
}

/// Finishes the call as cancelled if its caller gives up before it ends.
struct ObservedCall(Arc<ModelCall>);

impl Drop for ObservedCall {
    fn drop(&mut self) {
        self.0.finish(false);
    }
}

const FIRST_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

fn first_response_timer(call: &ModelCall, executor: BackgroundExecutor) -> BoxFuture<'static, ()> {
    let (sender, receiver) = oneshot::channel();
    call.on_first_request(move || {
        // The caller may already have cancelled the completion.
        drop(sender.send(executor.timer(FIRST_RESPONSE_TIMEOUT)));
    });
    async move {
        if let Ok(timer) = receiver.await {
            timer.await;
        }
    }
    .boxed()
}

fn is_output(
    event: &LanguageModelCompletionEvent,
    tool_inputs: &mut HashMap<language_model::LanguageModelToolUseId, (usize, bool)>,
) -> bool {
    use LanguageModelCompletionEvent::*;
    match event {
        Text(text) => !text.is_empty(),
        Thinking { text, signature } => {
            !text.is_empty() || signature.as_ref().is_some_and(|s| !s.is_empty())
        }
        RedactedThinking { data } => !data.is_empty(),
        ReasoningDetails(details) => match details {
            serde_json::Value::Null => false,
            serde_json::Value::String(text) => !text.is_empty(),
            serde_json::Value::Array(items) => !items.is_empty(),
            serde_json::Value::Object(fields) => !fields.is_empty(),
            _ => true,
        },
        ToolUse(tool) => {
            // Tool deltas carry cumulative snapshots, including repeats with no new input.
            let snapshot = (tool.raw_input.len(), tool.is_input_complete);
            let changed = tool_inputs.insert(tool.id.clone(), snapshot) != Some(snapshot);
            changed
                && (tool.is_input_complete || !tool.raw_input.is_empty() || !tool.name.is_empty())
        }
        ToolUseJsonParseError { .. } => true,
        Compaction(language_model::CompactionUpdate::SummaryDelta(delta)) => !delta.is_empty(),
        Compaction(language_model::CompactionUpdate::Started) => false,
        Compaction(_) => true,
        Queued { .. }
        | Started
        | Stop(_)
        | StartMessage { .. }
        | UsageUpdate(_)
        | InputTransformations(_) => false,
    }
}

async fn observe_completion(
    call: ObservedCall,
    provider: LanguageModelProviderName,
    executor: BackgroundExecutor,
    mut timer: BoxFuture<'static, ()>,
    future: impl Future<Output = Result<LanguageModelCompletionStream, LanguageModelCompletionError>>,
) -> Result<LanguageModelCompletionStream, LanguageModelCompletionError> {
    let first_timeout =
        |provider: &LanguageModelProviderName| LanguageModelCompletionError::FirstResponseTimeout {
            provider: provider.clone(),
            seconds: FIRST_RESPONSE_TIMEOUT.as_secs(),
        };
    let result = futures::select_biased! {
        result = future.fuse() => result,
        _ = (&mut timer).fuse() => Err(first_timeout(&provider)),
    };
    let mut stream = match result {
        Ok(stream) => Some(stream),
        Err(error) => {
            call.0.record_error(&error);
            call.0.finish(true);
            return Err(error);
        }
    };
    let mut idle_deadline = None;
    let mut stopped = false;
    let mut tool_inputs = HashMap::default();
    Ok(futures::stream::poll_fn(move |cx| {
        let Some(inner) = stream.as_mut() else {
            return Poll::Ready(None);
        };
        let poll = inner.poll_next_unpin(cx);
        match &poll {
            Poll::Ready(None) => {
                stream = None;
                call.0.finish(true);
                return poll;
            }
            Poll::Ready(Some(event)) => {
                call.0.observe_event(event);
                match event {
                    Err(_) => return poll,
                    Ok(event)
                        if !stopped
                            && (is_output(event, &mut tool_inputs)
                                || matches!(event, LanguageModelCompletionEvent::Stop(_))) =>
                    {
                        stopped = matches!(event, LanguageModelCompletionEvent::Stop(_));
                        // Extend the deadline without spawning a timer task for every token.
                        if idle_deadline.is_none() {
                            timer = executor.timer(STREAM_IDLE_TIMEOUT).boxed();
                        }
                        idle_deadline = Some(executor.now() + STREAM_IDLE_TIMEOUT);
                        return poll;
                    }
                    Ok(_) => {}
                }
            }
            Poll::Pending => {}
        }
        if timer.poll_unpin(cx).is_ready() {
            if let Some(deadline) = idle_deadline {
                let remaining = deadline.saturating_duration_since(executor.now());
                if !remaining.is_zero() {
                    timer = executor.timer(remaining).boxed();
                    cx.waker().wake_by_ref();
                    return poll;
                }
            }
            stream = None;
            if stopped {
                call.0.finish(true);
                return Poll::Ready(match poll {
                    Poll::Ready(event) => event,
                    Poll::Pending => None,
                });
            }
            let error = if idle_deadline.is_some() {
                LanguageModelCompletionError::StreamIdleTimeout {
                    provider: provider.clone(),
                    seconds: STREAM_IDLE_TIMEOUT.as_secs(),
                }
            } else {
                first_timeout(&provider)
            };
            call.0.record_error(&error);
            call.0.finish(true);
            return Poll::Ready(Some(Err(error)));
        }
        poll
    })
    .boxed())
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use futures::{channel::mpsc, future};
    use gpui::TestAppContext;
    use language_model::{LanguageModelCompletionEvent as Event, StopReason};

    fn advance(cx: &mut TestAppContext, seconds: u64) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(seconds));
        cx.run_until_parked();
    }

    fn call() -> (Arc<ModelCall>, async_channel::Receiver<ModelCallEvent>) {
        let (sender, receiver) = async_channel::unbounded();
        (ModelCall::new(Default::default(), sender), receiver)
    }

    #[gpui::test]
    async fn first_response_deadline_spans_headers_and_empty_events(cx: &mut TestAppContext) {
        let (call, records) = call();
        let executor = cx.executor();
        let timer = first_response_timer(&call, executor.clone());
        let (headers, ready) = oneshot::channel();
        let (output, input) = mpsc::unbounded();
        let mut response = Box::pin(observe_completion(
            ObservedCall(call.clone()),
            LanguageModelProviderName::new("test"),
            executor,
            timer,
            async move {
                ready.await.expect("headers");
                Ok(input.boxed())
            },
        ));
        advance(cx, FIRST_RESPONSE_TIMEOUT.as_secs() + 1);
        assert!(response.as_mut().now_or_never().is_none());
        call.record_request("test".into(), None);
        advance(cx, FIRST_RESPONSE_TIMEOUT.as_secs() - 10);
        headers.send(()).expect("waiting for headers");
        let mut stream = response.await.expect("stream");
        for event in [
            Event::Started,
            Event::Queued { position: 1 },
            Event::Text(String::new()),
        ] {
            output
                .unbounded_send(Ok(event.clone()))
                .expect("stream open");
            assert_eq!(stream.next().await.unwrap().unwrap(), event);
        }
        advance(cx, 9);
        assert!(stream.next().now_or_never().is_none());
        advance(cx, 1);
        output
            .unbounded_send(Ok(Event::Started))
            .expect("stream open");
        assert!(matches!(
            stream.next().await,
            Some(Err(
                LanguageModelCompletionError::FirstResponseTimeout { .. }
            ))
        ));
        assert!(output.is_closed());
        assert!(stream.next().await.is_none());
        assert!(matches!(records.try_recv(), Ok(ModelCallEvent::Started(_))));
        assert!(
            matches!(records.try_recv(), Ok(ModelCallEvent::Finished { record, .. }) if record.status == ModelCallStatus::Failed)
        );
    }

    #[gpui::test]
    async fn waiting_for_headers_times_out_and_drops_request(cx: &mut TestAppContext) {
        let (call, _) = call();
        let executor = cx.executor();
        let timer = first_response_timer(&call, executor.clone());
        let client =
            ObservedHttpClient::new(http_client::FakeHttpClient::create(|_| future::pending()));
        let limiter = language_model::RateLimiter::new(1);
        let request = limiter.stream(scope_model_call(Some(call.clone()), async move {
            client.send(Request::new(Default::default())).await?;
            Ok(futures::stream::pending::<
                Result<LanguageModelCompletionEvent, LanguageModelCompletionError>,
            >())
        }));
        let mut response = Box::pin(observe_completion(
            ObservedCall(call.clone()),
            LanguageModelProviderName::new("test"),
            executor,
            timer,
            async move { Ok(request.await?.boxed()) },
        ));
        assert!(response.as_mut().now_or_never().is_none());
        advance(cx, FIRST_RESPONSE_TIMEOUT.as_secs());
        assert!(matches!(
            response.await,
            Err(LanguageModelCompletionError::FirstResponseTimeout { .. })
        ));
        assert!(
            limiter
                .run(future::ready(Ok(())))
                .now_or_never()
                .is_some_and(|result| result.is_ok())
        );
    }

    #[gpui::test]
    async fn progress_extends_idle_deadline_and_stop_preserves_usage(cx: &mut TestAppContext) {
        for stop in [false, true] {
            let (call, _) = call();
            let executor = cx.executor();
            let timer = first_response_timer(&call, executor.clone());
            call.record_request("test".into(), None);
            let (output, input) = mpsc::unbounded();
            let mut stream = observe_completion(
                ObservedCall(call),
                LanguageModelProviderName::new("test"),
                executor,
                timer,
                future::ready(Ok(input.boxed())),
            )
            .await
            .expect("stream");
            for event in [
                Event::Text("a".into()),
                Event::Thinking {
                    text: "b".into(),
                    signature: None,
                },
                Event::ToolUse(language_model::LanguageModelToolUse {
                    id: "tool".into(),
                    name: "echo".into(),
                    raw_input: "{".into(),
                    input: language_model::LanguageModelToolUseInput::Text("{".into()),
                    is_input_complete: false,
                    thought_signature: None,
                }),
            ] {
                output
                    .unbounded_send(Ok(event.clone()))
                    .expect("stream open");
                assert_eq!(stream.next().await.unwrap().unwrap(), event);
                advance(cx, 119);
                assert!(stream.next().now_or_never().is_none());
                if matches!(event, Event::ToolUse(_)) {
                    output
                        .unbounded_send(Ok(event.clone()))
                        .expect("stream open");
                    assert_eq!(stream.next().await.unwrap().unwrap(), event);
                }
            }
            if stop {
                for event in [
                    Event::Stop(StopReason::EndTurn),
                    Event::UsageUpdate(Default::default()),
                ] {
                    output
                        .unbounded_send(Ok(event.clone()))
                        .expect("stream open");
                    assert_eq!(stream.next().await.unwrap().unwrap(), event);
                }
                advance(cx, 120);
            } else {
                advance(cx, 1);
                output
                    .unbounded_send(Ok(Event::Text(String::new())))
                    .expect("stream open");
                assert!(matches!(
                    stream.next().await,
                    Some(Err(LanguageModelCompletionError::StreamIdleTimeout { .. }))
                ));
            }
            assert!(stream.next().await.is_none());
            assert!(output.is_closed());
        }
    }
}

/// Records every completion of the provider it wraps.
///
/// Forwards each method explicitly, including those with default
/// implementations: a method missing here silently falls back to the default.
pub(crate) struct ObservedProvider<T> {
    provider: T,
    store: Entity<ModelCallStore>,
}

impl<T> ObservedProvider<T> {
    pub(crate) fn new(provider: T, cx: &App) -> Arc<Self> {
        Arc::new(Self {
            provider,
            store: ModelCallStore::global(cx),
        })
    }

    fn begin(
        &self,
        model: &LanguageModel,
        request: &LanguageModelRequest,
        cx: &AsyncApp,
    ) -> ObservedCall {
        ObservedCall(cx.update(|cx| {
            self.store
                .update(cx, |store, cx| store.begin(model, request, cx))
        }))
    }
}

impl<T: LanguageModelProviderState> LanguageModelProviderState for ObservedProvider<T> {
    type ObservableEntity = T::ObservableEntity;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        self.provider.observable_entity()
    }
}

impl<T: LanguageModelClient> LanguageModelClient for ObservedProvider<T> {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let call = self.begin(model, &request, cx);
        let executor = cx.background_executor().clone();
        let timer = first_response_timer(&call.0, executor.clone());
        let future = scope_model_call_sync(call.0.clone(), || {
            self.provider.stream_completion(model, request, cx)
        });
        let future = scope_model_call(Some(call.0.clone()), future);
        observe_completion(call, model.provider_name.clone(), executor, timer, future).boxed()
    }

    fn count_input_tokens(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<Option<u64>, LanguageModelCompletionError>> {
        self.provider.count_input_tokens(model, request, cx)
    }

    fn compact(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<CompactionResult, LanguageModelCompletionError>> {
        let call = self.begin(model, &request, cx);
        let future =
            scope_model_call_sync(call.0.clone(), || self.provider.compact(model, request, cx));
        let future = scope_model_call(Some(call.0.clone()), future);
        async move {
            let result = future.await;
            match &result {
                Ok(compaction) => call.0.record_usage(compaction.usage),
                Err(error) => call.0.record_error(error),
            }
            call.0.finish(true);
            result
        }
        .boxed()
    }

    fn api_key(&self, model: &LanguageModel, cx: &App) -> Option<String> {
        self.provider.api_key(model, cx)
    }
}

impl<T: LanguageModelProvider> LanguageModelProvider for ObservedProvider<T> {
    fn id(&self) -> LanguageModelProviderId {
        self.provider.id()
    }

    fn name(&self) -> LanguageModelProviderName {
        self.provider.name()
    }

    fn icon(&self) -> IconOrSvg {
        self.provider.icon()
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.provider
            .default_model(cx)
            .map(|model| model_pricing::with_price(model, cx))
    }

    fn default_fast_model(&self, cx: &App) -> Option<LanguageModel> {
        self.provider
            .default_fast_model(cx)
            .map(|model| model_pricing::with_price(model, cx))
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.provider
            .provided_models(cx)
            .into_iter()
            .map(|model| model_pricing::with_price(model, cx))
            .collect()
    }

    fn recommended_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.provider
            .recommended_models(cx)
            .into_iter()
            .map(|model| model_pricing::with_price(model, cx))
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.provider.is_authenticated(cx)
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.provider.authenticate(cx)
    }

    fn refresh_models(&self, cx: &mut App) {
        self.provider.refresh_models(cx)
    }

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        self.provider.settings_view(cx)
    }

    fn set_api_key(&self, key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.provider.set_api_key(key, cx)
    }

    fn is_added(&self, cx: &App) -> bool {
        self.provider.is_added(cx)
    }

    fn remove(&self, cx: &mut App) -> Task<Result<()>> {
        self.provider.remove(cx)
    }

    fn authentication_error_message(&self) -> SharedString {
        self.provider.authentication_error_message()
    }

    fn missing_credentials_error_message(&self) -> SharedString {
        self.provider.missing_credentials_error_message()
    }

    fn fast_mode_confirmation(&self, cx: &App) -> Option<FastModeConfirmation> {
        self.provider.fast_mode_confirmation(cx)
    }
}

/// Reports the requests made on behalf of the current [`ModelCall`]. Requests
/// outside a call, such as model listing and token refresh, pass through.
pub(crate) struct ObservedHttpClient(Arc<dyn HttpClient>);

impl ObservedHttpClient {
    pub(crate) fn new(client: Arc<dyn HttpClient>) -> Arc<Self> {
        Arc::new(Self(client))
    }
}

impl HttpClient for ObservedHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        self.0.user_agent()
    }

    fn proxy(&self) -> Option<&Url> {
        self.0.proxy()
    }

    fn send(&self, request: Request<AsyncBody>) -> BoxFuture<'static, Result<Response<AsyncBody>>> {
        let Some(call) = current_model_call() else {
            return self.0.send(request);
        };
        let body = match &request.body().0 {
            Inner::Bytes(cursor) if call.captures_bodies() => Some(&cursor.get_ref()[..]),
            _ => None,
        };
        call.record_request(upstream_url(request.uri()), body);
        let response = self.0.send(request);
        async move {
            let response = response.await?;
            call.record_response_headers(response.status().as_u16());
            Ok(if call.captures_bodies() {
                response.map(|body| AsyncBody::from_reader(ObservedBody { body, call }))
            } else {
                response
            })
        }
        .boxed()
    }
}

/// Drops the query and any user info, either of which can hold credentials.
fn upstream_url(uri: &Uri) -> String {
    let scheme = uri.scheme_str().unwrap_or("http");
    let host = uri.host().unwrap_or_default();
    let port = uri
        .port_u16()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    format!("{scheme}://{host}{port}{}", uri.path())
}

struct ObservedBody {
    body: AsyncBody,
    call: Arc<ModelCall>,
}

impl AsyncRead for ObservedBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.body).poll_read(cx, buffer);
        if let Poll::Ready(Ok(read)) = &poll {
            self.call.append_response_body(&buffer[..*read]);
        }
        poll
    }
}
