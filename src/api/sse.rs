//! Server-Sent Event rendering for streaming chat responses.
//!
//! The HTTP status is part of the first frame: once a stream starts, the
//! response is `200 OK` and no later failure can turn it into a `4xx`/`5xx`.
//! Mid-stream failures are therefore reported as a named `error` event with a
//! typed `{"code", "message"}` payload. Ordinary events keep the default SSE
//! event name (no `event:` line), so legacy clients listening only on
//! `onmessage` still parse every data frame exactly as before.

use crate::api::chat_core::AppChatStream;
use crate::error::AppError;
use axum::response::sse::{Event, KeepAlive, Sse};
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio_stream::{Stream, StreamExt};

/// A quiet comment every 15 s keeps proxies and idle clients from closing a
/// turn that is still running (tool calls or a slow provider).
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Render a typed error as an SSE `error` event. Only the stable code and the
/// display message cross the wire — never raw tool arguments or other payload.
fn error_event(error: AppError) -> Event {
    Event::default()
        .event("error")
        .data(json!({"code": error.code(), "message": error.to_string()}).to_string())
}

/// Convert a chat stream into an SSE response body with keep-alives.
///
/// `Ok(ChatStreamEvent)` becomes a plain `data:` frame (no custom event name),
/// and `Err(AppError)` becomes an `event: error` frame carrying the typed code
/// and message. The stream is infallible after this mapping because an error
/// now travels *inside* a frame rather than aborting the HTTP body.
pub fn chat_stream_to_sse(
    stream: AppChatStream,
) -> Sse<impl Stream<Item = Result<Event, Infallible>> + Send + 'static> {
    let events = stream.map(|result| {
        Ok::<_, Infallible>(match result {
            Ok(event) => match serde_json::to_string(&event) {
                Ok(json) => Event::default().data(json),
                Err(error) => error_event(AppError::SerdeJson(error)),
            },
            Err(error) => error_event(error),
        })
    });

    Sse::new(events).keep_alive(KeepAlive::new().interval(KEEP_ALIVE_INTERVAL))
}
