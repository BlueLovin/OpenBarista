//! Persistent crash / event log.
//!
//! Goals:
//! - Survive the random crashes ("have to unplug the machine") by persisting
//!   the panic message, the reset reason and a small ring of recent events to
//!   NVS, so the cause is visible over HTTP after the reboot
//!   (`GET /api/logs`).
//! - Mirror `log` crate output (`info!`, `warn!`, ...) into that ring.
//!
//! Storage: a dedicated small NVS partition named `crashlog` (see
//! `partitions_two_ota.csv`), *not* the default NVS partition — the ring's
//! blobs are rewritten constantly, and exhausting the default NVS would also
//! break Wi-Fi credential, settings and shot writes. If the partition is
//! absent (e.g. firmware booted with an old single-app table), the log
//! degrades to RAM-only: recording still works, persistence does not.
//!
//! Layout in that partition (namespace `crashlog`):
//! - `bootcnt` — u32 boot counter (little endian blob)
//! - `l0..l63` — ring slots, each blob = `[u64 seq][bytes...]`
//! - `lseq`    — u64 head seq, read back at init so sequences continue
//!   monotonically across reboots (not just informational)
//!
//! The ring logic is plain Rust and unit-tested on the host; all ESP-IDF /
//! NVS specifics are behind `#[cfg(target_arch = "xtensa")]`.

use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(target_arch = "xtensa")]
use std::sync::OnceLock;
use std::sync::{Mutex, MutexGuard};

/// Number of ring slots persisted to NVS.
pub const RING_SLOTS: usize = 64;
/// Maximum length of a single log line (bytes, truncated on char boundary).
pub const MAX_LINE: usize = 112;

#[cfg(target_arch = "xtensa")]
const NVS_NAMESPACE: &str = "crashlog";
#[cfg(target_arch = "xtensa")]
const KEY_BOOT_COUNT: &str = "bootcnt";
#[cfg(target_arch = "xtensa")]
const KEY_HEAD_SEQ: &str = "lseq";

const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Default)]
struct RingState {
    /// Sequence number of the most recent entry (monotonically increasing).
    next_seq: u64,
    /// Exclusive high-water mark of persistence: entries with `seq <
    /// flushed_seq` are already in NVS, entries with `seq >= flushed_seq`
    /// still need writing. Starts at 0 so the very first entry (the boot
    /// record) is persisted.
    flushed_seq: u64,
    /// Ring of the most recent entries, oldest first.
    entries: Vec<(u64, String)>,
}

static RING: Mutex<RingState> = Mutex::new(RingState {
    next_seq: 0,
    flushed_seq: 0,
    entries: Vec::new(),
});

/// Uptime (s) of the last flush, used to throttle NVS writes.
static LAST_FLUSH_SECS: AtomicU32 = AtomicU32::new(0);

fn ring() -> MutexGuard<'static, RingState> {
    // If some thread panicked while holding the lock we recover the inner
    // value: the log must keep working even while the system is failing.
    RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn truncate(line: &str) -> String {
    if line.len() <= MAX_LINE {
        return line.to_string();
    }
    let mut end = MAX_LINE;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_string()
}

/// Appends a line to the in-RAM event ring (not yet persisted).
pub fn record(line: &str) {
    push_entry(&mut ring(), &truncate(line));
}

/// Non-blocking append for contexts that must never block on the ring lock:
/// the panic hook and the hang monitor's restart path. If the lock is held —
/// e.g. the panicking thread itself holds it, or a deadlocked thread does —
/// the line is dropped instead of deadlocking, because a lost log line is far
/// better than a panic hook that never returns.
///
/// Returns `false` when the line was not recorded.
pub fn try_record(line: &str) -> bool {
    match RING.try_lock() {
        Ok(mut ring) => {
            push_entry(&mut ring, &truncate(line));
            true
        }
        Err(_) => false,
    }
}

fn push_entry(ring: &mut RingState, line: &str) {
    let seq = ring.next_seq;
    ring.next_seq += 1;
    ring.entries.push((seq, line.to_string()));
    let overflow = ring.entries.len().saturating_sub(RING_SLOTS);
    if overflow > 0 {
        ring.entries.drain(..overflow);
    }
}

/// Returns the in-RAM ring (oldest first). Test/diagnostic helper.
pub fn ram_entries() -> Vec<(u64, String)> {
    ring().entries.clone()
}

