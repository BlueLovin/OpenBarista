#[cfg(not(target_arch = "xtensa"))]
compile_error!("OpenBarista firmware must be built for an xtensa target.");

#[cfg(not(target_arch = "xtensa"))]
fn main() {
    println!("OpenBarista firmware binary is only supported on xtensa targets.");
}

// On the QEMU path large parts of the provisioning stack (SoftAP portal, BLE,
// sensor drivers) are never reached — silence the resulting dead-code noise so
// genuine warnings stay visible.
#[cfg_attr(qemu, allow(dead_code))]
mod scale_ble;
#[cfg_attr(qemu, allow(dead_code))]
mod sensors;
mod web_assets;
#[cfg_attr(qemu, allow(dead_code))]
mod wifi_provision;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use openbarista::shot_recorder::ShotRecorder;
use openbarista::shot_store::NvsShotStore;
use openbarista::telemetry_feed::SharedTelemetry;

fn main() -> Result<()> {
    // Marking app entry helps distinguish "bootloader never jumped" from
    // "app froze in early init" when debugging emulator boot issues.
    println!("[app] main entered, build={}", env!("OPENBARISTA_BUILD_ID"));
    // Ensure the ESP-IDF sys crate's patches are linked in, so that the correct
    // symbols are available for the ESP-IDF components we use.
    esp_idf_svc::sys::link_patches();

    // Crash log + panic hook must come first: from here on, any panic gets
    // persisted to NVS before the ESP-IDF panic handler reboots the device.
    //
    // The crash log uses its own small NVS partition so the ring's constant
    // rewrites can never exhaust the default NVS (Wi-Fi credentials,
    // settings, shots). Degrades to RAM-only logging when the partition is
    // absent (old partition table).
    //
    // QEMU: flash writes right after the emulator has just programmed a
    // ~1 MB OTA image intermittently wedge the emulated flash controller
    // (upstream QEMU bug, not reproducible on hardware). The QEMU build
    // therefore runs the crash log RAM-only — /api/logs still merges the
    // live ring, so OTA-confirmation and panic lines remain verifiable; true
    // NVS persistence is asserted on hardware (scripts/verify_device.sh).
    #[cfg(not(qemu))]
    let crashlog_nvs =
        esp_idf_svc::nvs::EspNvsPartition::<esp_idf_svc::nvs::NvsCustom>::take("crashlog").ok();
    #[cfg(qemu)]
    let crashlog_nvs: Option<esp_idf_svc::nvs::EspNvsPartition<esp_idf_svc::nvs::NvsCustom>> = None;
    openbarista::crash_log::init(crashlog_nvs, env!("OPENBARISTA_BUILD_ID"));
    openbarista::crash_log::install_panic_hook();
    openbarista::crash_log::init_logger();

    let telemetry = SharedTelemetry::new();
    let nvs_partition = EspDefaultNvsPartition::take()?;

    let shot_store = match NvsShotStore::new(nvs_partition.clone()) {
        Ok(store) => Arc::new(Mutex::new(store)) as openbarista::shot_store::SharedShotStore,
        Err(err) => {
            println!("[shots] Failed to open NVS shot store: {err:#}");
            return Err(err);
        }
    };
    let shot_recorder = Arc::new(Mutex::new(ShotRecorder::new()));

    #[cfg(qemu)]
    {
        return run_qemu(
            telemetry,
            nvs_partition,
            shot_store.clone(),
            shot_recorder.clone(),
        );
    }

    #[cfg(not(qemu))]
    {
        run_hardware(telemetry, nvs_partition, shot_store, shot_recorder)
    }
}

