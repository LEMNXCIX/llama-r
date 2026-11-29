use axum::response::IntoResponse;
use llama_r::api::chat_core::{engine_events_to_chat_stream, AppChatStream};
use llama_r::api::sse::chat_stream_to_sse;
use llama_r::domain::models::{ChatMessage, ChatStreamEvent};
use llama_r::error::AppError;
use llama_r::ports::engine::AgentRunEvent;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

fn sample_event(content: &str) -> ChatStreamEvent {
    ChatStreamEvent {
        model: "m".into(),
        created_at: "t".into(),
        message: ChatMessage {
            role: "assistant".into(),
            content: content.into(),
        },
        done: false,
        approval: None,
        tool: None,
    }
}

/// Collect the fully rendered SSE body. The helper sets a 15 s keep-alive, so
/// only explicit frames arrive before the stream ends.
async fn sse_body_text(stream: AppChatStream) -> String {
    let response = chat_stream_to_sse(stream).into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap(),
        "text/event-stream"
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[test]
fn chat_stream_event_without_tool_serializes_no_tool_key() {
    let ev = ChatStreamEvent {
        model: "m".into(),
        created_at: "t".into(),
        message: ChatMessage {
            role: "assistant".into(),
            content: "hi".into(),
        },
        done: false,
        approval: None,
        tool: None,
    };
    let json = serde_json::to_string(&ev).unwrap();
    assert!(!json.contains("\"tool\""), "{json}");
    assert!(!json.contains("\"approval\""), "{json}");
}

#[tokio::test]
async fn engine_events_map_tool_call_and_result_without_leaking_arguments() {
    let (tx, rx) = mpsc::channel(8);
    tx.send(AgentRunEvent::ToolCall {
        server_id: "srv".into(),
        tool_name: "search".into(),
        arguments: serde_json::json!({"q": "x", "api_key": "SECRET_VALUE"}),
    })
    .await
    .unwrap();
    tx.send(AgentRunEvent::ToolResult {
        server_id: "srv".into(),
        tool_name: "search".into(),
        is_error: false,
        preview: "hola".into(),
    })
    .await
    .unwrap();
    tx.send(AgentRunEvent::ToolCall {
        server_id: String::new(),
        tool_name: "local_echo".into(),
        arguments: serde_json::json!({"x": 1}),
    })
    .await
    .unwrap();
    tx.send(AgentRunEvent::Token {
        text: "final".into(),
    })
    .await
    .unwrap();
    drop(tx);

    let mut stream = engine_events_to_chat_stream("m".into(), rx);
    let mut events: Vec<ChatStreamEvent> = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("stream must not error"));
    }
    // No `Completed` is sent, so the mapper appends its usual trailing `done`
    // marker after the token (unchanged legacy behaviour).
    assert_eq!(events.len(), 5);

    // 0: MCP call — qualified name and hash only, never the raw arguments.
    let call = &events[0];
    assert_eq!(call.message.content, "");
    assert!(!call.done);
    let info = call.tool.as_ref().expect("ToolCall carries tool info");
    assert_eq!(info.kind, "call");
    assert_eq!(info.tool_name, "srv__search");
    assert!(info.is_error.is_none());
    let hash = info.args_hash.as_ref().expect("call carries an args hash");
    assert_eq!(hash.len(), 64);
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    let json = serde_json::to_string(call).unwrap();
    assert!(!json.contains("SECRET_VALUE"), "{json}");
    assert!(!json.contains("\"arguments\""), "{json}");
    assert!(!json.contains("\"approval\""), "{json}");

    // 1: result — is_error, no hash, no preview.
    let result = &events[1];
    assert_eq!(result.message.content, "");
    assert!(!result.done);
    let info = result.tool.as_ref().expect("ToolResult carries tool info");
    assert_eq!(info.kind, "result");
    assert_eq!(info.tool_name, "srv__search");
    assert_eq!(info.is_error, Some(false));
    assert!(info.args_hash.is_none());
    let json = serde_json::to_string(result).unwrap();
    assert!(!json.contains("preview"), "{json}");
    assert!(!json.contains("hola"), "{json}");

    // 2: local call — bare tool_name, no server prefix.
    let local = &events[2];
    let info = local
        .tool
        .as_ref()
        .expect("local ToolCall carries tool info");
    assert_eq!(info.kind, "call");
    assert_eq!(info.tool_name, "local_echo");
    assert!(!info.tool_name.contains("__"));
    assert!(info.args_hash.is_some());

    // 3: ordinary token — additive fields still absent (backward compatibility).
    let token = &events[3];
    assert_eq!(token.message.content, "final");
    assert!(!token.done);
    let json = serde_json::to_string(token).unwrap();
    assert!(!json.contains("\"tool\""), "{json}");
    assert!(!json.contains("\"approval\""), "{json}");
}

#[tokio::test]
async fn ok_events_are_plain_data_frames_for_legacy_clients() {
    let events = vec![Ok(sample_event("hola")), Ok(sample_event("mundo"))];
    let stream: AppChatStream = Box::pin(futures::stream::iter(events));
    let frames = sse_body_text(stream).await;

    // No custom event name: `EventSource.onmessage` (and any old SSE client)
    // still receives every frame as the default `message` event.
    assert!(frames.starts_with("data: "), "{frames}");
    assert!(!frames.contains("event:"), "{frames}");
    let lines: Vec<&str> = frames
        .lines()
        .filter(|line| line.starts_with("data: "))
        .collect();
    assert_eq!(lines.len(), 2, "{frames}");
    for (line, expected) in lines.iter().zip(["hola", "mundo"]) {
        let payload: ChatStreamEvent = serde_json::from_str(&line[6..]).unwrap();
        assert_eq!(payload.message.content, expected);
    }
}

#[tokio::test]
async fn errors_are_named_error_events_with_typed_code_and_no_raw_args() {
    let events = vec![Err(AppError::Validation(
        "invalid arguments for srv__search".into(),
    ))];
    let stream: AppChatStream = Box::pin(futures::stream::iter(events));
    let frames = sse_body_text(stream).await;

    assert!(frames.contains("event: error\n"), "{frames}");
    let data = frames
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("error frame carries a data field");
    let payload: serde_json::Value = serde_json::from_str(data).unwrap();
    // The whole typed error is exactly `{code, message}` — never a raw
    // arguments object or any other tool payload.
    assert_eq!(payload.as_object().unwrap().len(), 2, "{payload}");
    assert_eq!(payload["code"], "validation_error");
    assert_eq!(
        payload["message"],
        "Invalid input: invalid arguments for srv__search"
    );
    assert!(payload.get("arguments").is_none());
    assert!(payload.get("args").is_none());
    assert!(!frames.contains("\"arguments\""), "{frames}");
}

#[test]
fn sse_helper_enables_a_15_second_keep_alive() {
    let empty: Vec<Result<ChatStreamEvent, AppError>> = Vec::new();
    let stream: AppChatStream = Box::pin(futures::stream::iter(empty));
    let debug = format!("{:?}", chat_stream_to_sse(stream));
    assert!(debug.contains("keep_alive: Some"), "{debug}");
    assert!(debug.contains("max_interval: 15s"), "{debug}");
}