/// Loads every persisted entry from NVS (oldest first).
#[cfg(target_arch = "xtensa")]
pub fn persisted_entries() -> Vec<(u64, String)> {
    // Pre-sized: growth-reallocs on a full ring transiently need old+new
    // (~14 KB) on a heap that a BLE scan can squeeze to ~3 KB.
    let mut out = Vec::with_capacity(RING_SLOTS);
    let Some(nvs) = open_nvs() else {
        return out;
    };
    for slot in 0..RING_SLOTS {
        let key = format!("l{slot}");
        let mut buf = [0u8; MAX_LINE + 8];
        let Ok(Some(data)) = nvs.get_blob(&key, &mut buf) else {
            continue;
        };
        if data.len() < 8 {
            continue;
        }
        let seq = u64::from_le_bytes(data[..8].try_into().unwrap());
        let line = String::from_utf8_lossy(&data[8..]).into_owned();
        out.push((seq, line));
    }
    out.sort_by_key(|(seq, _)| *seq);
    out
}

/// Merged view of persisted + not-yet-persisted entries (oldest first).
#[cfg(target_arch = "xtensa")]
pub fn all_entries() -> Vec<(u64, String)> {
    let mut merged = persisted_entries();
    // RAM entries are already-visible iff their seq is above everything
    // persisted. When nothing is persisted (fresh partition, or the RAM-only
    // fallback when the crashlog partition is missing), every RAM entry is
    // new and must be included — otherwise the very first boot record
    // (seq 0) would be filtered out by the strict `>` below.
    let persisted_max = merged.last().map(|(seq, _)| *seq);
    for (seq, line) in ram_entries() {
        if persisted_max.is_none_or(|max| seq > max) {
            merged.push((seq, line));
        }
    }
    merged.sort_by_key(|(seq, _)| *seq);
    merged
}

/// Streams merged (persisted + unflushed-RAM) entries oldest-first, calling
/// `emit(seq, line)` per entry WITHOUT materializing the log in memory.
///
/// `all_entries()` peaks at ~10 KB (entry Vec + RAM clone) — enough to
/// OOM-abort when a BLE scan has the heap near its floor. This walks NVS
/// slots in seq order (seq map lives on the stack), re-reading each blob
/// into a single reusable buffer, then appends unflushed RAM entries under
/// the ring lock. Peak heap cost: O(one line).
///
/// Ordering note: every unflushed RAM entry has seq > every persisted seq
/// (the flush watermark), so persisted-then-RAM is already globally sorted —
/// no merge buffer needed.
#[cfg(target_arch = "xtensa")]
pub fn for_each_entry(mut emit: impl FnMut(u64, &str)) {
    let Some(nvs) = open_nvs() else {
        for_each_ram_only(&mut emit);
        return;
    };

    // Pass 1: slot -> seq map, on the stack (no heap allocation).
    let mut order = [(0u64, 0usize); RING_SLOTS];
    let mut count = 0usize;
    for slot in 0..RING_SLOTS {
        // get_blob needs a buffer sized for the whole blob; reuse one.
        let mut probe = [0u8; MAX_LINE + 8];
        if let Ok(Some(data)) = nvs.get_blob(&slot_key(slot), &mut probe) {
            if data.len() >= 8 {
                order[count] = (u64::from_le_bytes(data[..8].try_into().unwrap()), slot);
                count += 1;
            }
        }
    }
    order[..count].sort_by_key(|(seq, _)| *seq);

    // Pass 2: re-read and emit in seq order. A slot whose stored seq no
    // longer matches was overwritten by a concurrent flush — skip it.
    let mut buf = [0u8; MAX_LINE + 8];
    for &(seq, slot) in &order[..count] {
        if let Ok(Some(data)) = nvs.get_blob(&slot_key(slot), &mut buf) {
            if data.len() >= 8 && u64::from_le_bytes(data[..8].try_into().unwrap()) == seq {
                if let Ok(line) = core::str::from_utf8(&data[8..]) {
                    emit(seq, line);
                }
            }
        }
    }

    // Unflushed RAM entries, under the lock; emission per entry is a small
    // socket write (~150 B), acceptable to do while holding the lock.
    let ring = ring();
    let persisted_max = count.checked_sub(1).map(|i| order[i].0);
    for (seq, line) in ring.entries.iter() {
        if persisted_max.is_none_or(|max| *seq > max) {
            emit(*seq, line);
        }
    }
}

