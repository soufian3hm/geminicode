//! Flight recorder: a plain, AI-free log of everything that happens in the app.
//!
//! Every `UiEvent` the app emits (build phases, tool calls and results, terminal output, errors,
//! rate limits, browser state...), every prompt sent to Gemini and its full reply, every agent-turn
//! failure, and every UI interaction the front-end reports (clicks, copy, paste, sends) is appended
//! as one JSON object per line to `~/.geminicode/logs/events-YYYY-MM-DD.jsonl`.
//!
//! Writes go through an unbounded channel to a single writer task, so logging never blocks callers.

use crate::state::{AppState, UiEvent};
use chrono::Utc;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc};

static SINK: OnceLock<mpsc::UnboundedSender<Value>> = OnceLock::new();

/// Longest string kept per field; longer values are cut and marked with their original length.
const MAX_FIELD_CHARS: usize = 60_000;

pub fn logs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// Writes one record. Safe to call from anywhere, before or after `start`; a no-op before it.
pub fn record(kind: &str, data: Value) {
    if let Some(tx) = SINK.get() {
        let _ = tx.send(json!({ "ts": Utc::now().to_rfc3339(), "kind": kind, "data": clip(data) }));
    }
}

fn clip(v: Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > MAX_FIELD_CHARS => {
            let total = s.chars().count();
            let head: String = s.chars().take(MAX_FIELD_CHARS).collect();
            Value::String(format!("{head}…[cut, {total} chars total]"))
        }
        Value::Array(a) => Value::Array(a.into_iter().map(clip).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, clip(v))).collect()),
        other => other,
    }
}

/// Converts an app event into a log record. Streaming deltas carry the whole text so far on every
/// token, so only their sizes are kept; the final text arrives in `assistant_message_complete`.
fn event_record(ev: &UiEvent) -> Value {
    match ev {
        UiEvent::StreamDelta { chat_id, message_id, delta, full_text } => json!({
            "type": "stream_delta",
            "chat_id": chat_id,
            "message_id": message_id,
            "delta_chars": delta.chars().count(),
            "total_chars": full_text.chars().count(),
        }),
        other => serde_json::to_value(other).unwrap_or_else(|e| json!({ "unserializable": e.to_string() })),
    }
}

/// Starts the writer and the event subscriber. Call once, inside the Tokio runtime.
pub fn start(state: &Arc<AppState>) {
    let dir = logs_dir(&state.data_dir);
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    if SINK.set(tx).is_err() {
        return;
    }

    tokio::spawn(async move {
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!("event log disabled: cannot create {}: {e}", dir.display());
            return;
        }
        let mut current_day = String::new();
        let mut file: Option<tokio::fs::File> = None;
        while let Some(rec) = rx.recv().await {
            let day = Utc::now().format("%Y-%m-%d").to_string();
            if day != current_day || file.is_none() {
                let path = dir.join(format!("events-{day}.jsonl"));
                file = tokio::fs::OpenOptions::new().create(true).append(true).open(&path).await.ok();
                current_day = day;
            }
            if let Some(f) = file.as_mut() {
                let mut line = rec.to_string();
                line.push('\n');
                if f.write_all(line.as_bytes()).await.is_err() {
                    file = None;
                }
            }
        }
    });

    record("app_start", json!({ "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id() }));

    let mut events = state.events_tx.subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(ev) => record("event", event_record(&ev)),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    record("log_gap", json!({ "missed_events": n }))
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_long_strings_only() {
        let long = "x".repeat(MAX_FIELD_CHARS + 5);
        let out = clip(json!({ "a": long, "b": "short" }));
        assert!(out["a"].as_str().unwrap().ends_with("chars total]"));
        assert_eq!(out["b"], "short");
    }

    #[test]
    fn stream_deltas_keep_sizes_not_text() {
        let ev = UiEvent::StreamDelta {
            chat_id: "c".into(),
            message_id: "m".into(),
            delta: "ab".into(),
            full_text: "abcd".into(),
        };
        let v = event_record(&ev);
        assert_eq!(v["delta_chars"], 2);
        assert_eq!(v["total_chars"], 4);
        assert!(v.get("full_text").is_none());
    }
}
