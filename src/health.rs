//! Firmware health checks.
//!
//! Two complementary mechanisms:
//!
//! 1. **Hang monitor** — the main loop feeds a heartbeat every iteration
//!    (~50 ms). A monitor thread restarts the device if the heartbeat goes
//!    stale, which turns "machine hangs forever, must unplug" into
//!    "machine reboots itself and logs the incident". Paused while an OTA
//!    flash is in progress (flash erase stalls the main loop legitimately).
//!
//! 2. **OTA confirm** — with `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y` a
//!    freshly OTA-flashed image boots in "pending verify" state. Once the
//!    firmware has been alive and feeding its heartbeat for
//!    [`CONFIRM_AFTER`], the running slot is marked valid. If it instead
//!    crashes/reboots before that, the bootloader rolls back to the
//!    previous slot automatically.
//!
//! Known limitation: while the monitor is paused (OTA flash), a hang inside
//! the flash driver itself (e.g. corrupted flash) is not caught — the upload
//! client just times out. Considered acceptable; see
//! `docs/ota-and-crash-logging.md`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::util::uptime_secs;

/// How long the heartbeat may be silent before the monitor restarts the
/// device. Generous enough to ride out sensor/BLE hiccups.
pub const HANG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Monitor poll interval.
pub const MONITOR_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Uptime after which a freshly OTA-flipped slot is marked valid.
pub const CONFIRM_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

static LAST_FEED_SECS: AtomicU32 = AtomicU32::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);
static CONFIRMED: AtomicBool = AtomicBool::new(false);

/// Free-heap levels for the pressure guard. CALIBRATION: this build's
/// steady-state free heap is ~16 KB (ESP32 WiFi+BLE coexistence on a 320 KB
/// part) and HTTP serves fine at that level, so the thresholds must sit well
/// below it — a floor above steady state reboot-loops the device every boot.
pub const HEAP_WARN_FREE_BYTES: usize = 12_000;
/// Restart only below this AND only if it persists (see HEAP_LOW_STREAK).
/// A reboot reclaims whatever leaked; limping at a few KB means HTTP dies
/// while the main loop looks alive. High enough that the restart path
/// (panic print, crash-log NVS write) itself has memory.
pub const HEAP_REBOOT_FREE_BYTES: usize = 8_000;
/// Consecutive monitor samples (5 s apart) below the floor before restarting,
/// so one transient dip during a scan or OTA burst can't kill a healthy boot.
const HEAP_LOW_STREAK: u32 = 3;

static HEAP_WARNED: AtomicBool = AtomicBool::new(false);
static HEAP_LOW_STREAK_COUNT: AtomicU32 = AtomicU32::new(0);
static SAMPLES: AtomicU32 = AtomicU32::new(0);

/// Records a heartbeat. Call from the main loop.
pub fn feed() {
    LAST_FEED_SECS.store(uptime_secs(), Ordering::Relaxed);
}

/// Time since the last heartbeat.
pub fn stale_for() -> std::time::Duration {
    let last = LAST_FEED_SECS.load(Ordering::Relaxed);
    std::time::Duration::from_secs(uptime_secs().saturating_sub(last) as u64)
}

/// Suspends hang detection (e.g. during OTA flash, which stalls the main
/// loop while erasing flash sectors).
pub fn pause_hang_monitor() {
    PAUSED.store(true, Ordering::Relaxed);
}

/// Resumes hang detection.
pub fn resume_hang_monitor() {
    PAUSED.store(false, Ordering::Relaxed);
}

fn hang_monitor_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

/// Starts the hang-monitor thread. Call once at boot.
pub fn start_monitor() {
    // Start the stall window from *now* (see main.rs for why this is started
    // only after Wi-Fi provisioning completes).
    feed();
    std::thread::Builder::new()
        .name("health-monitor".into())
        // Generous stack: the monitor thread does format!, mutex locking,
        // println! and NVS writes; 4 KB proved too tight to trust.
        .stack_size(8192)
        .spawn(|| loop {
            std::thread::sleep(MONITOR_INTERVAL);
            if hang_monitor_paused() {
                continue;
            }
            check_heap();
            // Serial heap heartbeat: lets us watch memory trends during load
            // tests without adding HTTP traffic (which is itself suspect).
            SAMPLES.fetch_add(1, Ordering::Relaxed);
            if SAMPLES.load(Ordering::Relaxed).is_multiple_of(6) {
                println!(
                    "[health] heap: free={}B min={}B",
                    free_heap_bytes(),
                    min_free_heap_bytes()
                );
            }
            if stale_for() > HANG_TIMEOUT {
                // Non-blocking record/flush: if the main loop is stuck while
                // holding the ring lock, a blocking call would hang this
                // monitor too and the device would never restart itself —
                // exactly the "have to unplug it" failure this watchdog
                // exists to prevent. A lost log line is acceptable.
                crate::crash_log::try_record(&format!(
                    "health: main loop stalled for {}s, restarting",
                    stale_for().as_secs()
                ));
                crate::crash_log::try_flush();
                println!("[health] main loop stalled, restarting");
                restart_device();
            }
        })
        .expect("failed to spawn health monitor thread");
}