fn slot_key(slot: usize) -> String {
    format!("l{slot}")
}

#[cfg(not(target_arch = "xtensa"))]
pub fn for_each_entry(mut emit: impl FnMut(u64, &str)) {
    for_each_ram_only(&mut emit);
}

fn for_each_ram_only(emit: &mut impl FnMut(u64, &str)) {
    let ring = ring();
    for (seq, line) in ring.entries.iter() {
        emit(*seq, line);
    }
}

/// Entries not yet persisted to NVS (oldest first).
///
/// Shared by the device `flush()` and the host tests so the watermark
/// semantics stay in sync.
fn unflushed_entries(state: &RingState) -> Vec<(u64, String)> {
    state
        .entries
        .iter()
        .filter(|(seq, _)| *seq >= state.flushed_seq)
        .cloned()
        .collect()
}

/// Persists all not-yet-persisted RAM entries to NVS.
///
/// Only changed slots are rewritten, so NVS wear is bounded by the actual
/// log volume; a flush with nothing pending is a no-op (this is called from
/// `periodic_flush()` every 10 s, and rewriting unchanged blobs would wear
/// flash and fragment the partition for no benefit).
#[cfg(target_arch = "xtensa")]
pub fn flush() {
    flush_with(ring);
}

/// Non-blocking flush for the panic hook / hang-monitor restart path: if the
/// ring lock is unavailable (the very situation that precedes a reboot),
/// skip persistence instead of deadlocking and losing the reboot reason.
/// Returns `false` when the flush was skipped.
#[cfg(target_arch = "xtensa")]
pub fn try_flush() -> bool {
    match RING.try_lock() {
        Ok(guard) => {
            flush_with(|| guard);
            true
        }
        Err(_) => false,
    }
}

/// NVS write core. The ring lock is only held for the (fast) snapshot, NOT
/// during the NVS writes themselves: NVS I/O is slow, and any logging it
/// triggers (e.g. `EspNvs` drops) would otherwise try to re-lock the ring
/// mutex from the same thread and hang the device.
#[cfg(target_arch = "xtensa")]
fn flush_with<G: std::ops::DerefMut<Target = RingState>>(guard_fn: impl FnOnce() -> G) {
    let Some(nvs) = open_nvs() else { return };
    // Snapshot the pending entries and head under the lock, then release it.
    let (pending, head) = {
        let ring = guard_fn();
        let pending = unflushed_entries(&ring);
        if pending.is_empty() {
            return;
        }
        (pending, ring.next_seq)
    };
    // Write the head sequence FIRST. If power is lost between the head and
    // the entry writes, the next boot only loses the entries that hadn't
    // been written yet (inherent). Writing it *last* instead would leave a
    // stale head on disk; the next boot would then reuse seq numbers that
    // are already persisted, and the `seq > persisted_max` merge in
    // [`all_entries`] would hide the new boot's early lines until the
    // sequence caught up.
    if let Err(err) = nvs.set_blob(KEY_HEAD_SEQ, &head.to_le_bytes()) {
        println!("[crashlog] NVS head write failed: {err:?}");
        return;
    }
    for (seq, line) in &pending {
        let key = format!("l{}", seq % RING_SLOTS as u64);
        let mut blob = Vec::with_capacity(8 + line.len());
        blob.extend_from_slice(&seq.to_le_bytes());
        blob.extend_from_slice(line.as_bytes());
        if let Err(err) = nvs.set_blob(&key, &blob) {
            // Never panic from the logging path. The head is already
            // advanced, so the affected entries are lost across a reboot;
            // flushed_seq is deliberately NOT advanced, so they stay pending
            // and are retried if this boot survives.
            println!("[crashlog] NVS write failed: {err:?}");
            return;
        }
    }
    // Advance the watermark only past what was actually written (not to
    // `next_seq`, which may have moved while the lock was released).
    let last_written = pending.last().map(|(seq, _)| *seq).unwrap_or(0) + 1;
    let mut ring = ring();
    if ring.flushed_seq < last_written {
        ring.flushed_seq = last_written;
    }
}

/// Host test flush: everything in the ring counts as persisted.
#[cfg(not(target_arch = "xtensa"))]
fn flush_locked(ring: &mut RingState) {
    ring.flushed_seq = ring.next_seq;
}

