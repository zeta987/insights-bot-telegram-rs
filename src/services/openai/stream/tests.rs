use super::{Decoder, StreamClient, upstream_message};
use crate::config::OpenAiConfig;
use async_openai::types::{
    ChatCompletionStreamOptions, CreateChatCompletionRequest, FinishReason, Role,
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const INCOMPLETE: &str = "chat completion stream ended before a finish reason was received";
const SECRET: &str = "synthetic-api-credential";
const PREFIX: &str = "/private-endpoint/v1";
const URL_PATH: &str = "/private-endpoint/v1/chat/completions";

fn settings(base: String) -> OpenAiConfig {
    OpenAiConfig {
        api_key: SECRET.into(),
        api_base: Some(base),
        model: "primary".into(),
        token_limit: None,
        recap_token_limit: None,
    }
}

fn request() -> CreateChatCompletionRequest {
    let mut request: CreateChatCompletionRequest = serde_json::from_value(json!({
        "model":"primary",
        "messages":[{"role":"user","content":"private prompt"}],
        "response_format":{"type":"json_object"}
    }))
    .unwrap();
    request.stream = Some(false);
    request.stream_options = Some(ChatCompletionStreamOptions {
        include_usage: false,
    });
    request
}

async fn endpoint(template: ResponseTemplate) -> (MockServer, StreamClient) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .respond_with(template)
        .expect(1)
        .mount(&server)
        .await;
    let client = StreamClient::new(&settings(format!("{}{PREFIX}", server.uri()))).unwrap();
    (server, client)
}

fn event(payload: Value) -> String {
    format!("data: {payload}\r\n\r\n")
}

fn stop() -> String {
    event(json!({"choices":[{"index":0,"finish_reason":"stop"}]}))
}

