use super::*;
use anyhow::anyhow;
use futures::TryStreamExt as _;
use futures::executor::block_on;
use http_client::{
    FakeHttpClient, Response,
    http::{HeaderName, HeaderValue},
};
use language_model_core::{
    LanguageModelCompletionError, LanguageModelProviderName, ProviderErrorCategory,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[test]
fn streaming_transport_serializes_custom_requests_and_reports_done() {
    let captured_request = Arc::new(Mutex::new(None));
    let captured_request_for_handler = captured_request.clone();
    let client = FakeHttpClient::create(move |mut request| {
        let captured_request = captured_request_for_handler.clone();
        async move {
            let uri = request.uri().to_string();
            let authorization = request.headers()["authorization"]
                .to_str()
                .expect("有效的授权标头")
                .to_string();
            let custom_header = request.headers()["x-compatible-provider"]
                .to_str()
                .expect("有效的自定义标头")
                .to_string();
            let mut body = String::new();
            request.body_mut().read_to_string(&mut body).await?;
            captured_request
                .lock()
                .expect("捕获请求锁")
                .replace((uri, authorization, custom_header, body));
            Ok(Response::builder()
                .status(200)
                .body(AsyncBody::from(concat!(
                    ": keepalive\n",
                    "event: message\n",
                    "data:{\"chunk\":1}\n\n",
                    "data: [DONE]\n\n"
                )))?)
        }
    });
    let extra_headers = CustomHeaders::new(vec![(
        HeaderName::from_static("x-compatible-provider"),
        HeaderValue::from_static("enabled"),
    )]);

    let events = block_on(async {
        stream_chat_completion(
            client.as_ref(),
            "兼容提供商",
            "https://example.com/v1",
            " secret ",
            &extra_headers,
            &json!({"model": "custom/model", "provider_option": true}),
        )
        .await
        .expect("流式请求")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<std::result::Result<Vec<_>, RequestError>>()
        .expect("流式事件")
    });

    match events.as_slice() {
        [
            ChatCompletionStreamEvent::Data(data),
            ChatCompletionStreamEvent::Done,
        ] => assert_eq!(data.get(), r#"{"chunk":1}"#),
        events => panic!("意外事件:{events:?}"),
    }
    assert_eq!(
        captured_request
            .lock()
            .expect("捕获请求锁")
            .as_ref(),
        Some(&(
            "https://example.com/v1/chat/completions".to_string(),
            "Bearer secret".to_string(),
            "enabled".to_string(),
            json!({"model": "custom/model", "provider_option": true}).to_string(),
        ))
    );
}

#[test]
fn streaming_transport_does_not_synthesize_done_at_eof() {
    let client = FakeHttpClient::create(|_| async move {
        Ok(Response::builder()
            .status(200)
            .body(AsyncBody::from("data: {\"chunk\":1}\n\n"))?)
    });

    let events = block_on(async {
        stream_chat_completion(
            client.as_ref(),
            "兼容提供商",
            "https://example.com/v1",
            "secret",
            &CustomHeaders::default(),
            &json!({"model": "custom/model"}),
        )
        .await
        .expect("流式请求")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<std::result::Result<Vec<_>, RequestError>>()
        .expect("流式事件")
    });

    match events.as_slice() {
        [ChatCompletionStreamEvent::Data(data)] => assert_eq!(data.get(), r#"{"chunk":1}"#),
        events => panic!("意外事件:{events:?}"),
    }
}

#[test]
fn streaming_transport_preserves_usage_limit_errors() {
    let client = FakeHttpClient::create(|_| async move {
        Ok(Response::builder()
            .status(200)
            .body(AsyncBody::from(concat!(
                "data: {\"error\":{\"type\":\"usage_limit_reached\",",
                "\"message\":\"The usage limit has been reached\"}}\n\n"
            )))?)
    });
    let request = serde_json::from_value(json!({
        "model": "custom/model",
        "messages": [],
        "stream": true
    }))
    .expect("有效的聊天补全请求");

    let error = block_on(async {
        stream_completion(
            client.as_ref(),
            "兼容提供商",
            "https://example.com/v1",
            "secret",
            request,
            &CustomHeaders::default(),
        )
        .await
        .expect("流式请求")
        .next()
        .await
        .expect("提供商错误事件")
        .expect_err("使用限制应拒绝该补全")
    });
    assert!(!error.is_transient());
    assert!(matches!(
        error,
        LanguageModelCompletionError::ProviderRejection {
            provider,
            status: None,
            code: Some(code),
            message,
            category: ProviderErrorCategory::PaymentRequired,
            ..
        } if provider == LanguageModelProviderName::from("兼容提供商".to_string())
            && code == "usage_limit_reached"
            && message == "已达到使用额度上限"
    ));
}

#[test]
fn streaming_transport_preserves_decode_and_read_errors() {
    let bodies = [
        (AsyncBody::from("data: not JSON\n\n"), "decode"),
        (AsyncBody::from("data: {\"choices\":false}\n\n"), "decode"),
        (
            AsyncBody::from_reader(
                futures::stream::iter([Err::<Vec<u8>, _>(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset",
                ))])
                .into_async_read(),
            ),
            "read",
        ),
    ];
    for (body, expected_kind) in bodies {
        let body = Mutex::new(Some(body));
        let client = FakeHttpClient::create(move |_| {
            let body = body.lock().expect("body lock").take().expect("one request");
            async move { Ok(Response::builder().status(200).body(body)?) }
        });
        let request = serde_json::from_value(json!({
            "model": "custom/model",
            "messages": [],
            "stream": true
        }))
        .expect("有效的聊天补全请求");
        let error = block_on(async {
            stream_completion(
                client.as_ref(),
                "兼容提供商",
                "https://example.com/v1",
                "secret",
                request,
                &CustomHeaders::default(),
            )
            .await
            .expect("流式请求")
            .next()
            .await
            .expect("stream error event")
            .expect_err("invalid response should fail")
        });
        let kind = match error {
            LanguageModelCompletionError::DeserializeResponse { .. } => "decode",
            LanguageModelCompletionError::ApiReadResponseError { error, .. }
                if error.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                "read"
            }
            error => panic!("unexpected stream error: {error:?}"),
        };
        assert_eq!(kind, expected_kind);
    }
}

#[test]
fn transport_preserves_typed_send_and_deserialization_errors() {
    let client = FakeHttpClient::create(|_| async move { Err(anyhow!("网络不可用")) });
    let error = block_on(non_streaming_chat_completion(
        client.as_ref(),
        "兼容提供商",
        "https://example.com/v1",
        "secret",
        &CustomHeaders::default(),
        &json!({"model": "custom/model"}),
    ))
    .expect_err("发送错误");
    assert!(matches!(
        error,
        RequestError::HttpSend { provider, host, .. }
            if provider == "兼容提供商" && host == "example.com"
    ));

    let client = FakeHttpClient::create(|_| async move {
        Ok(Response::builder()
            .status(200)
            .body(AsyncBody::from("not JSON"))?)
    });
    let error = block_on(non_streaming_chat_completion(
        client.as_ref(),
        "兼容提供商",
        "https://example.com/v1",
        "secret",
        &CustomHeaders::default(),
        &json!({"model": "custom/model"}),
    ))
    .expect_err("反序列化错误");
    assert!(matches!(
        error,
        RequestError::DeserializeResponse { provider, .. }
            if provider == "兼容提供商"
    ));
}

#[test]
fn non_streaming_transport_supports_custom_envelopes_and_provider_errors() {
    let client = FakeHttpClient::create(|request| async move {
        assert_eq!(request.headers()["x-compatible-provider"], "enabled");
        Ok(Response::builder()
            .status(200)
            .body(AsyncBody::from(r#"{"result":"ok"}"#))?)
    });
    let extra_headers = CustomHeaders::new(vec![(
        HeaderName::from_static("x-compatible-provider"),
        HeaderValue::from_static("enabled"),
    )]);
    let response = block_on(non_streaming_chat_completion(
        client.as_ref(),
        "兼容提供商",
        "https://example.com/v1",
        "secret",
        &extra_headers,
        &json!({"model": "custom/model", "custom_option": "value"}),
    ))
    .expect("非流式请求");
    assert_eq!(response, json!({"result": "ok"}));

    let client = FakeHttpClient::create(|_| async move {
        Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(AsyncBody::from("invalid custom option"))?)
    });
    let error = block_on(non_streaming_chat_completion(
        client.as_ref(),
        "兼容提供商",
        "https://example.com/v1",
        "secret",
        &CustomHeaders::default(),
        &json!({"model": "custom/model"}),
    ))
    .expect_err("提供商错误");
    match error {
        RequestError::HttpResponseError {
            provider,
            status_code,
            body,
            ..
        } => {
            assert_eq!(provider, "兼容提供商");
            assert_eq!(status_code, StatusCode::BAD_REQUEST);
            assert_eq!(body, "invalid custom option");
        }
        error => panic!("意外的传输错误:{error}"),
    }
}
