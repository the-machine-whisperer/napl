use serde_json::{Map, Value};

const JSON_LIMIT: usize = 1024 * 1024;
const EVENT_LIMIT: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyMode {
    Json,
    Sse,
}

pub struct UsageCapture {
    mode: BodyMode,
    buffer: Vec<u8>,
    overflowed: bool,
    model: Option<String>,
    usage: Option<Map<String, Value>>,
}

pub fn body_mode(content_type: Option<&str>) -> BodyMode {
    match content_type {
        Some(value) if value.to_ascii_lowercase().contains("text/event-stream") => BodyMode::Sse,
        _ => BodyMode::Json,
    }
}

pub fn new_capture(mode: BodyMode) -> UsageCapture {
    UsageCapture {
        mode,
        buffer: Vec::new(),
        overflowed: false,
        model: None,
        usage: None,
    }
}

pub fn feed(capture: &mut UsageCapture, chunk: &[u8]) {
    match capture.mode {
        BodyMode::Json => feed_json(capture, chunk),
        BodyMode::Sse => feed_sse(capture, chunk),
    }
}

pub fn finish(capture: &mut UsageCapture) -> (Option<String>, Option<Value>) {
    if capture.mode == BodyMode::Json {
        read_json_body(capture);
    }
    let model = capture.model.take();
    let usage = capture.usage.take().map(Value::Object);
    capture.buffer = Vec::new();
    (model, usage)
}

fn feed_json(capture: &mut UsageCapture, chunk: &[u8]) {
    if capture.overflowed {
        return;
    }
    if capture.buffer.len() + chunk.len() > JSON_LIMIT {
        capture.overflowed = true;
        capture.buffer = Vec::new();
        return;
    }
    capture.buffer.extend_from_slice(chunk);
}

fn read_json_body(capture: &mut UsageCapture) {
    if capture.overflowed || capture.buffer.is_empty() {
        return;
    }
    let Ok(value) = serde_json::from_slice::<Value>(&capture.buffer) else {
        return;
    };
    take_model(capture, value.get("model"));
    take_usage(capture, value.get("usage"));
}

fn feed_sse(capture: &mut UsageCapture, chunk: &[u8]) {
    capture.buffer.extend_from_slice(chunk);
    while let Some(index) = capture.buffer.iter().position(|byte| *byte == b'\n') {
        let line: Vec<u8> = capture.buffer.drain(..=index).collect();
        read_event_line(capture, &line);
    }
    if capture.buffer.len() > EVENT_LIMIT {
        capture.buffer = Vec::new();
    }
}

fn read_event_line(capture: &mut UsageCapture, line: &[u8]) {
    let Ok(text) = std::str::from_utf8(line) else {
        return;
    };
    let text = text.trim_end_matches(['\n', '\r']);
    let Some(payload) = text.strip_prefix("data:") else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(payload.trim()) else {
        return;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            let message = value.get("message");
            take_model(capture, message.and_then(|message| message.get("model")));
            take_usage(capture, message.and_then(|message| message.get("usage")));
        }
        Some("message_delta") => {
            take_model(capture, value.get("model"));
            take_usage(capture, value.get("usage"));
        }
        _ => {}
    }
}

fn take_model(capture: &mut UsageCapture, value: Option<&Value>) {
    if let Some(model) = value.and_then(Value::as_str) {
        if !model.is_empty() {
            capture.model = Some(model.to_string());
        }
    }
}

fn take_usage(capture: &mut UsageCapture, value: Option<&Value>) {
    let Some(Value::Object(reported)) = value else {
        return;
    };
    let merged = capture.usage.get_or_insert_with(Map::new);
    for (key, entry) in reported {
        merged.insert(key.clone(), entry.clone());
    }
}