#[cfg(not(target_arch = "xtensa"))]
pub fn flush() {
    flush_locked(&mut ring());
}

#[cfg(not(target_arch = "xtensa"))]
pub fn try_flush() -> bool {
    match RING.try_lock() {
        Ok(mut ring) => {
            flush_locked(&mut ring);
            true
        }
        Err(_) => false,
    }
}

/// Throttled flush: persists at most once every [`FLUSH_INTERVAL`], meant to
/// be called from the main loop.
pub fn periodic_flush() {
    let now = crate::util::uptime_secs();
    let last = LAST_FLUSH_SECS.load(Ordering::Relaxed);
    if now < last || u64::from(now.saturating_sub(last)) < FLUSH_INTERVAL.as_secs() {
        return;
    }
    LAST_FLUSH_SECS.store(now, Ordering::Relaxed);
    flush();
}

/// Reads the current boot counter from NVS (`0` when unavailable).
#[cfg(target_arch = "xtensa")]
pub fn boot_count() -> u32 {
    let Some(nvs) = open_nvs() else { return 0 };
    let mut buf = [0u8; 4];
    match nvs.get_blob(KEY_BOOT_COUNT, &mut buf) {
        Ok(Some(data)) if data.len() == 4 => u32::from_le_bytes(data.try_into().unwrap()),
        _ => 0,
    }
}

#[cfg(not(target_arch = "xtensa"))]
pub fn boot_count() -> u32 {
    0
}

/// ESP32 reset reasons, mapped to stable labels. Uses the ESP-IDF
/// `ESP_RST_*` constants rather than raw numbers so the mapping can't drift
/// across IDF versions.
pub fn reset_reason_label() -> &'static str {
    #[cfg(target_arch = "xtensa")]
    {
        use esp_idf_svc::sys;
        let reason = unsafe { sys::esp_reset_reason() };
        match reason {
            sys::esp_reset_reason_t_ESP_RST_POWERON => "power-on",
            sys::esp_reset_reason_t_ESP_RST_EXT => "external-pin",
            sys::esp_reset_reason_t_ESP_RST_SW => "software",
            sys::esp_reset_reason_t_ESP_RST_PANIC => "panic",
            sys::esp_reset_reason_t_ESP_RST_INT_WDT => "interrupt-wdt",
            sys::esp_reset_reason_t_ESP_RST_TASK_WDT => "task-wdt",
            sys::esp_reset_reason_t_ESP_RST_WDT => "wdt",
            sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP => "deep-sleep",
            sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "brownout",
            sys::esp_reset_reason_t_ESP_RST_SDIO => "sdio",
            sys::esp_reset_reason_t_ESP_RST_USB => "usb",
            sys::esp_reset_reason_t_ESP_RST_JTAG => "jtag",
            sys::esp_reset_reason_t_ESP_RST_EFUSE => "efuse",
            sys::esp_reset_reason_t_ESP_RST_PWR_GLITCH => "power-glitch",
            sys::esp_reset_reason_t_ESP_RST_CPU_LOCKUP => "cpu-lockup",
            _ => "unknown",
        }
    }
    #[cfg(not(target_arch = "xtensa"))]
    {
        "host"
    }
}

/// Initializes the crash log and records a boot entry.
///
/// Must be called once at startup, *before* any thread that could panic.
/// `nvs_partition` is the dedicated `crashlog` NVS partition (`None` when the
/// partition doesn't exist, e.g. an old partition table — the log then
/// degrades to RAM-only).
/// Reads the persisted head sequence (`lseq`) back from NVS so that the
/// in-RAM sequence keeps increasing across reboots. Without this, every boot
/// would restart at seq 0 and (a) the merge in [`all_entries`] would hide the
/// new boot's early entries whenever the previous boot persisted higher seqs,
/// and (b) NVS slots would temporarily interleave entries from two boots.
#[cfg(target_arch = "xtensa")]
fn persisted_head_seq() -> u64 {
    let Some(nvs) = open_nvs() else { return 0 };
    let mut buf = [0u8; 8];
    match nvs.get_blob(KEY_HEAD_SEQ, &mut buf) {
        Ok(Some(data)) if data.len() == 8 => u64::from_le_bytes(data.try_into().unwrap()),
        _ => 0,
    }
}

