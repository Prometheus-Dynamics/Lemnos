//! Every wire contract's tag and base hash, the values `docs/contracts.md` records.
//!
//! A contract's base hash is what a typed client compares at open: a client whose base hash is not
//! the device's is refused. Added methods and fields are outside it (see
//! `docs/writing-a-driver.md`). The doc states each hash so a build that holds more than one Lemnos
//! can compare them without building. The tests keep the doc true and the list whole: a contract
//! crate with a `#[contract]` trait that is missing here fails them.

use lemnos_core::Contract;

/// One contract: its tag and its base hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tag: &'static str,
    pub hash: u64,
}

impl Entry {
    /// The line `docs/contracts.md` records for this contract.
    #[must_use]
    pub fn line(&self) -> String {
        format!("`{} base hash: {:#018x}`", self.tag, self.hash)
    }
}

fn entry<C: Contract + ?Sized>() -> Entry {
    Entry {
        tag: C::TAG.as_str(),
        hash: C::HASH,
    }
}

/// Every wire contract, sorted by tag.
#[must_use]
pub fn entries() -> Vec<Entry> {
    let mut all = vec![
        entry::<dyn lemnos_contract_accelerometer::Accelerometer>(),
        entry::<dyn lemnos_contract_camera_frames::CameraFrames>(),
        entry::<dyn lemnos_contract_camera_isp::CameraIsp>(),
        entry::<dyn lemnos_contract_camera_receiver::CameraReceiver>(),
        entry::<dyn lemnos_contract_camera_sensor::CameraSensor>(),
        entry::<dyn lemnos_contract_codec_block::CodecBlock>(),
        entry::<dyn lemnos_contract_display::Display>(),
        entry::<dyn lemnos_contract_fan::Fan>(),
        entry::<dyn lemnos_contract_fan_control::FanControl>(),
        entry::<dyn lemnos_contract_gpu_lease::GpuLease>(),
        entry::<dyn lemnos_contract_gyroscope::Gyroscope>(),
        entry::<dyn lemnos_contract_image_blend::ImageBlend>(),
        entry::<dyn lemnos_contract_image_convert::ImageConvert>(),
        entry::<dyn lemnos_contract_image_scaler::ImageScaler>(),
        entry::<dyn lemnos_contract_indicator::Indicator>(),
        entry::<dyn lemnos_contract_isp_isp600::IspIsp600>(),
        entry::<dyn lemnos_contract_isp_pisp::IspPisp>(),
        entry::<dyn lemnos_contract_lens::Lens>(),
        entry::<dyn lemnos_contract_light::Light>(),
        entry::<dyn lemnos_contract_magnetometer::Magnetometer>(),
        entry::<dyn lemnos_contract_named_files::NamedFiles>(),
        entry::<dyn lemnos_contract_npu::Npu>(),
        entry::<dyn lemnos_contract_orientation::Orientation>(),
        entry::<dyn lemnos_contract_pixels::Pixels>(),
        entry::<dyn lemnos_contract_power_monitor::PowerMonitor>(),
        entry::<dyn lemnos_contract_power_switch::PowerSwitch>(),
        entry::<dyn lemnos_contract_raw_bus::RawBus>(),
        entry::<dyn lemnos_contract_security::Security>(),
        entry::<dyn lemnos_contract_security_precondition::SecurityPrecondition>(),
        entry::<dyn lemnos_contract_self_test::SelfTest>(),
        entry::<dyn lemnos_contract_sim_camera::SimCamera>(),
        entry::<dyn lemnos_contract_system_flash::Flash>(),
        entry::<dyn lemnos_contract_system_identity::SystemIdentity>(),
        entry::<dyn lemnos_contract_system_netdev::SystemNetdev>(),
        entry::<dyn lemnos_contract_system_operator::Operator>(),
        entry::<dyn lemnos_contract_system_reboot::Reboot>(),
        entry::<dyn lemnos_contract_system_slots::Slots>(),
        entry::<dyn lemnos_contract_system_start::Start>(),
        entry::<dyn lemnos_contract_system_stats::SystemStats>(),
        entry::<dyn lemnos_contract_system_storage::SystemStorage>(),
        entry::<dyn lemnos_contract_system_throttled::SystemThrottled>(),
        entry::<dyn lemnos_contract_system_usb::SystemUsb>(),
        entry::<dyn lemnos_contract_temperature::Temperature>(),
        entry::<dyn lemnos_contract_usb_function::UsbFunction>(),
        entry::<dyn lemnos_contract_voltage::Voltage>(),
    ];
    all.sort_by(|a, b| a.tag.cmp(b.tag));
    all
}

#[cfg(test)]
mod tests;
