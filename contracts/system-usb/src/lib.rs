//! The `system.usb/1` contract: attached USB bus device counts and declared power summary.
//!
//! All fields are integer counters so steady-state reads and wire encoding allocate nothing.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::{Decode, Encode, Result, contract};

/// Summary of attached USB devices from `/sys/bus/usb/devices`.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbSummary {
    /// Non-root-hub USB devices currently attached.
    pub device_count: u32,
    /// Root hub controllers (`usbN` entries).
    pub root_hub_count: u32,
    /// Attached non-root-hub devices enumerated at SuperSpeed (`>= 5000` Mbit/s).
    pub super_speed_count: u32,
    /// Attached non-root-hub devices enumerated at High-Speed (`480` Mbit/s).
    pub high_speed_count: u32,
    /// Attached non-root-hub devices enumerated at Full-Speed or Low-Speed (`<= 12` Mbit/s).
    pub full_or_low_speed_count: u32,
    /// Attached non-root-hub devices with an active configuration (`bConfigurationValue > 0`).
    pub configured_count: u32,
    /// Sum of declared `bMaxPower` across attached non-root-hub devices, in milliamps.
    pub max_power_ma: u32,
}

#[contract("system.usb", version = 1, kind = "system")]
pub trait SystemUsb {
    /// Scans the USB sysfs bus and returns attached device counts and declared power.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<UsbSummary>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{Reader, Writer};

    #[test]
    fn usb_summary_round_trips_through_wire_codec() {
        let sample = UsbSummary {
            device_count: 4,
            root_hub_count: 2,
            super_speed_count: 1,
            high_speed_count: 2,
            full_or_low_speed_count: 1,
            configured_count: 4,
            max_power_ma: 900,
        };
        let mut buf = [0u8; 128];
        let mut writer = Writer::new(&mut buf);
        sample.encode(&mut writer).expect("encode");
        let used = writer.len();
        let mut reader = Reader::new(&buf[..used]);
        let decoded = UsbSummary::decode(&mut reader).expect("decode");
        assert_eq!(decoded, sample);
    }
}
