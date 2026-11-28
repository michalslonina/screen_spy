use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

const DEFAULT_CAPACITY: usize = 800;

/// An in-memory tail of the process log, served to the control server on
/// request. Everything is still written to stderr (systemd/journald).
#[derive(Clone)]
pub struct LogBuffer {
    lines: Arc<Mutex<VecDeque<String>>>,
    capacity: usize,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            lines: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))),
            capacity: capacity.max(1),
        }
    }

    fn push_line(&self, line: String) {
        if line.trim().is_empty() {
            return;
        }
        let mut guard = self.lines.lock().unwrap();
        if guard.len() == self.capacity {
            guard.pop_front();
        }
        guard.push_back(line);
    }

    pub fn tail(&self, n: usize) -> Vec<String> {
        let guard = self.lines.lock().unwrap();
        let start = guard.len().saturating_sub(n);
        guard.iter().skip(start).cloned().collect()
    }
}

pub struct TeeWriter {
    buffer: LogBuffer,
    partial: String,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Journald/stderr first; the ring buffer is a convenience, not the
        // primary sink.
        let _ = io::stderr().write_all(buf);
        self.partial.push_str(&String::from_utf8_lossy(buf));
        while let Some(idx) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=idx).collect();
            self.buffer.push_line(line.trim_end().to_string());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.buffer.push_line(line.trim_end().to_string());
        }
        io::stderr().flush()
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.buffer.push_line(line.trim_end().to_string());
        }
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            buffer: self.clone(),
            partial: String::new(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn ring_keeps_newest_and_bounds() {
        let b = LogBuffer::new(4);
        for i in 0..10 {
            b.push_line(format!("line {i}"));
        }
        assert_eq!(b.tail(10), vec!["line 6", "line 7", "line 8", "line 9"]);
        assert_eq!(b.tail(2), vec!["line 8", "line 9"]);
    }

    #[cfg_attr(test, test)]
    fn tee_splits_lines() {
        let b = LogBuffer::new(8);
        let mut w = b.make_writer();
        w.write_all(b"one\ntwo\npartial").unwrap();
        drop(w);
        assert_eq!(b.tail(10), vec!["one", "two", "partial"]);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("ring_keeps_newest_and_bounds", ring_keeps_newest_and_bounds),
            ("tee_splits_lines", tee_splits_lines),
        ]
    }
}