// --- QEMU boot path -----------------------------------------------------------
//
// The Espressif QEMU fork does not emulate Wi-Fi or the BLE controller, but it
// does emulate the OpenCores Ethernet MAC (openeth, selected by
// CONFIG_ETH_USE_OPENETH). Sensors are replaced with a deterministic synthetic
// profile so the *entire HTTP + OTA + crash-log stack* can be exercised
// end-to-end on CI machines without hardware (scripts/verify_qemu.sh).
#[cfg(qemu)]
fn run_qemu(
    telemetry: SharedTelemetry,
    nvs_partition: EspDefaultNvsPartition,
    shot_store: openbarista::shot_store::SharedShotStore,
    shot_recorder: openbarista::shot_recorder::SharedShotRecorder,
) -> Result<()> {
    use esp_idf_hal::delay::FreeRtos;
    use esp_idf_hal::peripherals::Peripherals;
    use esp_idf_svc::eth::{BlockingEth, EspEth, EthDriver, OpenEth};
    use esp_idf_svc::eventloop::EspSystemEventLoop;
    use esp_idf_svc::netif::{EspNetif, NetifConfiguration};

    println!("[qemu] Booting QEMU path (openeth Ethernet, synthetic sensors)");

    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;

    let scale_runtime = Arc::new(scale_ble::ScaleRuntime::disabled(
        "Bluetooth scale support is unavailable (QEMU build)".to_owned(),
    ));

    let driver = EthDriver::<OpenEth>::new_openeth(peripherals.mac, sysloop.clone())?;
    let netif = EspNetif::new_with_conf(&NetifConfiguration::eth_default_client())?;
    let mut eth = BlockingEth::wrap(EspEth::wrap_all(driver, netif)?, sysloop)?;
    eth.start()?;
    eth.wait_netif_up()?;
    let ip = eth.eth().netif().get_ip_info()?.ip;
    println!("[qemu] Ethernet up at http://{ip}");

    let temperature_offset_c = Arc::new(Mutex::new(0.0f32));
    let mut server = wifi_provision::start_station_http_server(
        &ip.to_string(),
        telemetry.clone(),
        nvs_partition,
        None,
        temperature_offset_c.clone(),
        scale_runtime,
        shot_store,
        shot_recorder,
    )?;

    #[cfg(ota_enabled)]
    register_ota_and_dev_handlers(&mut server)?;

    // Hang watchdog behaves identically under QEMU — the main loop feeds it.
    println!("[qemu] starting health monitor");
    openbarista::health::start_monitor();
    openbarista::crash_log::record("qemu: online via openeth");
    openbarista::crash_log::flush();

    // Opt-in regression-test pressure: QEMU has no Wi-Fi/BLE allocations and
    // otherwise misses OOMs seen on hardware with an unconnected scale.
    // option_env! also makes Cargo rebuild when this test-only setting changes.
    let mut test_heap_reservation = Vec::new();
    if let Some(limit) = option_env!("QEMU_TEST_FREE_HEAP") {
        let limit: usize = limit.parse().expect("QEMU_TEST_FREE_HEAP must be bytes");
        assert!(limit >= 16 * 1024, "QEMU test heap limit is too small");
        while unsafe { esp_idf_svc::sys::esp_get_free_heap_size() } as usize > limit + 1024 {
            test_heap_reservation.push(vec![0u8; 1024]);
        }
        println!(
            "[qemu] test heap pressure: free={}B (target={}B)",
            unsafe { esp_idf_svc::sys::esp_get_free_heap_size() },
            limit
        );
    }

    let start = openbarista::util::uptime_secs();
    loop {
        // Synthetic but plausible shot profile: boiler warming to ~93 C, one
        // 9-bar ramp every 60 s, so pressure/flow history looks alive.
        let t = (openbarista::util::uptime_secs() - start) as f32;
        let temp = 92.0 + 1.5 * (t as f64 * 0.05).sin() as f32;
        let brew = (t % 60.0) / 20.0;
        let bar = if brew < 1.0 { 9.0 * brew } else { 0.0 };
        telemetry.update(temp, bar, bar / 14.5038);

        openbarista::health::feed();
        openbarista::health::confirm_running_slot_valid();
        openbarista::crash_log::periodic_flush();

        FreeRtos::delay_ms(50);
    }
}

