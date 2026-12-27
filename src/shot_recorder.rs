use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::telemetry_feed::TelemetrySnapshot;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Minimum pressure (bar) to trigger shot start.
pub const SHOT_START_PRESSURE_BAR: f32 = 0.5;

/// Minimum temperature (°C) to trigger shot start.
/// Below this the machine is too cold to be pulling espresso.
pub const SHOT_START_TEMPERATURE_C: f32 = 70.0;

/// A shot is finalised after this much time below the start threshold.
const SHOT_END_DEBOUNCE_MS: u32 = 2_000;

/// Length of the pre-shot ring buffer (one entry per main-loop update).
/// At the intended 50 ms cadence this is 3 s of pre-shot history.
const PRE_SHOT_BUFFER_LEN: usize = 60;

/// Record one data point at least this often.
const RECORD_INTERVAL_MS: u32 = 250;

/// Decimation factor for pre-shot ring entries. At the intended 50 ms loop
/// cadence this yields one pre-shot point per RECORD_INTERVAL_MS.
const RECORD_DECIMATION: usize = 5;

/// Maximum number of points stored per shot (200 × 250 ms = 50 s).
pub const MAX_SHOT_POINTS: usize = 200;

/// Upper bound credited to a single update. Protects the timeline from a
/// huge jump after a long stall (e.g. an OTA flash blocking the loop).
const MAX_UPDATE_STEP_MS: u32 = 1_000;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotPoint {
    /// Milliseconds since shot start (including pre-shot).
    pub time_ms: u32,
    pub pressure_bar: f32,
    pub temperature_c: f32,
    pub weight_g: f32,
    pub flow_gps: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotRecord {
    pub id: u32,
    /// Unix timestamp (seconds). 0 when NTP has not synced yet.
    pub unix_timestamp: u64,
    pub points: Vec<ShotPoint>,
}

impl ShotRecord {
    /// Stream the detail response without a whole-shot JSON allocation.
    /// A 200-point response exceeds the free heap on Wi-Fi/BLE hardware;
    /// serializing one point at a time keeps the temporary allocation small.
    /// Transport failures are recorded by the sink, not returned as a second
    /// HTTP response (see ChunkWriter).
    pub fn write_json<W: crate::util::ByteWrite>(
        &self,
        sink: &mut crate::util::ChunkWriter<W>,
    ) -> serde_json::Result<()> {
        sink.write_str(&format!(
            "{{\"id\":{},\"unix_timestamp\":{},\"points\":[",
            self.id, self.unix_timestamp
        ));
        for (i, point) in self.points.iter().enumerate() {
            if sink.failed() {
                return Ok(());
            }
            if i > 0 {
                sink.write_str(",");
            }
            sink.write_str(&serde_json::to_string(point)?);
        }
        sink.write_str("]}");
        sink.finish();
        Ok(())
    }

    pub fn to_summary(&self) -> ShotSummary {
        let duration_ms = self.points.last().map(|p| p.time_ms).unwrap_or(0);

        let pressures: Vec<f32> = self
            .points
            .iter()
            .map(|p| p.pressure_bar)
            .filter(|v| v.is_finite())
            .collect();
        let max_pressure_bar = pressures.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let max_pressure_bar = if max_pressure_bar.is_finite() {
            max_pressure_bar
        } else {
            0.0
        };

        let temps: Vec<f32> = self
            .points
            .iter()
            .map(|p| p.temperature_c)
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        let avg_temperature_c = if temps.is_empty() {
            0.0
        } else {
            temps.iter().sum::<f32>() / temps.len() as f32
        };

        // Yield = last weight − first weight (delta from when shot started).
        let first_weight = self.points.first().map(|p| p.weight_g).unwrap_or(0.0);
        let last_weight = self.points.last().map(|p| p.weight_g).unwrap_or(0.0);
        let yield_g = (last_weight - first_weight).max(0.0);

        let flows: Vec<f32> = self
            .points
            .iter()
            .map(|p| p.flow_gps)
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        let avg_flow_gps = if flows.is_empty() {
            0.0
        } else {
            flows.iter().sum::<f32>() / flows.len() as f32
        };

        ShotSummary {
            id: self.id,
            unix_timestamp: self.unix_timestamp,
            duration_ms,
            max_pressure_bar,
            avg_temperature_c,
            yield_g,
            avg_flow_gps,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotSummary {
    pub id: u32,
    pub unix_timestamp: u64,
    pub duration_ms: u32,
    pub max_pressure_bar: f32,
    pub avg_temperature_c: f32,
    pub yield_g: f32,
    pub avg_flow_gps: f32,
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

enum RecorderState {
    Idle,
    /// Entered after a manual `finalize()` while the signal is still above the
    /// auto-start threshold.  Auto-detection is suppressed until pressure/
    /// temperature drop below the threshold, preventing an immediate re-start
    /// of a new shot when the user presses Stop mid-extraction.
    Cooldown,
    Recording {
        points: Vec<ShotPoint>,
        /// Recorder-clock time of the timeline origin (the oldest kept
        /// pre-shot sample). Point `time_ms` values are relative to this.
        origin_ms: u64,
        /// Recorder-clock time the most recent point was recorded at.
        last_point_ms: u64,
        /// Recorder-clock time the signal first dropped below the auto-stop
        /// threshold. `None` while above threshold. The shot is finalised
        /// once the signal has been below for `SHOT_END_DEBOUNCE_MS`.
        below_since_ms: Option<u64>,
        start_unix_ts: u64,
        shot_id: u32,
    },
}

// ---------------------------------------------------------------------------
// ShotRecorder
// ---------------------------------------------------------------------------

pub struct ShotRecorder {
    /// Ring of (recorder-clock capture time, snapshot), oldest-first when
    /// full. Storing wall-clock capture times (instead of assuming a fixed
    /// 50 ms tick) keeps shot timing honest even when the main loop runs
    /// slower than intended.
    pre_buf: Vec<(u64, TelemetrySnapshot)>,
    pre_buf_pos: usize,
    pre_buf_filled: usize,
    /// Monotonic recorder clock, advanced by the measured elapsed time of
    /// each `update()` call.
    now_ms: u64,
    state: RecorderState,
    next_id: u32,
}

pub type SharedShotRecorder = Arc<Mutex<ShotRecorder>>;

impl ShotRecorder {
    pub fn new() -> Self {
        // Initialise with a zeroed-out snapshot so the ring buffer is always
        // fully addressable without needing Option.
        let empty = TelemetrySnapshot {
            seq: 0,
            temperature_c: 0.0,
            pressure_bar: 0.0,
            pressure_psi: 0.0,
            scale_connected: false,
            weight_g: 0.0,
            flow_gps: 0.0,
            recording_active: false,
        };
        Self {
            pre_buf: vec![(0, empty); PRE_SHOT_BUFFER_LEN],
            pre_buf_pos: 0,
            pre_buf_filled: 0,
            now_ms: 0,
            state: RecorderState::Idle,
            next_id: 1,
        }
    }

    /// Called from the main loop after each sensor sample.
    ///
    /// `elapsed_ms` is the real time since the previous `update()` call; the
    /// recorder accumulates it into an internal clock instead of assuming a
    /// fixed tick, so recorded shot durations match wall-clock time even when
    /// the loop runs slower than its intended 50 ms cadence.
    ///
    /// Returns `Some(ShotRecord)` when a shot has been fully captured and is
    /// ready to be saved. Returns `None` in all other cases.
    pub fn update(
        &mut self,
        snap: &TelemetrySnapshot,
        unix_timestamp: u64,
        elapsed_ms: u32,
    ) -> Option<ShotRecord> {
        self.now_ms = self
            .now_ms
            .saturating_add(elapsed_ms.min(MAX_UPDATE_STEP_MS) as u64);
        let now = self.now_ms;

        // Always push into the pre-shot ring buffer.
        self.pre_buf[self.pre_buf_pos] = (now, *snap);
        self.pre_buf_pos = (self.pre_buf_pos + 1) % PRE_SHOT_BUFFER_LEN;
        if self.pre_buf_filled < PRE_SHOT_BUFFER_LEN {
            self.pre_buf_filled += 1;
        }

        let above_threshold = snap.pressure_bar >= SHOT_START_PRESSURE_BAR
            && snap.temperature_c >= SHOT_START_TEMPERATURE_C;

        // Use a temporary replacement to satisfy the borrow checker when
        // transitioning states.
        let current_state = std::mem::replace(&mut self.state, RecorderState::Idle);

        match current_state {
            RecorderState::Idle => {
                if above_threshold {
                    self.start_shot(snap, now, unix_timestamp);
                } else {
                    self.state = RecorderState::Idle;
                }
                None
            }
            // Suppress auto-detection until signal drops below threshold.
            RecorderState::Cooldown => {
                if !above_threshold {
                    self.state = RecorderState::Idle;
                } else {
                    self.state = RecorderState::Cooldown;
                }
                None
            }

            RecorderState::Recording {
                mut points,
                origin_ms,
                mut last_point_ms,
                below_since_ms,
                start_unix_ts,
                shot_id,
            } => {
                let below_since_ms = if above_threshold {
                    // Pressure came back — reset the debounce window.
                    None
                } else {
                    Some(below_since_ms.unwrap_or(now))
                };

                // Record a point whenever the sampling interval has elapsed
                // (including while below threshold, matching the old
                // debounce behaviour so the tail of the curve is captured).
                if points.is_empty() || now - last_point_ms >= RECORD_INTERVAL_MS as u64 {
                    // `as u32` saturates, so very long stalls can't wrap the timeline.
                    let t_ms = (now - origin_ms) as u32;
                    let point = snap_to_point(snap, t_ms);
                    if points.len() < MAX_SHOT_POINTS {
                        points.push(point);
                    } else {
                        // Buffer full (shot > 50 s): overwrite the tail so
                        // the recorded duration stays accurate.
                        *points.last_mut().expect("non-empty") = point;
                    }
                    last_point_ms = now;
                }

                let debounced_out =
                    below_since_ms.is_some_and(|below| now - below >= SHOT_END_DEBOUNCE_MS as u64);
                if debounced_out {
                    self.state = RecorderState::Idle;
                    Some(ShotRecord {
                        id: shot_id,
                        unix_timestamp: start_unix_ts,
                        points,
                    })
                } else {
                    self.state = RecorderState::Recording {
                        points,
                        origin_ms,
                        last_point_ms,
                        below_since_ms,
                        start_unix_ts,
                        shot_id,
                    };
                    None
                }
            }
        }
    }

    /// Immediately finalises whatever is currently being recorded and returns
    /// it. Used when the user manually stops a shot from the UI.
    ///
    /// Returns `None` if there is nothing in progress.
    pub fn finalize(&mut self) -> Option<ShotRecord> {
        // Replace with Cooldown to suppress auto-restart if signal is still
        // above threshold when the user manually stops.  Corrected to Idle
        // below if nothing was actually recording.
        let current = std::mem::replace(&mut self.state, RecorderState::Cooldown);
        match current {
            RecorderState::Recording {
                points,
                start_unix_ts,
                shot_id,
                ..
            } => {
                if points.is_empty() {
                    self.state = RecorderState::Idle;
                    None
                } else {
                    Some(ShotRecord {
                        id: shot_id,
                        unix_timestamp: start_unix_ts,
                        points,
                    })
                }
            }
            // Nothing was recording — no need for cooldown.
            RecorderState::Idle | RecorderState::Cooldown => {
                self.state = RecorderState::Idle;
                None
            }
        }
    }

    /// Returns `true` if a shot is currently being recorded or debouncing.
    pub fn is_active(&self) -> bool {
        // Cooldown is intentionally excluded: the shot has been finalised and
        // the UI should show idle even while auto-detection is suppressed.
        matches!(self.state, RecorderState::Recording { .. })
    }

    /// Manually starts recording regardless of current pressure.
    ///
    /// If recording is already in progress this is a no-op (the existing shot
    /// continues). Use [`finalize`] to stop it.
    pub fn force_start(&mut self, unix_timestamp: u64) {
        if self.is_active() {
            return;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.start_shot_at(self.now_ms, unix_timestamp, id);
    }

    /// Begins a new shot from the current pre-shot buffer contents. The live
    /// sample is already in the ring (the caller pushes before transitioning),
    /// so it is only appended if the decimated pre-shot points don't already
    /// include it.
    fn start_shot(&mut self, snap: &TelemetrySnapshot, now: u64, unix_timestamp: u64) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);

        let (mut points, origin_ms) = self.drain_pre_buf();
        // `as u32` saturates, so very long stalls can't wrap the timeline.
        let t_ms = (now - origin_ms) as u32;
        if points.last().is_none_or(|p| p.time_ms < t_ms) && points.len() < MAX_SHOT_POINTS {
            points.push(snap_to_point(snap, t_ms));
        }

        self.state = RecorderState::Recording {
            points,
            origin_ms,
            last_point_ms: now,
            below_since_ms: None,
            start_unix_ts: unix_timestamp,
            shot_id: id,
        };
    }

    /// Shared shot-start implementation for [`force_start`]: seeds the point
    /// list from the pre-shot ring and enters the `Recording` state. The most
    /// recent sample is already part of the ring, so no live point is added.
    fn start_shot_at(&mut self, now: u64, unix_timestamp: u64, id: u32) {
        let (points, origin_ms) = self.drain_pre_buf();
        self.state = RecorderState::Recording {
            points,
            origin_ms,
            last_point_ms: now,
            below_since_ms: None,
            start_unix_ts: unix_timestamp,
            shot_id: id,
        };
    }

    // Drain the pre-shot ring buffer into a Vec of ShotPoints decimated to
    // roughly one point per RECORD_INTERVAL_MS (at the intended 50 ms loop
    // cadence this is every 5th entry). Times are recorder-clock offsets from
    // the oldest kept entry, so they continue monotonically into the live
    // portion of the shot regardless of the loop's actual period.
    fn drain_pre_buf(&self) -> (Vec<ShotPoint>, u64) {
        let filled = self.pre_buf_filled;
        if filled == 0 {
            return (Vec::new(), self.now_ms);
        }

        // Walk the ring oldest-first.
        let start = if filled < PRE_SHOT_BUFFER_LEN {
            0
        } else {
            self.pre_buf_pos // oldest slot
        };
        let origin_ms = self.pre_buf[start].0;

        let mut out = Vec::new();
        for i in (0..filled).step_by(RECORD_DECIMATION) {
            let idx = (start + i) % PRE_SHOT_BUFFER_LEN;
            let (t_abs, snap) = &self.pre_buf[idx];
            out.push(ShotPoint {
                time_ms: (*t_abs - origin_ms) as u32, // saturating cast
                pressure_bar: snap.pressure_bar,
                temperature_c: snap.temperature_c,
                weight_g: snap.weight_g,
                flow_gps: snap.flow_gps,
            });
        }

        (out, origin_ms)
    }
}

impl Default for ShotRecorder {
    fn default() -> Self {
        Self::new()
    }
}

fn snap_to_point(snap: &TelemetrySnapshot, time_ms: u32) -> ShotPoint {
    ShotPoint {
        time_ms,
        pressure_bar: snap.pressure_bar,
        temperature_c: snap.temperature_c,
        weight_g: snap.weight_g,
        flow_gps: snap.flow_gps,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_snap(pressure_bar: f32) -> TelemetrySnapshot {
        make_snap_at_temp(pressure_bar, 93.0)
    }

    fn make_snap_at_temp(pressure_bar: f32, temperature_c: f32) -> TelemetrySnapshot {
        TelemetrySnapshot {
            seq: 0,
            temperature_c,
            pressure_bar,
            pressure_psi: pressure_bar * 14.5,
            scale_connected: false,
            weight_g: 0.0,
            flow_gps: 0.0,
            recording_active: false,
        }
    }

    #[test]
    fn streamed_shot_json_matches_serde_with_bounded_chunks() {
        struct BoundedSink(Vec<u8>);
        impl crate::util::ByteWrite for BoundedSink {
            fn write_all_bytes(&mut self, bytes: &[u8]) -> bool {
                assert!(bytes.len() <= 1024, "whole-shot JSON must not be buffered");
                self.0.extend_from_slice(bytes);
                true
            }
        }
        for count in [0, 1, 120, MAX_SHOT_POINTS] {
            for has_scale in [false, true] {
                let shot = ShotRecord {
                    id: u32::MAX,
                    unix_timestamp: u64::MAX,
                    points: (0..count)
                        .map(|i| ShotPoint {
                            time_ms: i as u32 * 250,
                            pressure_bar: 9.0,
                            temperature_c: if i == 0 { f32::NAN } else { 93.1 },
                            weight_g: if has_scale { i as f32 * 0.5 } else { 0.0 },
                            flow_gps: if has_scale { 1.2 } else { 0.0 },
                        })
                        .collect(),
                };
                let mut sink = crate::util::ChunkWriter::new(BoundedSink(Vec::new()), 1024);
                shot.write_json(&mut sink).unwrap();
                let output = sink.into_inner().0;
                let _: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(output, serde_json::to_vec(&shot).unwrap());
            }
        }
    }

    #[test]
    fn streamed_shot_json_stops_after_client_disconnect() {
        struct Disconnected(usize);
        impl crate::util::ByteWrite for Disconnected {
            fn write_all_bytes(&mut self, _: &[u8]) -> bool {
                self.0 += 1;
                false
            }
        }
        let shot = ShotRecord {
            id: 1,
            unix_timestamp: 0,
            points: vec![
                ShotPoint {
                    time_ms: 0,
                    pressure_bar: 9.0,
                    temperature_c: 93.0,
                    weight_g: 0.0,
                    flow_gps: 0.0,
                };
                MAX_SHOT_POINTS
            ],
        };
        let mut sink = crate::util::ChunkWriter::new(Disconnected(0), 1024);
        shot.write_json(&mut sink).unwrap();
        assert!(sink.failed());
        assert_eq!(sink.into_inner().0, 1);
    }

    #[test]
    fn cold_machine_does_not_start_shot() {
        let mut rec = ShotRecorder::new();
        // Pressure is above threshold but temperature is below 70 °C.
        for _ in 0..100 {
            let result = rec.update(&make_snap_at_temp(8.0, 45.0), 0, 50);
            assert!(result.is_none());
        }
        assert!(!rec.is_active());
    }

    #[test]
    fn warm_machine_starts_shot() {
        let mut rec = ShotRecorder::new();
        rec.update(&make_snap_at_temp(8.0, 69.9), 0, 50);
        assert!(!rec.is_active(), "should not start below 70 °C");
        rec.update(&make_snap_at_temp(8.0, 70.0), 0, 50);
        assert!(rec.is_active(), "should start at exactly 70 °C");
    }

    #[test]
    fn idle_below_threshold_stays_idle() {
        let mut rec = ShotRecorder::new();
        for _ in 0..100 {
            let result = rec.update(&make_snap(0.2), 0, 50);
            assert!(result.is_none());
        }
        assert!(!rec.is_active());
    }

    #[test]
    fn crossing_threshold_starts_recording() {
        let mut rec = ShotRecorder::new();
        rec.update(&make_snap(0.2), 0, 50);
        rec.update(&make_snap(0.6), 0, 50);
        assert!(rec.is_active());
    }

    #[test]
    fn debounce_finalises_shot() {
        let mut rec = ShotRecorder::new();
        // Start shot.
        for _ in 0..20 {
            rec.update(&make_snap(8.0), 1000, 50);
        }
        // Drop below threshold — shot should not finalise immediately.
        // SHOT_END_DEBOUNCE_MS = 2 s = 40 updates at 50 ms, finalising on the
        // update that completes the 2 s window.
        for i in 0..40 {
            let result = rec.update(&make_snap(0.1), 1000, 50);
            assert!(result.is_none(), "premature finalise at debounce tick {i}");
        }
        // 41st update below threshold (2 s elapsed) → finalised.
        let result = rec.update(&make_snap(0.1), 1000, 50);
        assert!(result.is_some());
        let shot = result.unwrap();
        assert!(shot.id > 0);
        assert!(!shot.points.is_empty());
        assert_eq!(shot.unix_timestamp, 1000);
    }

    #[test]
    fn debounce_resets_on_pressure_return() {
        let mut rec = ShotRecorder::new();
        for _ in 0..10 {
            rec.update(&make_snap(8.0), 0, 50);
        }
        // 30 ticks below (not enough to debounce).
        for _ in 0..30 {
            rec.update(&make_snap(0.0), 0, 50);
        }
        // Pressure comes back.
        rec.update(&make_snap(7.0), 0, 50);
        assert!(rec.is_active());
        // Now fully debounce.
        for _ in 0..(SHOT_END_DEBOUNCE_MS / 50) {
            rec.update(&make_snap(0.0), 0, 50);
        }
        // Should have finalised now (one extra tick to tip over).
        let mut got_shot = false;
        for _ in 0..5 {
            if rec.update(&make_snap(0.0), 0, 50).is_some() {
                got_shot = true;
                break;
            }
        }
        // After full debounce it should already have fired, check state.
        assert!(!rec.is_active() || got_shot);
    }

    #[test]
    fn pre_shot_buffer_prepended() {
        let mut rec = ShotRecorder::new();
        // Fill pre-buf with low pressure.
        for _ in 0..PRE_SHOT_BUFFER_LEN {
            rec.update(&make_snap(0.1), 0, 50);
        }
        // Trigger shot.
        rec.update(&make_snap(1.0), 1234, 50);
        assert!(rec.is_active());
        // Finalize immediately.
        let shot = rec.finalize().unwrap();
        // Should have pre-shot points.
        assert!(shot.points.len() > 1, "expected pre-shot points prepended");
    }

    #[test]
    fn finalize_returns_none_when_idle() {
        let mut rec = ShotRecorder::new();
        assert!(rec.finalize().is_none());
    }

    #[test]
    fn recorded_duration_tracks_wall_clock_on_slow_loop() {
        // Regression test: the hardware main loop historically took ~127 ms
        // per iteration (75 ms of MAX31865 one-shot sleeps + 50 ms delay +
        // work) while the recorder credited itself 50 ms per update tick —
        // a real 30 s shot was recorded as ~15 s. Simulate that slow loop.
        let mut rec = ShotRecorder::new();
        let dt_ms: u32 = 127;
        let mut t_ms = 0u32;
        // Machine idles below the start threshold.
        for _ in 0..20 {
            rec.update(&make_snap(0.1), 0, 50);
            t_ms += dt_ms;
        }
        // A 30 s shot at full pressure.
        while t_ms < 30_000 {
            rec.update(&make_snap(9.0), 1000, 127);
            t_ms += dt_ms;
        }
        let shot = rec.finalize().expect("shot should have been recording");
        let duration_ms = shot.to_summary().duration_ms;
        // duration_ms includes the pre-shot span (~3 s) by convention, so the
        // honest ceiling is ~33 s.
        assert!(
            (28_000..=34_500).contains(&duration_ms),
            "30 s shot recorded as {duration_ms} ms — recorder is losing time"
        );
    }

    #[test]
    fn finalize_returns_shot_mid_recording() {
        let mut rec = ShotRecorder::new();
        for _ in 0..10 {
            rec.update(&make_snap(8.0), 999, 50);
        }
        let shot = rec.finalize();
        assert!(shot.is_some());
        assert!(!rec.is_active());
    }

    #[test]
    fn point_timestamps_match_wall_clock_with_jitter() {
        // Loop cadence with realistic jitter around 50 ms; point timestamps
        // must track the simulated wall clock, not a fixed tick count.
        let mut rec = ShotRecorder::new();
        let mut t_ms = 0u32;
        for _ in 0..20 {
            rec.update(&make_snap(0.1), 0, 45);
            t_ms += 45;
        }
        rec.update(&make_snap(9.0), 0, 60); // shot starts
        t_ms += 60;
        let mut dt = 52u32;
        while t_ms < 10_000 {
            if rec.update(&make_snap(9.0), 0, dt).is_some() {
                panic!("shot finalised early at {t_ms} ms");
            }
            t_ms += dt;
            dt = if dt >= 60 { 44 } else { 60 }; // jitter between 44–60 ms
        }
        // Push below threshold and let the debounce finalise the shot.
        let shot = loop {
            if let Some(shot) = rec.update(&make_snap(0.1), 0, 50) {
                break shot;
            }
        };
        let points = &shot.points;
        // Timestamps strictly increasing.
        for w in points.windows(2) {
            assert!(
                w[0].time_ms < w[1].time_ms,
                "non-monotonic timestamps: {} then {}",
                w[0].time_ms,
                w[1].time_ms
            );
        }
        let duration_ms = shot.to_summary().duration_ms;
        // 10 s extraction + up to ~2.5 s pre-shot span + 2 s debounce.
        assert!(
            (9_500..=15_000).contains(&duration_ms),
            "13 s of wall clock recorded as {duration_ms} ms"
        );
    }

    #[test]
    fn long_shot_keeps_accurate_duration_after_point_cap() {
        // A 60 s shot exceeds the 200-point buffer (50 s at 250 ms); the tail
        // is overwritten so the recorded duration stays wall-clock accurate.
        let mut rec = ShotRecorder::new();
        for _ in 0..20 {
            rec.update(&make_snap(0.1), 0, 50);
        }
        let mut t_ms = 0u32;
        while t_ms < 60_000 {
            rec.update(&make_snap(9.0), 0, 100);
            t_ms += 100;
        }
        let shot = rec.finalize().expect("shot should be active");
        assert_eq!(shot.points.len(), MAX_SHOT_POINTS);
        let duration_ms = shot.to_summary().duration_ms;
        assert!(
            (57_000..=63_500).contains(&duration_ms),
            "60 s shot recorded as {duration_ms} ms"
        );
    }
}
