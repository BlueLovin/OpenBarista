---
layout: default
title: Wiring Guide
nav_order: 3
---

# Wiring Guide

How to connect the sensors to your ESP32.

---

## Pin Summary

| ESP32 Pin | Function | Connected To |
|---|---|---|
| **GPIO5** | SPI CS (Chip Select) | MAX31865 CS |
| **GPIO18** | SPI SCLK (Clock) | MAX31865 CLK |
| **GPIO23** | SPI MOSI (Data Out) | MAX31865 SDI |
| **GPIO19** | SPI MISO (Data In) | MAX31865 SDO |
| **GPIO34** | ADC1 (analog input) | Pressure transducer signal |
| **3.3V** | Power | MAX31865 VIN |
| **GND** | Ground | MAX31865 GND, Transducer GND |
| **VIN** | 5V | Pressure transducer VCC |

---

## Temperature: PT100 + MAX31865

### MAX31865 Board Connections

| MAX31865 Pin | ESP32 Pin | Wire Color (suggested) |
|---|---|---|
| VIN | 3.3V | Red |
| GND | GND | Black |
| CLK | GPIO18 | Yellow |
| SDI | GPIO23 | Blue |
| SDO | GPIO19 | Green |
| CS | GPIO5 | Orange |

### PT100 RTD to MAX31865

For a **3-wire PT100** (the most common configuration):

| RTD Wire | MAX31865 Terminal |
|---|---|
| Wire 1 (usually red) | RTD+ |
| Wire 2 (usually red) | RTD+ (bridged) |
| Wire 3 (usually white) | RTD− |

**3-wire jumper:** Make sure the 3-wire configuration jumper/solder bridge on your MAX31865 board is set correctly. On the Adafruit board, cut the 2/4-wire trace and bridge the 3-wire pads.

### SPI Configuration

OpenBarista uses **SPI Mode 1** at **1 MHz**:

- CPOL = 0, CPHA = 1
- Clock: 1 MHz
- Reference resistor: 430 Ω (standard for PT100)
- Nominal resistance: 100 Ω

---

## Pressure: Analog Transducer

### Basic Connection

![Pressure transducer basic connection](images/pressure_basic.png)

### Voltage Divider (if needed)

Many pressure transducers output **0.5–4.5 V**. The ESP32 input is not 5 V tolerant.

If your transducer's maximum possible output exceeds the ESP32 input limits,
scale it down with a suitably sized divider; normal brew pressure alone is not
a safe basis for omitting one:

![Voltage divider circuit](images/voltage_divider.png)

This multiplies the signal by 2/3 (ratio: R2 / (R1 + R2) = 2/3), bringing 4.5 V down to 3.0 V.

**Firmware note:** the current pressure calculation assumes a direct connection
with no divider. Installing this divider requires multiplying the measured ADC
voltage by 3/2 before converting to pressure; otherwise readings will be too low.

The confirmed installed sensor uses a **5 V supply** and outputs **0.5–4.5 V**
for **0–200 PSI**. Firmware uses that nominal transfer function:

```
voltage = 0.5 + (pressure_psi / 200) × (4.5 − 0.5)
```

That predicts about 3.11 V at 9 bar, **3.98 V at 12 bar**, and **4.5 V at full
scale**. The latter two are outside the ESP32 input limits. These calculations
do not establish accuracy near the ADC's upper range or protect against
overvoltage.

**⚠️ ADC calibration is not overvoltage protection. Never feed a 4.5 V sensor
output directly into GPIO34.**

### ADC Configuration

- Pin: GPIO34 (ADC1, read-only pin — no internal pull-up)
- Attenuation: 12 dB (not overvoltage protection or a precision 0–3.3 V range)
- Resolution: 12-bit (0–4095 counts)
- Voltage conversion: ESP-IDF line fitting with factory eFuse calibration when available; nominal 1100 mV Vref fallback otherwise (logged as an estimate). See [Hardware & Components]({{ site.baseurl }}/hardware/) for the pressure model and limitations.

---

## Bluetooth Scale

No wiring needed — the scale connects wirelessly over BLE.

See the [Bluetooth Scale]({{ site.baseurl }}/scale/) page for pairing instructions.

---

## Tips

- **Keep SPI wires short.** Long wires between the ESP32 and MAX31865 can introduce noise. Under 15 cm is ideal.
- **Decoupling caps.** A 100 nF ceramic capacitor between VIN and GND on the MAX31865 board helps with noisy power lines.
- **Star ground.** Connect all GND wires to a single point on the ESP32 GND pin to avoid ground loops.
- **Shielding.** If you're mounting near the machine's boiler or pump, consider shielded cable for the SPI and analog lines.
- **Secure connections.** Espresso machines vibrate. Solder joints or screw terminals are more reliable than breadboard connections for permanent installs.