// --- Hardware boot path ---------------------------------------------------------
#[cfg(not(qemu))]
fn run_hardware(
    telemetry: SharedTelemetry,
    nvs_partition: EspDefaultNvsPartition,
    shot_store: openbarista::shot_store::SharedShotStore,
    shot_recorder: openbarista::shot_recorder::SharedShotRecorder,
) -> Result<()> {
    use embedded_hal::spi::MODE_1;
    use esp_idf_hal::adc::attenuation::DB_12;
    use esp_idf_hal::adc::oneshot::config::AdcChannelConfig;
    use esp_idf_hal::adc::oneshot::{AdcChannelDriver, AdcDriver};
    use esp_idf_hal::delay::FreeRtos;
    use esp_idf_hal::peripherals::Peripherals;
    use esp_idf_hal::spi;
    use esp_idf_hal::spi::{SpiDeviceDriver, SpiDriver};
    use esp_idf_hal::units::FromValueType;
    use openbarista::sync_utils::lock_or_recover;

    use crate::sensors::pressure::PressureSensor;
    use crate::sensors::temperature::Max31865;

    let peripherals = Peripherals::take()?;
    let (wifi_modem, bluetooth_modem) = peripherals.modem.split();
    let pins = peripherals.pins;

    let scale_runtime = match scale_ble::ScaleRuntime::try_new(
        bluetooth_modem,
        Some(nvs_partition.clone()),
        telemetry.clone(),
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(err) => {
            println!("[scale] BLE runtime unavailable: {err:?}");
            Arc::new(scale_ble::ScaleRuntime::disabled(format!(
                "Bluetooth scale support is unavailable right now: {err}"
            )))
        }
    };

    // `mut` is needed when the dev-only OTA handlers are registered below.
    #[allow(unused_mut)]
    let mut wifi_runtime = wifi_provision::setup_wifi(
        wifi_modem,
        nvs_partition,
        telemetry.clone(),
        scale_runtime.clone(),
        shot_store.clone(),
        shot_recorder.clone(),
    )?;
    println!(
        "[main] Connectivity ready at http://{}",
        wifi_runtime.ip_addr()
    );

    // Hang watchdog: restarts the device if the main loop ever stalls
    // ("have to unplug it"). Started only after provisioning completes,
    // because setup_wifi legitimately blocks in the captive portal until the
    // user configures credentials.
    openbarista::health::start_monitor();

    #[cfg(ota_enabled)]
    register_ota_and_dev_handlers(&mut wifi_runtime.station_http_server)?;

    let temp_sensor_bus = SpiDriver::new::<spi::SPI2>(
        peripherals.spi2,
        pins.gpio18,
        pins.gpio23,
        Some(pins.gpio19),
        &spi::config::DriverConfig::new(),
    )?;

    let temp_sensor_spi_config = spi::config::Config::new()
        .baudrate(1.MHz().into())
        .data_mode(MODE_1);

    let temp_sensor_device =
        SpiDeviceDriver::new(temp_sensor_bus, Some(pins.gpio5), &temp_sensor_spi_config)?;
    let mut temperature_sensor = Max31865::new(temp_sensor_device)?;

    let pressure_sensor_adc = AdcDriver::new(peripherals.adc1)?;
    let pressure_sensor_adc_config = AdcChannelConfig {
        attenuation: DB_12,
        ..Default::default()
    };
    let pressure_sensor_channel = AdcChannelDriver::new(
        &pressure_sensor_adc,
        pins.gpio34,
        &pressure_sensor_adc_config,
    )?;
    let mut pressure_sensor =
        PressureSensor::new(pressure_sensor_channel, &pressure_sensor_adc_config)?;

    let mut applied_temperature_offset_c = wifi_runtime.temperature_offset_c();
    temperature_sensor.set_calibration_offset_c(applied_temperature_offset_c);
    println!("[temp] Applied calibration offset: {applied_temperature_offset_c:.3} C");

    // Wall-clock measurement of the true sensor-update period. The shot
    // recorder credits real elapsed time instead of assuming the nominal
    // 50 ms cadence, so recorded shot durations match wall-clock time even
    // when an iteration runs long (sensor reads, logging, etc.).
    let mut last_update = std::time::Instant::now();

    loop {
        let configured_temperature_offset_c = wifi_runtime.temperature_offset_c();
        if (configured_temperature_offset_c - applied_temperature_offset_c).abs() > 1e-6 {
            temperature_sensor.set_calibration_offset_c(configured_temperature_offset_c);
            applied_temperature_offset_c = configured_temperature_offset_c;
            println!("[temp] Applied calibration offset: {configured_temperature_offset_c:.3} C");
        }

        let temperature = temperature_sensor.read_temperature_c()?;
        let pressure = pressure_sensor.read()?;

        telemetry.update(temperature.temperature_c, pressure.bar, pressure.psi);

        let snapshot = telemetry.snapshot();
        let unix_ts = openbarista::util::unix_timestamp();

        let now = std::time::Instant::now();
        let elapsed_ms = now.duration_since(last_update).as_millis() as u32;
        last_update = now;
        if let Some(shot) = lock_or_recover(&shot_recorder).update(&snapshot, unix_ts, elapsed_ms) {
            if let Err(e) = lock_or_recover(&shot_store).save(shot) {
                println!("[shots] Failed to save shot: {e:#}");
            }
        }
        telemetry.update_recording_active(lock_or_recover(&shot_recorder).is_active());

        // Heartbeat + persisted log: the health monitor restarts the device if
        // this loop ever stalls for HANG_TIMEOUT; the crash log is flushed to
        // NVS every ~10 s so a hard crash leaves a trace behind.
        openbarista::health::feed();
        openbarista::health::confirm_running_slot_valid();
        openbarista::crash_log::periodic_flush();

        FreeRtos::delay_ms(50);
    }
}

