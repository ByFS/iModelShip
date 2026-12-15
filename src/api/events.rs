//! SSE event stream: broadcasts runner events to connected clients.

use std::convert::Infallible;

use axum::extract::State;
use axum::response::sse::{Event as SseEvent, Sse};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::Stream;
use tokio_stream::StreamExt;

use crate::queue::runner::Event;
use crate::state::AppState;

fn render(ev: Event) -> (String, String) {
    match ev {
        Event::Progress {
            id,
            state,
            progress,
            speed,
        } => (
            "task".to_string(),
            format!(
                r#"{{"type":"task","id":{id},"state":"{}","progress":{progress},"speed":{speed}}}"#,
                state.as_str()
            ),
        ),
        Event::Log { id, line } => (
            "log".to_string(),
            format!(
                r#"{{"type":"log","id":{id},"line":{}}}"#,
                serde_json::to_string(&line).unwrap()
            ),
        ),
        Event::Finished { id, result } => (
            "task".to_string(),
            format!(
                r#"{{"type":"task","id":{id},"state":"done","result":"{}"}}"#,
                result.as_str()
            ),
        ),
        Event::Status { running, pending } => (
            "status".to_string(),
            format!(r#"{{"type":"status","running":{running},"pending":{pending}}}"#),
        ),
    }
}

/// Stream `queue::Event`s to the client as server-sent events.
pub async fn events(
    State(st): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = st.rx.resubscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| {
        let ev = msg.ok()?;
        let (name, data) = render(ev);
        Some(Ok::<SseEvent, Infallible>(
            SseEvent::default().event(name).data(data),
        ))
    });
    Sse::new(stream)
}
