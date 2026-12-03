//! Structured logging: one JSON object per line.
//!
//! ```ignore
//! logger::info("Mailgun event", json!({ "event": event, "recipient": recipient }));
//! logger::error_with("Route handler error", json!({ "path": path }), &error);
//! ```

use std::fmt::Display;

use serde_json::{json, Map, Value};

use crate::env;
use crate::js;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

fn threshold() -> Level {
    match env::var("LOG_LEVEL").map(|v| v.to_lowercase()).as_deref() {
        Some("debug") => Level::Debug,
        Some("info") => Level::Info,
        Some("warn") => Level::Warn,
        Some("error") => Level::Error,
        _ => Level::Info,
    }
}

fn non_empty_context(context: Value) -> Option<Map<String, Value>> {
    match context {
        Value::Object(map) if !map.is_empty() => Some(map),
        _ => None,
    }
}

fn emit(level: Level, message: &str, context: Value, error: Option<&dyn Display>) {
    if level < threshold() {
        return;
    }
    let mut entry = Map::new();
    entry.insert("timestamp".into(), json!(js::iso_string(&chrono::Utc::now())));
    entry.insert("level".into(), json!(level.name()));
    entry.insert("message".into(), json!(message));
    if let Some(context) = non_empty_context(context) {
        entry.insert("context".into(), Value::Object(context));
    }
    if let Some(error) = error {
        entry.insert("error".into(), json!({ "message": error.to_string() }));
    }
    let line = Value::Object(entry).to_string();

    if level >= Level::Warn {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

pub fn debug(message: impl AsRef<str>, context: Value) {
    emit(Level::Debug, message.as_ref(), context, None);
}

pub fn info(message: impl AsRef<str>, context: Value) {
    emit(Level::Info, message.as_ref(), context, None);
}

pub fn warn(message: impl AsRef<str>, context: Value) {
    emit(Level::Warn, message.as_ref(), context, None);
}

pub fn warn_with(message: impl AsRef<str>, context: Value, error: &dyn Display) {
    emit(Level::Warn, message.as_ref(), context, Some(error));
}

pub fn error(message: impl AsRef<str>, context: Value) {
    emit(Level::Error, message.as_ref(), context, None);
}

pub fn error_with(message: impl AsRef<str>, context: Value, error: &dyn Display) {
    emit(Level::Error, message.as_ref(), context, Some(error));
}
