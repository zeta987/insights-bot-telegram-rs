//! Replay model fixtures like Go 91184ab's streamChatCompletions.

use std::fmt::Write;

use serde_json::{Value, json};
use wiremock::ResponseTemplate;

pub fn body(completion: &Value) -> String {
    let mut stream = String::new();
    let mut emit = |choices: Value, usage: Option<&Value>| {
        let mut chunk = json!({
            "id": completion["id"],
            "object": "chat.completion.chunk",
            "created": completion["created"],
            "model": completion["model"],
            "choices": choices,
        });
        if let Some(usage) = usage {
            chunk["usage"] = usage.clone();
        }
        writeln!(stream, "data: {chunk}\n").unwrap();
    };

    for choice in completion["choices"]
        .as_array()
        .expect("completion choices")
    {
        let index = &choice["index"];
        let text = choice["message"]["content"].as_str().expect("choice text");
        let middle = text
            .char_indices()
            .nth(text.chars().count() / 2)
            .map_or(0, |(byte, _)| byte);
        let (first, second) = text.split_at(middle);
        emit(
            json!([{
                "index": index, "delta": {"role": "assistant", "content": first}, "finish_reason": null
            }]),
            None,
        );
        emit(
            json!([{
                "index": index, "delta": {"content": second}, "finish_reason": null
            }]),
            None,
        );
        emit(
            json!([{
                "index": index, "delta": {}, "finish_reason": choice["finish_reason"]
            }]),
            None,
        );
    }
    emit(json!([]), completion.get("usage"));
    stream.push_str("data: [DONE]\n\n");
    stream
}

pub fn response(completion: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body(&completion), "text/event-stream")
}