/// Heap-pressure guard. A slow leak anywhere (e.g. the BLE reconnect scan
/// path) starves LWIP long before anything crashes: HTTP starts serving
/// empty 200s while the main loop and heartbeat look perfectly alive, so the
/// hang monitor never fires. WARN once below [`HEAP_WARN_FREE_BYTES`];
/// restart below [`HEAP_REBOOT_FREE_BYTES`] so the device self-heals.
fn check_heap() {
    let free = free_heap_bytes();
    if free < HEAP_REBOOT_FREE_BYTES {
        // Persistent-low only: single samples can dip during BLE scans or
        // flash writes; restarting on those would boot-loop the device.
        let streak = HEAP_LOW_STREAK_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if streak >= HEAP_LOW_STREAK {
            crate::crash_log::try_record(&format!(
                "health: free heap {free}B below floor {HEAP_REBOOT_FREE_BYTES}B for {streak} samples, restarting to reclaim leaked memory"
            ));
            crate::crash_log::try_flush();
            println!("[health] free heap {free}B below floor, restarting");
            restart_device();
        }
    } else {
        HEAP_LOW_STREAK_COUNT.store(0, Ordering::Relaxed);
    }
    if free < HEAP_WARN_FREE_BYTES {
        if !HEAP_WARNED.swap(true, Ordering::Relaxed) {
            crate::crash_log::record(&format!("health: free heap low: {free}B"));
            println!("[health] WARNING: free heap low: {free}B");
        }
    } else {
        HEAP_WARNED.store(false, Ordering::Relaxed);
    }
}

#[cfg(target_arch = "xtensa")]
fn free_heap_bytes() -> usize {
    // Same counter /api/diagnostics reports, so thresholds line up with what
    // verify_device.sh asserts.
    unsafe { esp_idf_svc::sys::esp_get_free_heap_size() as usize }
}

#[cfg(target_arch = "xtensa")]
fn min_free_heap_bytes() -> usize {
    unsafe { esp_idf_svc::sys::esp_get_minimum_free_heap_size() as usize }
}

#[cfg(not(target_arch = "xtensa"))]
fn min_free_heap_bytes() -> usize {
    usize::MAX
}

#[cfg(not(target_arch = "xtensa"))]
fn free_heap_bytes() -> usize {
    usize::MAX
}

/// Marks the running OTA slot as valid once the firmware has proven itself
/// healthy (alive for [`CONFIRM_AFTER`] with a live heartbeat). No-op on
/// subsequent calls and on host builds.
pub fn confirm_running_slot_valid() {
    if CONFIRMED.load(Ordering::Relaxed) {
        return;
    }
    if u64::from(uptime_secs()) < CONFIRM_AFTER.as_secs() {
        return;
    }
    if stale_for() > HANG_TIMEOUT {
        // The heartbeat isn't trustworthy yet; don't confirm a sick firmware.
        return;
    }
    CONFIRMED.store(true, Ordering::Relaxed);
    confirm_impl();
}

#[cfg(target_arch = "xtensa")]
fn confirm_impl() {
    match crate::ota_flash::mark_running_slot_valid() {
        Ok(()) => {
            crate::crash_log::record("health: OTA slot confirmed valid");
            println!("[health] OTA slot confirmed valid");
        }
        Err(err) => {
            // Non-fatal: without rollback enabled this is a no-op anyway.
            println!("[health] failed to confirm OTA slot: {err:?}");
        }
    }
}

#[cfg(not(target_arch = "xtensa"))]
fn confirm_impl() {}

#[cfg(target_arch = "xtensa")]
fn restart_device() -> ! {
    unsafe { esp_idf_svc::sys::esp_restart() }
}

#[cfg(not(target_arch = "xtensa"))]
fn restart_device() -> ! {
    panic!("health monitor would restart the device now")
}
