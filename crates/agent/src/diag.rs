//! Bounded 32 KB in-memory diagnostic ring buffer.
//!
//! Design invariants:
//! - NEVER writes `.log` files or diagnostic dumps to disk.
//! - Hard byte cap of [`DIAG_BUFFER_MAX_BYTES`] (`32_768` bytes) with FIFO eviction of oldest
//!   entries.
//! - Supports extracting the last [`DIAG_COPY_MAX_EVENTS`] (`200`) events for the tray
//!   `Copy Diagnostic Buffer` action.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Hard maximum total UTF-8 payload size held in RAM (`32 KiB`).
pub const DIAG_BUFFER_MAX_BYTES: usize = 32 * 1024;

/// Maximum number of recent events copied by `Copy Diagnostic Buffer`.
pub const DIAG_COPY_MAX_EVENTS: usize = 200;

/// Maximum length of a single formatted diagnostic event line (guards against one huge error
/// evicting the entire ring buffer).
const MAX_SINGLE_EVENT_BYTES: usize = 1024;

/// Diagnostic event severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagLevel {
    Info,
    Warn,
    Error,
}

impl DiagLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Default)]
struct RingInner {
    events: VecDeque<String>,
    total_bytes: usize,
    seq: u64,
}

/// Thread-safe 32 KB in-memory diagnostic ring buffer (zero disk I/O).
#[derive(Debug)]
pub struct DiagnosticBuffer {
    max_bytes: usize,
    inner: Mutex<RingInner>,
}

impl Default for DiagnosticBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagnosticBuffer {
    /// Creates a new diagnostic ring buffer bounded to [`DIAG_BUFFER_MAX_BYTES`] (32 KiB).
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_bytes(DIAG_BUFFER_MAX_BYTES)
    }

    /// Creates a new diagnostic ring buffer with an explicit byte limit (useful for tests).
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(128),
            inner: Mutex::new(RingInner::default()),
        }
    }

    /// Appends a formatted event to the in-memory ring buffer, evicting oldest entries so the
    /// total retained byte footprint never exceeds `max_bytes`.
    pub fn record(&self, level: DiagLevel, component: &str, message: impl AsRef<str>) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);

        let sanitized_msg = sanitize_single_line(message.as_ref());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.seq = guard.seq.saturating_add(1);
        let seq = guard.seq;

        let mut line = format!(
            "[{ts_ms}] #{seq} {} [{}] {sanitized_msg}",
            level.as_str(),
            component
        );

        let cap = MAX_SINGLE_EVENT_BYTES.min(self.max_bytes.saturating_sub(1));
        if line.len() > cap {
            truncate_utf8_in_place(&mut line, cap);
        }

        // Account for `\n` separator per stored entry when enforcing the strict 32 KB ceiling.
        let entry_cost = line.len() + 1;
        while guard.total_bytes + entry_cost > self.max_bytes {
            if let Some(evicted) = guard.events.pop_front() {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted.len() + 1);
            } else {
                break;
            }
        }

        guard.total_bytes += entry_cost;
        guard.events.push_back(line);
    }

    /// Convenience helper for `INFO` events.
    pub fn info(&self, component: &str, message: impl AsRef<str>) {
        self.record(DiagLevel::Info, component, message);
    }

    /// Convenience helper for `WARN` events.
    pub fn warn(&self, component: &str, message: impl AsRef<str>) {
        self.record(DiagLevel::Warn, component, message);
    }

    /// Convenience helper for `ERROR` events.
    pub fn error(&self, component: &str, message: impl AsRef<str>) {
        self.record(DiagLevel::Error, component, message);
    }

    /// Returns up to the last `limit` events in chronological order.
    #[must_use]
    pub fn last_events(&self, limit: usize) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = guard.events.len();
        let skip = len.saturating_sub(limit);
        guard.events.iter().skip(skip).cloned().collect()
    }

    /// Formats the last [`DIAG_COPY_MAX_EVENTS`] (200) events for clipboard export.
    #[must_use]
    pub fn format_for_clipboard(&self) -> String {
        let events = self.last_events(DIAG_COPY_MAX_EVENTS);
        if events.is_empty() {
            return format!(
                "LyricSync Agent v{} — Diagnostic Buffer (0 events)",
                env!("CARGO_PKG_VERSION")
            );
        }
        events.join("\r\n")
    }

    /// Current total byte footprint held in the ring buffer (always `<= max_bytes`).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_bytes
    }

    /// Number of events currently retained in the ring buffer.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events
            .len()
    }

    /// Returns `true` when no events are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SINGLE_EVENT_BYTES));
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str("...");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_enforces_strict_32kb_cap_and_returns_last_200_events() {
        let buf = DiagnosticBuffer::new();
        for i in 0..1_000 {
            buf.info("test", format!("event number {i:04} with some padding text"));
            assert!(
                buf.byte_len() <= DIAG_BUFFER_MAX_BYTES,
                "byte_len {} exceeded 32 KB cap",
                buf.byte_len()
            );
        }

        let last_200 = buf.last_events(DIAG_COPY_MAX_EVENTS);
        assert_eq!(last_200.len(), 200);
        assert!(last_200.first().unwrap().contains("event number 0800"));
        assert!(last_200.last().unwrap().contains("event number 0999"));

        let clip = buf.format_for_clipboard();
        assert!(clip.contains("event number 0999"));
        assert!(!clip.contains("event number 0001"));
    }

    #[test]
    fn single_oversized_event_is_safely_truncated_on_utf8_boundary() {
        let buf = DiagnosticBuffer::with_max_bytes(256);
        let huge = "あ".repeat(500);
        buf.error("utf8", huge);
        assert!(buf.byte_len() <= 256);
        assert_eq!(buf.len(), 1);
        assert!(buf.last_events(1)[0].ends_with("..."));
    }
}