/// Dev-only endpoints shared by the hardware and QEMU paths. They are
/// stateless: all runtime state lives in statics (health, crash log, OTA
/// writer), so they can be registered on any server instance.
#[cfg(ota_enabled)]
fn register_ota_and_dev_handlers(
    server: &mut esp_idf_svc::http::server::EspHttpServer<'static>,
) -> Result<()> {
    use esp_idf_svc::http::Method;
    use esp_idf_svc::io::Write;

    // Serve the OTA upload page and its assets (the station server does
    // not route the captive-portal static assets by default).
    for path in ["/portal.css", "/upload.css", "/upload.js"] {
        server.fn_handler(path, Method::Get, move |req| {
            let Some(asset) = web_assets::captive_static(path) else {
                let hdrs =
                    wifi_provision::response_headers("text/plain; charset=utf-8", "no-store");
                req.into_response(404, Some("Not Found"), &hdrs)?
                    .write_all(b"not found")?;
                return Ok::<_, anyhow::Error>(());
            };
            let hdrs =
                wifi_provision::station_response_headers(asset.content_type, asset.cache_control);
            req.into_response(200, Some("OK"), &hdrs)?
                .write_all(asset.body)?;
            Ok::<_, anyhow::Error>(())
        })?;
    }

    server.fn_handler("/upload", Method::Get, move |req| {
        let html = web_assets::upload_html();
        let hdrs = wifi_provision::station_response_headers("text/html; charset=utf-8", "no-store");
        req.into_response(200, Some("OK"), &hdrs)?
            .write_all(html.as_bytes())?;
        Ok::<_, anyhow::Error>(())
    })?;

    // Handle firmware upload: stream body chunks straight into the
    // inactive OTA slot (never buffering the whole image in RAM), let
    // ESP-IDF validate it, switch slots and reboot. NVS is untouched.
    server.fn_handler("/api/firmware-upload", Method::Post, move |mut req| {
        use embedded_svc::http::Headers as _;
        use openbarista::ota_flash::{OtaWriter, WriteError};

        // Flash erase stalls the main loop for tens of seconds; the
        // hang monitor must not fire during that window.
        openbarista::health::pause_hang_monitor();
        openbarista::crash_log::record("ota: firmware upload started");
        openbarista::crash_log::flush();

        // Don't clamp the Content-Length: OtaWriter::begin() must see
        // the real value so it rejects an oversized image *before*
        // erasing the slot. A missing/zero length is rejected outright
        // too (esp_ota_begin(0) would erase the entire partition
        // before validation fails).
        let content_len = req.content_len().unwrap_or(0) as usize;
        if content_len == 0 {
            openbarista::health::resume_hang_monitor();
            openbarista::crash_log::record("ota: rejected, empty request body");
            openbarista::crash_log::flush();
            let hdrs =
                wifi_provision::response_headers("application/json; charset=utf-8", "no-store");
            req.into_response(400, Some("Bad Request"), &hdrs)?
                .write_all(b"{\"ok\":false,\"error\":\"Missing or empty request body\"}")?;
            return Ok::<_, anyhow::Error>(());
        }
        let mut writer = match OtaWriter::begin(content_len) {
            Ok(writer) => writer,
            Err(err) => {
                openbarista::health::resume_hang_monitor();
                openbarista::crash_log::record(&format!("ota: begin failed: {err:#}"));
                openbarista::crash_log::flush();
                let hdrs =
                    wifi_provision::response_headers("application/json; charset=utf-8", "no-store");
                let payload = format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    openbarista::json_escape(&err.to_string())
                );
                req.into_response(400, Some("Bad Request"), &hdrs)?
                    .write_all(payload.as_bytes())?;
                return Ok::<_, anyhow::Error>(());
            }
        };

        let mut buf = [0u8; 2048];
        loop {
            let n = req
                .read(&mut buf)
                .map_err(|e| anyhow::anyhow!("Failed to read upload body: {e:?}"));
            let n = match n {
                Ok(n) => n,
                Err(err) => {
                    writer.abort();
                    openbarista::health::resume_hang_monitor();
                    openbarista::crash_log::record(&format!("ota: body read failed: {err:#}"));
                    openbarista::crash_log::flush();
                    return Err(err);
                }
            };
            if n == 0 {
                break;
            }
            match writer.write(&buf[..n]) {
                Ok(()) => {}
                Err(WriteError::TooLarge) => {
                    openbarista::health::resume_hang_monitor();
                    openbarista::crash_log::record("ota: rejected, firmware too large");
                    openbarista::crash_log::flush();
                    // Drain the rest of the body before responding, so
                    // the client sees the 413 JSON instead of a reset
                    // connection while it is still streaming.
                    drain_body(&mut req);
                    let hdrs = wifi_provision::response_headers(
                        "application/json; charset=utf-8",
                        "no-store",
                    );
                    req.into_response(413, Some("Payload Too Large"), &hdrs)?
                        .write_all(b"{\"ok\":false,\"error\":\"Firmware too large\"}")?;
                    return Ok::<_, anyhow::Error>(());
                }
                Err(WriteError::Flash(err)) => {
                    openbarista::health::resume_hang_monitor();
                    openbarista::crash_log::record(&format!("ota: flash write failed: {err}"));
                    openbarista::crash_log::flush();
                    drain_body(&mut req);
                    let hdrs = wifi_provision::response_headers(
                        "application/json; charset=utf-8",
                        "no-store",
                    );
                    let payload = format!(
                        "{{\"ok\":false,\"error\":\"{}\"}}",
                        openbarista::json_escape(&err)
                    );
                    req.into_response(500, Some("Internal Server Error"), &hdrs)?
                        .write_all(payload.as_bytes())?;
                    return Ok::<_, anyhow::Error>(());
                }
            }
        }

        match writer.finish() {
            Ok(bytes) => {
                openbarista::crash_log::record(&format!(
                    "ota: flashed {bytes} bytes, rebooting into new slot"
                ));
                openbarista::crash_log::flush();
                println!("[ota] Flashed {bytes} bytes, rebooting into new slot");
                // Schedule the reboot BEFORE writing the response, and treat
                // response-send failures as non-fatal: if the client drops
                // the connection while we are writing, a `?` here would
                // return early and skip the reboot, leaving the device on the
                // old slot after a "successful" upload.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(2000));
                    unsafe { esp_idf_svc::sys::esp_restart() };
                });
                // The hang monitor stays paused: we are rebooting by choice.
                let hdrs =
                    wifi_provision::response_headers("application/json; charset=utf-8", "no-store");
                if let Ok(mut resp) = req.into_response(200, Some("OK"), &hdrs) {
                    let _ = resp
                        .write_all(b"{\"ok\":true,\"message\":\"Firmware flashed. Rebooting...\"}");
                }
            }
            Err(err) => {
                // finish() consumed the writer; the update was validated
                // and rejected, so no boot switch happened. Resume hang
                // detection and keep running the current firmware.
                openbarista::health::resume_hang_monitor();
                openbarista::crash_log::record(&format!("ota: validation failed: {err:#}"));
                openbarista::crash_log::flush();
                let hdrs =
                    wifi_provision::response_headers("application/json; charset=utf-8", "no-store");
                let payload = format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    openbarista::json_escape(&err.to_string())
                );
                req.into_response(400, Some("Bad Request"), &hdrs)?
                    .write_all(payload.as_bytes())?;
            }
        }

        Ok::<_, anyhow::Error>(())
    })?;

    // Dev-only: crash the device on demand to verify the panic log and
    // automatic reboot end-to-end. Inspect afterwards via GET /api/logs.
    server.fn_handler("/api/test-panic", Method::Post, move |mut req| {
        let mut sink = [0u8; 256];
        while req.read(&mut sink).map_err(|e| anyhow::anyhow!("{e:?}"))? != 0 {}
        let hdrs = wifi_provision::response_headers("application/json; charset=utf-8", "no-store");
        req.into_response(200, Some("OK"), &hdrs)?.write_all(
            b"{\"ok\":true,\"message\":\"Panicking now; the device will reboot and log it.\"}",
        )?;
        openbarista::crash_log::record("manual panic test requested via /api/test-panic");
        openbarista::crash_log::flush();
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(500));
            panic!("manual test panic via /api/test-panic");
        });
        Ok::<_, anyhow::Error>(())
    })?;

    Ok(())
}

/// Reads and discards the remaining request body so the connection can be
/// finished cleanly and the client actually receives the error response we
/// send instead of a connection reset mid-upload.
#[cfg(ota_enabled)]
fn drain_body(req: &mut impl esp_idf_svc::io::Read) {
    let mut sink = [0u8; 2048];
    loop {
        match req.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}