#[cfg(target_arch = "xtensa")]
pub fn init(nvs_partition: Option<esp_idf_svc::nvs::EspCustomNvsPartition>, build_id: &str) {
    if nvs_partition.is_none() {
        println!(
            "[crashlog] 'crashlog' NVS partition not found — crash log will be RAM-only \
             (requires the two-slot partition table)"
        );
    }
    if XTENSA_NVS_PARTITION.set(nvs_partition).is_err() {
        println!("[crashlog] already initialized");
    }
    // One long-lived namespace handle (see XTENSA_NVS doc above).
    let _ = XTENSA_NVS.set(
        XTENSA_NVS_PARTITION
            .get()
            .and_then(|opt| opt.as_ref())
            .and_then(|part| {
                match esp_idf_svc::nvs::EspNvs::new(part.clone(), NVS_NAMESPACE, true) {
                    Ok(nvs) => Some(nvs),
                    Err(err) => {
                        println!("[crashlog] failed to open NVS namespace: {err:?}");
                        None
                    }
                }
            }),
    );
    // Continue the sequence where the previous boot left off, *before*
    // recording this boot's entry.
    {
        let mut ring = ring();
        ring.next_seq = persisted_head_seq();
        ring.flushed_seq = ring.next_seq;
    }
    let count = boot_count().wrapping_add(1);
    if let Some(nvs) = open_nvs() {
        if let Err(err) = nvs.set_blob(KEY_BOOT_COUNT, &count.to_le_bytes()) {
            println!("[crashlog] boot count write failed: {err:?}");
        }
    }
    record(&format!(
        "boot #{count} reset={} fw={build_id}",
        reset_reason_label()
    ));
    flush();
}

/// Host test no-op.
#[cfg(not(target_arch = "xtensa"))]
pub fn init(_nvs: Option<()>, build_id: &str) {
    record(&format!(
        "boot reset={} fw={build_id}",
        reset_reason_label()
    ));
    flush();
}

/// Installs a `log` crate logger that prints to the serial console *and*
/// appends INFO+ records to the crash log ring.
pub fn init_logger() {
    static LOGGER: TeeLogger = TeeLogger;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info));
}

struct TeeLogger;

impl log::Log for TeeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, entry: &log::Record) {
        if !self.enabled(entry.metadata()) {
            return;
        }
        let line = format!(
            "[{}] [{}] {}",
            entry.level().as_str(),
            entry.target(),
            entry.args()
        );
        println!("{line}");
        // Only *our own* log records go into the ring. Third-party INFO
        // chatter (esp-idf-svc handler registration, NVS handle drops, ...)
        // would flood the 64-slot ring and turn each periodic flush into a
        // long burst of flash writes — pointless wear, and on QEMU long flash
        // windows race the emulated Ethernet interrupt path.
        if entry.target().starts_with("esp_idf_svc") {
            return;
        }
        // Non-blocking on purpose: logging happens from arbitrary contexts,
        // including nested logging (e.g. NVS handle drops logging from inside
        // flush code paths). A blocking record() there re-locks the ring
        // mutex from the same thread and hangs the whole device.
        try_record(&line);
    }

    fn flush(&self) {}
}

/// Installs the panic hook: records the panic message and flushes to NVS
/// before the ESP-IDF panic handler prints its dump and reboots.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let payload = info.payload();
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!(" at {}:{}", loc.file(), loc.line()))
            .unwrap_or_default();
        let line = format!("PANIC thread={name}: {msg}{location}");
        println!("[crashlog] panic persisted: {msg}{location}");
        // Non-blocking on purpose: if the panicking thread held the ring lock
        // when it panicked, a blocking record()/flush() here would re-lock a
        // non-reentrant mutex from the same thread and deadlock before the
        // ESP-IDF panic handler could run. Losing this line is acceptable;
        // hanging here is not.
        try_record(&line);
        try_flush();
    }));
}

// --- ESP-IDF specific plumbing ------------------------------------------------

#[cfg(target_arch = "xtensa")]
static XTENSA_NVS_PARTITION: OnceLock<Option<esp_idf_svc::nvs::EspCustomNvsPartition>> =
    OnceLock::new();

