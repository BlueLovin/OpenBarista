//! Small shared helpers.

use std::time::Duration;

/// Minimum plausible wall-clock timestamp (2020-01-01T00:00:00Z).
///
/// Before SNTP syncs the RTC, SystemTime::now() on the ESP32 returns the
/// device uptime in seconds (a few hundred at most), which looks like a date
/// in early 1970 in the history UI. Any timestamp below this sentinel is
/// treated as "unsynced" and clamped to 0 so the UI shows "Unknown time"
/// rather than a nonsensical 1970 date.
pub const MIN_PLAUSIBLE_UNIX_TS: u64 = 1_577_836_800;

/// Clamps a raw UNIX timestamp: values before 2020 are treated as unsynced
/// and become 0.
pub fn plausible_unix_ts(raw: u64) -> u64 {
    if raw < MIN_PLAUSIBLE_UNIX_TS {
        0
    } else {
        raw
    }
}

/// Exponential reconnect backoff: `base` doubling per consecutive miss,
/// capped at `max`. Pure so the schedule is unit-testable; callers keep the
/// domain constants.
/// Shared by the main loop's shot recorder and the HTTP shot endpoints so
/// they cannot drift apart again.
pub fn unix_timestamp() -> u64 {
    plausible_unix_ts(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

/// Seconds since the start of the process (monotonic).
///
/// Used by both the health monitor (heartbeat) and the crash log (flush
/// throttle) so they share one clock instead of duplicating the boilerplate.
pub fn uptime_secs() -> u32 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    start.elapsed().as_secs() as u32
}

/// Escape a string for safe inclusion in a JSON string value.
///
/// Shared by every JSON endpoint (telemetry, logs, scale, provisioning…).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

pub fn backoff_delay(base: Duration, misses: u32, max: Duration) -> Duration {
    let shift = misses.min(6);
    Duration::from_secs(
        base.as_secs()
            .saturating_mul(1u64 << shift)
            .min(max.as_secs()),
    )
}

/// Minimal byte sink so [`ChunkWriter`] is testable with a plain `Vec<u8>`
/// on the host while also wrapping the device's HTTP `Response`, which
/// implements `embedded_svc::io::Write` rather than `std::io::Write`.
pub trait ByteWrite {
    /// Writes all bytes; `false` means the sink is broken.
    fn write_all_bytes(&mut self, buf: &[u8]) -> bool;
}

// Host builds: Vec<u8> as the test sink. On xtensa the blanket impl below
// already covers Vec via embedded-io's std support, so keep them exclusive.
#[cfg(not(target_arch = "xtensa"))]
impl ByteWrite for Vec<u8> {
    fn write_all_bytes(&mut self, buf: &[u8]) -> bool {
        self.extend_from_slice(buf);
        true
    }
}

// The device HTTP Response implements embedded_svc::io::Write (an
// xtensa-only dependency here), not std::io::Write.
#[cfg(target_arch = "xtensa")]
impl<T: embedded_svc::io::Write> ByteWrite for T {
    fn write_all_bytes(&mut self, buf: &[u8]) -> bool {
        embedded_svc::io::Write::write_all(self, buf).is_ok()
    }
}

/// Accumulates writes into a small buffer and flushes to the underlying
/// writer in large chunks.
///
/// Sending many tiny chunked writes over TCP interacts badly with
/// Nagle/delayed-ACK — measured ~8 ms stall per chunk on the ESP32, so a
/// 66-chunk log response took ~530 ms. Buffering to ~1 KB cuts that to a
/// handful of sends while keeping peak memory at `cap` bytes, which matters
/// on a heap where a BLE scan can squeeze free space to a few KB.
///
/// Writes are best-effort by design: once the underlying writer errors, the
/// connection is presumed dead, further data is dropped, and [`Self::failed`]
/// reports it. Callers must NOT return an error for a failed response write
/// on the device — the error path makes esp-idf-svc attempt a 500 over an
/// already-sent response and leaves the HTTP session in a bad state.
pub struct ChunkWriter<W: ByteWrite> {
    out: W,
    buf: Vec<u8>,
    cap: usize,
    failed: bool,
}

impl<W: ByteWrite> ChunkWriter<W> {
    pub fn new(out: W, cap: usize) -> Self {
        assert!(cap > 0, "buffer capacity must be non-zero");
        Self {
            out,
            buf: Vec::with_capacity(cap.min(1024)),
            cap,
            failed: false,
        }
    }

    /// Queues `data`, flushing the buffer first when the write would overflow
    /// it. A single `data` larger than `cap` is still buffered whole (the
    /// buffer transiently grows to its size); callers chunk big payloads if
    /// that matters.
    pub fn write(&mut self, data: &[u8]) {
        if self.failed {
            return;
        }
        if self.buf.len() + data.len() > self.cap {
            self.flush();
        }
        if self.failed {
            return;
        }
        self.buf.extend_from_slice(data);
    }

    pub fn write_str(&mut self, s: &str) {
        self.write(s.as_bytes());
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Sends any buffered bytes. Errors mark the writer failed (retrievable
    /// via [`Self::failed`]) rather than propagating — see the type docs.
    pub fn flush(&mut self) {
        if self.failed || self.buf.is_empty() {
            self.buf.clear();
            return;
        }
        if !self.out.write_all_bytes(&self.buf) {
            self.failed = true;
        }
        self.buf.clear();
    }

    /// Flushes any remainder. Call once when done.
    pub fn finish(&mut self) {
        self.flush();
    }

    /// Recovers the underlying writer (test convenience).
    pub fn into_inner(self) -> W {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every flush as a separate chunk so tests can assert exact
    /// flush boundaries.
    struct Recording(Vec<Vec<u8>>);
    impl ByteWrite for Recording {
        fn write_all_bytes(&mut self, buf: &[u8]) -> bool {
            self.0.push(buf.to_vec());
            true
        }
    }

    struct FailingWriter;
    impl ByteWrite for FailingWriter {
        fn write_all_bytes(&mut self, _buf: &[u8]) -> bool {
            false
        }
    }

    #[test]
    fn backoff_doubles_then_caps() {
        let base = Duration::from_secs(15);
        let max = Duration::from_secs(600);
        assert_eq!(backoff_delay(base, 0, max), Duration::from_secs(15));
        assert_eq!(backoff_delay(base, 1, max), Duration::from_secs(30));
        assert_eq!(backoff_delay(base, 2, max), Duration::from_secs(60));
        assert_eq!(backoff_delay(base, 3, max), Duration::from_secs(120));
        // Cap: 15s << 6 = 960s, clamped to 600s, and stays there.
        assert_eq!(backoff_delay(base, 6, max), max);
        assert_eq!(backoff_delay(base, u32::MAX, max), max);
    }

    #[test]
    fn chunk_writer_buffers_under_cap_and_flushes_once() {
        let mut w = ChunkWriter::new(Recording(vec![]), 64);
        w.write_str("hello ");
        w.write_str("world");
        w.finish();
        assert_eq!(w.into_inner().0, vec![b"hello world"]);
    }

    #[test]
    fn chunk_writer_flushes_at_cap_boundaries_in_order() {
        let mut w = ChunkWriter::new(Recording(vec![]), 8);
        w.write_str("1234");
        w.write_str("5678"); // exactly at cap: still buffered
        w.write_str("9"); // overflow: flushes "12345678" first
        w.write_str("0123456789abcdef"); // oversized piece buffered whole
        w.finish();
        // Three flushes: the overflow flush, the flushed "9" (it alone would
        // overflow with the next piece), then the oversized piece at finish.
        assert_eq!(
            w.into_inner().0,
            vec![
                b"12345678".to_vec(),
                b"9".to_vec(),
                b"0123456789abcdef".to_vec()
            ]
        );
    }

    #[test]
    fn chunk_writer_passes_oversized_write_through() {
        let mut w = ChunkWriter::new(Recording(vec![]), 4);
        w.write_str("abcdefgh"); // bigger than cap on its own
        w.finish();
        assert_eq!(w.into_inner().0, vec![b"abcdefgh"]);
    }

    #[test]
    fn chunk_writer_marks_failure_and_stops_writing() {
        let mut w = ChunkWriter::new(FailingWriter, 8);
        w.write_str("1234"); // buffered
        w.write_str("56789012"); // overflow -> flush("1234") fails
        assert!(w.failed());
        w.write_str("more data"); // must be dropped, not panic
        w.finish();
        assert!(w.failed());
    }

    #[test]
    fn chunk_writer_empty_finish_writes_nothing() {
        let mut w = ChunkWriter::new(Recording(vec![]), 8);
        w.finish();
        assert!(w.into_inner().0.is_empty());
    }

    #[test]
    fn unix_timestamp_is_plausible_or_zero() {
        let ts = plausible_unix_ts(MIN_PLAUSIBLE_UNIX_TS - 1);
        assert_eq!(ts, 0);
        assert_eq!(
            plausible_unix_ts(MIN_PLAUSIBLE_UNIX_TS),
            MIN_PLAUSIBLE_UNIX_TS
        );
        // Current wall clock (post-2020, or pre-sync zero) is always plausible.
        let now = unix_timestamp();
        assert!(now == 0 || now >= MIN_PLAUSIBLE_UNIX_TS);
    }
}