#[tokio::test]
async fn one_post_forces_stream_and_usage_and_preserves_the_prompt_and_schema() {
    let stream = event(json!({
        "id":"first","created":1,"model":"early","system_fingerprint":"early",
        "choices":[{"index":0,"delta":{"role":"assistant","content":"## 主"}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    })) + ": keep-alive\r\n\r\n"
        + &event(json!({
            "id":"final","created":1730000000,"model":"resolved","system_fingerprint":"fp",
            "choices":[{"index":0,"delta":{"content":"題\n\n- **重點** 🎉"},"finish_reason":null}]
        }))
        + &stop()
        + &event(json!({
            "id":"","created":0,"model":"","system_fingerprint":"","choices":[],
            "usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9}
        }))
        + "data: [DONE]\r\n\r\n";
    let (server, client) =
        endpoint(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")).await;
    let response = client.create(request()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["model"], "primary");
    assert_eq!(body["messages"][0]["content"], "private prompt");
    assert_eq!(body["response_format"]["type"], "json_object");
    assert_eq!(response.object, "chat.completion");
    assert_eq!(response.id, "final");
    assert_eq!(response.created, 1730000000);
    assert_eq!(response.model, "resolved");
    assert_eq!(response.system_fingerprint.as_deref(), Some("fp"));
    let usage = response.usage.unwrap();
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens
        ),
        (4, 5, 9)
    );
    assert_eq!(response.choices.len(), 1);
    let choice = &response.choices[0];
    assert_eq!(
        choice.message.content.as_deref(),
        Some("## 主題\n\n- **重點** 🎉")
    );
    assert_eq!(choice.message.role, Role::Assistant);
    assert_eq!(choice.finish_reason, Some(FinishReason::Stop));
}

#[test]
fn bytewise_utf8_and_interleaved_choices_finish_at_clean_eof_without_done() {
    let body = event(json!({"choices":[
        {"index":-1,"delta":{"content":"ignored"}},
        {"index":1,"delta":{"content":"漢"}},
        {"index":0,"delta":{"content":"😊"}}
    ]})) + &event(json!({"choices":[
        {"index":0,"delta":{"content":null},"finish_reason":"length"},
        {"index":1,"delta":{"content":"字"},"finish_reason":"stop"}
    ]}));
    let mut decoder = Decoder::default();
    for byte in body.as_bytes().chunks(1) {
        assert!(!decoder.feed(byte).unwrap());
    }
    let response = decoder.finish().unwrap();
    assert_eq!(response.choices.len(), 2);
    let first = &response.choices[0];
    assert_eq!(first.index, 0);
    assert_eq!(first.message.role, Role::Assistant);
    assert_eq!(first.message.content.as_deref(), Some("😊"));
    assert_eq!(first.finish_reason, Some(FinishReason::Length));
    assert_eq!(response.choices[1].index, 1);
    assert_eq!(response.choices[1].message.content.as_deref(), Some("漢字"));
}

#[test]
fn tool_deltas_append_both_names_and_arguments_and_handle_missing_indices() {
    let mut decoder = Decoder::default();
    for calls in [
        json!([
            {"index":0,"id":"call_1","type":"function","function":{"name":"rerender_","arguments":"{\"rendering\":"}},
            {"index":1,"id":"call_2","type":"function","function":{"name":"accept_description","arguments":"{\"description\":"}}
        ]),
        json!([
            {"index":0,"function":{"name":"image","arguments":"\"light_background\"}"}},
            {"function":{"arguments":"\"天\"}"}},
            {"id":"call_3","type":"function","function":{"name":"third","arguments":"{"}},
            {"function":{"arguments":"}"}}
        ]),
    ] {
        let data = event(json!({"choices":[{"delta":{"tool_calls":calls}}]}));
        decoder.feed(data.as_bytes()).unwrap();
    }
    let finish = event(json!({"choices":[{"finish_reason":"tool_calls"}]})) + "data: [DONE]\n\n";
    assert!(decoder.feed(finish.as_bytes()).unwrap());
    let response = decoder.finish().unwrap();
    assert_eq!(
        response.choices[0].finish_reason,
        Some(FinishReason::ToolCalls)
    );
    let calls = response.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(calls.len(), 3);
    for (call, (id, name, arguments)) in calls.iter().zip([
        (
            "call_1",
            "rerender_image",
            json!({"rendering":"light_background"}),
        ),
        ("call_2", "accept_description", json!({"description":"天"})),
        ("call_3", "third", json!({})),
    ]) {
        assert_eq!(call.id, id);
        assert_eq!(call.function.name, name);
        assert_eq!(
            serde_json::from_str::<Value>(&call.function.arguments).unwrap(),
            arguments
        );
    }
}

#[test]
fn stream_budget_counts_small_deltas_and_ignores_bytes_after_done() {
    // Simulate a nearly exhausted stream without allocating 64 MiB.
    let remaining = |bytes: usize| Decoder {
        received_bytes: 64 * 1024 * 1024 - bytes,
        ..Decoder::default()
    };
    let text = event(json!({"choices":[{"delta":{"content":"短"}}]}));
    let tool = event(json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"function":{"arguments":"fragment"}}
    ]}}]}));
    let mut limited = remaining(2 * (text.len() + tool.len()));
    for _ in 0..2 {
        assert!(!limited.feed(text.as_bytes()).unwrap());
        assert!(!limited.feed(tool.as_bytes()).unwrap());
    }
    assert!(limited.feed(b"d").is_err(), "reject the first excess byte");

    let mut overflow = Decoder {
        received_bytes: usize::MAX,
        ..Decoder::default()
    };
    assert!(overflow.feed(b"d").is_err());

    let stream = text + &stop() + "data: [DONE]\n";
    let mut combined = remaining(stream.len());
    let packet = stream + "data: ignored beyond the stream budget\n";
    assert!(combined.feed(packet.as_bytes()).unwrap());
    let complete = combined.finish().unwrap();
    assert_eq!(complete.choices[0].message.content.as_deref(), Some("短"));
}