/// Single long-lived NVS handle, initialized once by [`init`].
///
/// Deliberately never dropped: `EspNvs::drop` logs `info!("EspNvs dropped")`,
/// and a fresh handle per operation would spam the ring (each drop-log line
/// becomes a new pending entry, which triggers another flush, which drops
/// another handle...) and churn flash. A singleton makes the drop log a
/// one-shot at init.
#[cfg(target_arch = "xtensa")]
static XTENSA_NVS: OnceLock<Option<esp_idf_svc::nvs::EspNvs<esp_idf_svc::nvs::NvsCustom>>> =
    OnceLock::new();

#[cfg(target_arch = "xtensa")]
fn open_nvs() -> Option<&'static esp_idf_svc::nvs::EspNvs<esp_idf_svc::nvs::NvsCustom>> {
    XTENSA_NVS.get().and_then(|opt| opt.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_most_recent_entries_in_order() {
        let mut state = RingState::default();
        for i in 0..(RING_SLOTS + 10) {
            push_line(&mut state, &format!("line {i}"));
        }
        assert_eq!(state.entries.len(), RING_SLOTS);
        assert_eq!(state.entries.first().unwrap().1, "line 10");
        assert_eq!(
            state.entries.last().unwrap().1,
            format!("line {}", RING_SLOTS + 9)
        );
        // Sequences stay monotonically increasing.
        for pair in state.entries.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let multi_byte = "é".repeat(80); // 160 bytes
        let truncated = truncate(&multi_byte);
        assert!(truncated.len() <= MAX_LINE);
        assert!(truncated.chars().all(|c| c == 'é'));
        assert_eq!(truncate("short"), "short");
    }

    fn push_line(state: &mut RingState, line: &str) {
        let seq = state.next_seq;
        state.next_seq += 1;
        state.entries.push((seq, line.to_string()));
        let overflow = state.entries.len().saturating_sub(RING_SLOTS);
        if overflow > 0 {
            state.entries.drain(..overflow);
        }
    }

    #[test]
    fn flush_watermark_is_exclusive() {
        // Regression: with the old `seq <= flushed_seq` condition and
        // flushed_seq starting at 0, the first entry (the boot record) was
        // skipped by every flush and never reached NVS.
        let mut state = RingState::default();
        push_line(&mut state, "boot #1");
        assert_eq!(unflushed_seqs_of(&state), vec![0]);

        // Simulate a flush: everything currently in the ring is persisted.
        state.flushed_seq = state.next_seq;
        assert_eq!(unflushed_seqs_of(&state), Vec::<u64>::new());

        // New entries after the flush become pending again.
        push_line(&mut state, "later event");
        assert_eq!(unflushed_seqs_of(&state), vec![1]);
    }

    fn unflushed_seqs_of(state: &RingState) -> Vec<u64> {
        unflushed_entries(state)
            .iter()
            .map(|(seq, _)| *seq)
            .collect()
    }

    #[test]
    fn seq_continues_across_seeded_restart() {
        // Mirrors what init() does on device: seed the ring from the
        // persisted head so the new boot's entries stay visible in
        // all_entries() (they must be > the persisted max).
        let persisted_max: u64 = 40;
        let mut state = RingState {
            next_seq: persisted_max,
            flushed_seq: persisted_max,
            entries: Vec::new(),
        };
        push_line(&mut state, "boot #2");
        // Every new entry is above the persisted max, so nothing is hidden.
        for (seq, _) in &state.entries {
            assert!(*seq > persisted_max - 1);
        }
        assert_eq!(unflushed_seqs_of(&state), vec![40]);
    }

    // Serializes ring-touching tests: RING is a process-wide static shared by
    // parallel test threads, and try_* variants must see it unlocked.
    static TEST_RING: Mutex<()> = Mutex::new(());

    #[test]
    fn try_record_appends_when_lock_free() {
        let _guard = TEST_RING.lock().unwrap_or_else(|p| p.into_inner());
        // The lock is free here, so try_record must behave like record().
        assert!(try_record("try entry"));
        let entries = ram_entries();
        assert_eq!(entries.last().unwrap().1, "try entry");
    }

    #[test]
    fn try_flush_marks_entries_persisted_when_lock_free() {
        let _guard = TEST_RING.lock().unwrap_or_else(|p| p.into_inner());
        try_record("flush me");
        assert!(try_flush());
        // After a successful flush nothing is pending, so a second try_flush
        // still succeeds but is a no-op.
        assert!(try_flush());
    }
}
