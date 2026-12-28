use core::borrow::Borrow;

use esp_idf_hal::adc::oneshot::config::AdcChannelConfig;
use esp_idf_hal::adc::oneshot::{AdcChannelDriver, AdcDriver};
use esp_idf_hal::adc::AdcChannel;
use esp_idf_hal::sys::{self, EspError};
use openbarista::telemetry_math::{bar_from_psi, psi_from_voltage, voltage_from_millivolts};

/// Own the IDF calibration handle so it is released with the pressure sensor.
struct AdcCalibration(sys::adc_cali_handle_t);

impl AdcCalibration {
    fn new<C: AdcChannel>(config: &AdcChannelConfig) -> Result<Self, EspError> {
        let mut source = 0;
        sys::esp!(unsafe { sys::adc_cali_scheme_line_fitting_check_efuse(&mut source) })?;
        if source
            == sys::adc_cali_line_fitting_efuse_val_t_ADC_CALI_LINE_FITTING_EFUSE_VAL_DEFAULT_VREF
        {
            log::warn!("[pressure] No factory ADC calibration; using nominal 1100 mV Vref (estimated voltage)");
        } else {
            log::info!("[pressure] Using factory ADC calibration (eFuse source {source})");
        }

        // Unlike HAL Calibration::Line, supply a fallback Vref so older ESP32s
        // without calibration eFuses still boot. IDF prefers eFuse TP/Vref data
        // when present and applies its attenuation-specific correction/LUT.
        let calibration_config = sys::adc_cali_line_fitting_config_t {
            unit_id: C::unit(),
            atten: config.attenuation,
            bitwidth: config.resolution.into(),
            default_vref: 1100,
        };
        let mut handle = core::ptr::null_mut();
        sys::esp!(unsafe {
            sys::adc_cali_create_scheme_line_fitting(&calibration_config, &mut handle)
        })?;
        Ok(Self(handle))
    }

    fn millivolts(&self, raw: u16) -> Result<u16, EspError> {
        let mut millivolts = 0;
        sys::esp!(unsafe {
            sys::adc_cali_raw_to_voltage(self.0, i32::from(raw), &mut millivolts)
        })?;
        Ok(millivolts as u16)
    }
}

impl Drop for AdcCalibration {
    fn drop(&mut self) {
        // Only a successfully created, uniquely owned handle reaches Drop.
        let _ = unsafe { sys::adc_cali_delete_scheme_line_fitting(self.0) };
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PressureReading {
    pub psi: f32,
    pub bar: f32,
}

pub struct PressureSensor<'d, C, M>
where
    C: AdcChannel,
    M: Borrow<AdcDriver<'d, C::AdcUnit>>,
{
    channel: AdcChannelDriver<'d, C, M>,
    calibration: AdcCalibration,
}

impl<'d, C, M> PressureSensor<'d, C, M>
where
    C: AdcChannel,
    M: Borrow<AdcDriver<'d, C::AdcUnit>>,
{
    pub fn new(
        channel: AdcChannelDriver<'d, C, M>,
        config: &AdcChannelConfig,
    ) -> Result<Self, EspError> {
        Ok(Self {
            channel,
            calibration: AdcCalibration::new::<C>(config)?,
        })
    }

    pub fn read(&mut self) -> Result<PressureReading, EspError> {
        let raw = self.channel.read_raw()?;
        // Direct sensor-to-ADC wiring: no divider gain is applied. Calibration
        // improves voltage conversion; it cannot recover clipped samples or
        // protect GPIO34 from a sensor output above the input's voltage limits.
        let millivolts = self.calibration.millivolts(raw)?;
        let volts = voltage_from_millivolts(millivolts);
        let psi = psi_from_voltage(volts);
        let bar = bar_from_psi(psi);

        Ok(PressureReading { psi, bar })
    }
}