#[test]
fn keepalive_limit_is_per_gap_and_allows_exactly_ten_thousand_lines() {
    let mut decoder = Decoder::default();
    decoder.feed(": ping\n\n".repeat(5_000).as_bytes()).unwrap();
    decoder
        .feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n")
        .unwrap();
    decoder.feed("\n".repeat(10_000).as_bytes()).unwrap();
    decoder.feed(stop().as_bytes()).unwrap();
    assert!(decoder.finish().is_ok());
    let mut excessive = Decoder::default();
    assert!(excessive.feed("\n".repeat(10_001).as_bytes()).is_err());
}

#[tokio::test]
async fn empty_sparse_or_unfinished_choices_fail_without_reposting() {
    for stream in [
        String::new(),
        "data: [DONE]\n\n".into(),
        event(json!({"choices":[{"delta":{"content":"private partial"}}]})),
        event(json!({"choices":[{"index":1,"finish_reason":"stop"}]})),
        stop() + &event(json!({"choices":[{"index":1,"finish_reason":""}]})) + "data: [DONE]\n\n",
    ] {
        let (server, client) =
            endpoint(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")).await;
        let error = client.create(request()).await.unwrap_err();
        assert_eq!(error.to_string(), INCOMPLETE);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

/// Go keeps both fields as plain strings. A compatible gateway may use words
/// that the SDK does not know, and its complete answer must still count.
#[tokio::test]
async fn unknown_finish_reasons_and_roles_complete_the_answer() {
    for (reason, expected) in [
        ("STOP", FinishReason::Stop),
        ("end_turn", FinishReason::Stop),
        ("MAX_TOKENS", FinishReason::Stop),
        ("length", FinishReason::Length),
    ] {
        let stream = event(json!({"choices":[{
            "index":0, "delta":{"role":"model","content":"answer"}
        }]}))
            + &event(json!({"choices":[{"index":0,"finish_reason":reason}]}));
        let (_server, client) =
            endpoint(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")).await;
        let response = client.create(request()).await.expect(reason);
        assert_eq!(response.choices[0].message.role, Role::Assistant);
        assert_eq!(
            response.choices[0].message.content.as_deref(),
            Some("answer")
        );
        assert_eq!(response.choices[0].finish_reason, Some(expected));
    }
}

/// The pinned Go client reads these without an error as well.
#[test]
fn an_empty_tool_type_a_large_timestamp_and_null_counters_are_accepted() {
    let data = event(json!({
        "created": 1_763_251_200_000_i64,
        "choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":"call","type":"","function":{"name":"view","arguments":"{}"}}
        ]},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":7,"completion_tokens":null,"total_tokens":null}
    }));
    let mut decoder = Decoder::default();
    decoder.feed(data.as_bytes()).unwrap();
    let response = decoder.finish().unwrap();
    let calls = response.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(calls[0].function.name, "view");
    let usage = response.usage.unwrap();
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens
        ),
        (7, 0, 0)
    );
}

#[test]
fn provider_usage_details_do_not_invalidate_a_finished_answer() {
    let mut decoder = Decoder::default();
    let answer = event(json!({
        "choices":[{"delta":{"content":"complete"},"finish_reason":"stop"}]
    }));
    decoder.feed(answer.as_bytes()).unwrap();
    let usage = event(json!({"choices":[], "usage":{
        "prompt_tokens":4, "completion_tokens":5, "total_tokens":9,
        "completion_tokens_details":{"reasoning_tokens":"3"}
    }}));
    decoder.feed(usage.as_bytes()).unwrap();
    let response = decoder.finish().unwrap();
    assert_eq!(
        response.choices[0].message.content.as_deref(),
        Some("complete")
    );
    let usage = response.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 4);
    assert_eq!(usage.completion_tokens, 5);
    assert_eq!(usage.total_tokens, 9);
}

