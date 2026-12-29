---
layout: default
title: Hardware & Components
nav_order: 2
---

# Hardware & Components

Everything you need to build an OpenBarista telemetry setup.

---

## Bill of Materials

### Core Controller

| Component | Notes | Approx. Cost |
|---|---|---|
| **ESP32 dev board** | Any ESP32-WROOM-32 or ESP32-DevKitC. Must have standard GPIO breakout. | ~$5–10 |

The ESP32 provides Wi-Fi, Bluetooth LE, SPI, and ADC — all used by OpenBarista.

---

### Temperature Sensing

| Component | Notes | Approx. Cost |
|---|---|---|
| **PT100 RTD probe** | 3-wire, rated for espresso-machine temperatures (up to ~200 °C). M4 thread or thermowell mount depending on your machine. | ~$5–15 |
| **MAX31865 RTD interface board** | Adafruit #3328 or generic breakout. Must support 3-wire RTD configuration. Ships with a 430 Ω reference resistor for PT100. | ~$8–15 |

The MAX31865 converts the PT100's resistance into a digital value over SPI. OpenBarista reads the raw RTD code and converts to °C using the Callendar-Van Dusen equation.

**Why PT100 + MAX31865?** Thermocouples are cheaper but noisier. A PT100 with a dedicated ADC gives stable, repeatable readings at espresso temperatures without calibration headaches.

---

### Pressure Sensing

| Component | Notes | Approx. Cost |
|---|---|---|
| **0–200 PSI pressure transducer** | Confirmed installed sensor: 5 V supply, 0.5–4.5 V output for 0–200 PSI. 1/8"–27 NPT thread. Verify temperature ratings and suitability for contact with drinking water; a generic water rating is not a food-safety certification. | ~$10–25 |
| **Voltage divider (if needed)** | The sensor's maximum possible output must stay within ESP32 input limits, not just its output at normal brew pressure. A divider requires matching firmware compensation. See the [wiring guide]({{ site.baseurl }}/wiring/) for details. | ~$0.50 |

The transducer connects to GPIO34 (ADC1). For the current direct connection
(**no resistor divider**), OpenBarista's conversion model is:

- Raw ADC → millivolts: ESP-IDF line-fitting conversion for the configured attenuation and resolution, using factory eFuse calibration when available.
- Millivolts → sensor voltage: `millivolts / 1000` (no divider multiplier).
- Voltage → PSI: `(voltage − 0.5) / (4.5 − 0.5) × 200`, with the existing 2 PSI low-pressure deadband.
- PSI → bar: `× 0.0689476`.

Older chips without factory ADC calibration use IDF's nominal **1100 mV Vref**
fallback and log a warning: their voltage readings remain estimates. Factory ADC
calibration needs no user tools, but it does not individually calibrate the
pressure sensor. The nominal 0.5–4.5 V / 200 PSI transfer function now matches
the user's confirmed sensor specification. A known pressure reference is still
needed to verify overall accuracy. The listing's claimed ±1% full-scale sensor
accuracy corresponds to ±2 PSI (about ±0.14 bar), before additional ADC, supply,
and installation errors.

This conversion cannot recover readings after ADC saturation and provides **no
overvoltage protection**. If a divider is installed later, its ratio must also be
accounted for in firmware before pressure readings are valid.

**⚠️ Important:** Never drive an ESP32 ADC pin above its permitted input voltage. A sensor capable of 4.5 V output needs input scaling/protection, even if normal brew pressure produces a lower voltage.

---

### Bluetooth Scale (Optional)

| Component | Notes | Approx. Cost |
|---|---|---|
| **BLE-compatible coffee scale** | Any scale that exposes a standard BLE weight characteristic. Tested with generic BLE coffee scales. | ~$20–60 |

The scale connects wirelessly over Bluetooth LE. OpenBarista scans, pairs, and reads live weight. Flow rate is calculated from weight change over time.

One saved scale is persisted in NVS and automatically reconnected on boot.

---

### Power & Misc

| Component | Notes |
|---|---|
| **USB cable** | For programming and serial monitor. Micro-USB or USB-C depending on your ESP32 board. |
| **Breadboard / protoboard** | For initial wiring. Solder to perfboard once validated. |
| **Jumper wires** | Standard dupont jumpers for prototyping. |
| **Enclosure** | Optional. Any small project box that fits near your machine. Keep away from steam and direct water contact. |

---

## Where to Source

These are all common components available from:

- **Amazon** / **AliExpress** — ESP32 boards, MAX31865 breakouts, pressure transducers
- **Adafruit** / **SparkFun** — Higher-quality MAX31865 breakouts with documentation
- **Your local espresso parts supplier** — Fittings, T-pieces, food-safe transducers
- **Digi-Key** / **Mouser** — Precision resistors if you're building a voltage divider

---

## Compatibility Notes

- **ESP32 only** — ESP32-S2, S3, C3 are not currently targeted (different architecture).
- **3-wire PT100** — The firmware defaults to 3-wire RTD mode. 2-wire or 4-wire probes need a config change in the source.
- **BLE scales** — Compatibility is best-effort. Scales must expose weight data via standard BLE GATT characteristics. Not all consumer scales do.