#[test]
fn invalid_usage_counters_still_reject_a_finished_answer() {
    for usage in [
        json!({"prompt_tokens":"4"}),
        json!({"completion_tokens":-1}),
        json!({"total_tokens":4294967296_u64}),
        json!([4, 5, 9]),
    ] {
        let mut decoder = Decoder::default();
        decoder.feed(stop().as_bytes()).unwrap();
        let data = event(json!({"usage":usage}));
        let error = decoder.feed(data.as_bytes()).unwrap_err();
        assert_eq!(error.to_string(), "invalid chat completion usage");
    }
}

#[test]
fn malformed_data_and_hostile_indices_fail_without_allocating_sparse_vectors() {
    for data in [
        "data: {\"choices\":not_json}\n\n".into(),
        event(json!({"choices":[{"index":4294967295_u64,"finish_reason":"stop"}]})),
        event(json!({"choices":[{"delta":{"tool_calls":[{"index":4294967295_u64}]}}]})),
        event(json!({"choices":[{"delta":{"tool_calls":[{"index":-1}]}}]})),
    ] {
        let mut decoder = Decoder::default();
        let result = decoder.feed(data.as_bytes()).and_then(|_| decoder.finish());
        assert!(result.is_err());
    }
}

fn assert_redacted(error: &anyhow::Error) {
    for view in [
        format!("{error}"),
        format!("{error:?}"),
        format!("{error:#}"),
        format!("{error:#?}"),
    ] {
        for secret in [
            SECRET,
            PREFIX,
            "private prompt",
            "private partial",
            "private header",
            "upstream overloaded",
        ] {
            assert!(
                !view.contains(secret),
                "sensitive data in public error rendering"
            );
        }
    }
}

#[tokio::test]
async fn upstream_http_and_sse_messages_are_private_and_survive_error_context() {
    let message = format!("upstream overloaded {SECRET}");
    let payload = json!({"error":{"message":message,"type":"server_error"}});
    let partial = event(json!({"choices":[{"delta":{"content":"private partial"}}]}));
    for template in [
        ResponseTemplate::new(400).set_body_json(payload.clone()),
        ResponseTemplate::new(429).set_body_json(payload.clone()),
        ResponseTemplate::new(503).set_body_raw(message.clone(), "text/plain"),
        ResponseTemplate::new(200).set_body_raw(partial + &event(payload), "text/event-stream"),
    ] {
        let (server, client) =
            endpoint(template.insert_header("x-private", "private header")).await;
        let error = client
            .create(request())
            .await
            .unwrap_err()
            .context("model call failed");
        assert_redacted(&error);
        assert_eq!(upstream_message(&error), Some(message.as_str()));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn long_error_details_are_bounded_at_a_utf8_boundary() {
    let body = format!("upstream overloaded {}", "界".repeat(10_000));
    for template in [
        ResponseTemplate::new(400).set_body_json(json!({"error":{"message":body}})),
        ResponseTemplate::new(502).set_body_raw(body.repeat(3), "text/plain"),
    ] {
        let (_server, client) = endpoint(template).await;
        let error = client.create(request()).await.unwrap_err();
        let detail = upstream_message(&error).unwrap();
        assert!(detail.starts_with("upstream overloaded "));
        assert!(detail.len() <= 4096);
        assert_redacted(&error);
    }
}

#[tokio::test]
async fn redirects_are_rejected_before_a_second_endpoint_receives_any_request() {
    let target = MockServer::start().await;
    let destination = format!("{}/should-never-receive-credentials", target.uri());
    for status in [302, 307, 308] {
        let (server, client) =
            endpoint(ResponseTemplate::new(status).insert_header("location", destination.as_str()))
                .await;
        let error = client.create(request()).await.unwrap_err();
        assert_redacted(&error);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(target.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn request_construction_errors_do_not_expose_the_url_or_key() {
    let cfg = settings(format!("http://[invalid/{SECRET}{PREFIX}"));
    let error = match StreamClient::new(&cfg) {
        Ok(client) => client.create(request()).await.unwrap_err(),
        Err(error) => error,
    };
    assert_redacted(&error);
    assert_eq!(upstream_message(&error), None);
}
