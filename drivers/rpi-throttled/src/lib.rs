//! Reads the firmware's throttled word (`system.throttled/1`) through the held `/dev/vcio`
//! property mailbox (`lemnos-driver-rpi-firmware-sys`) without clearing sticky bits.
//!
//! Hardware mailbox reads are **untested on board** (board check: `testing/board-runs/THROTTLED-READ.md`).
//!
//! Settings from the device's `config` in the board file:
//!
//! - `vcio` (string, optional): path to the firmware mailbox device (default `"/dev/vcio"`).
//! - `sim_word` (integer, optional): simulated 32-bit throttled word (`0..=0xffff_ffff`) for
//!   simulated boards and tests. When set, no device node is opened.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use lemnos_contract_system_throttled::{SystemThrottled, ThrottledState};
use lemnos_core::{
    Config, ConfigError, Description, Health, Item, Key, Kind, Lifecycle, MethodId, Reading,
    Result, Status, driver,
};

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

#[cfg(target_os = "linux")]
const DEFAULT_VCIO: &str = lemnos_driver_rpi_firmware_sys::DEFAULT_DEVICE;
#[cfg(not(target_os = "linux"))]
const DEFAULT_VCIO: &str = "/dev/vcio";

const KEYS: &[Key] = &[
    Key::optional("vcio", Kind::Str),
    Key::optional("sim_word", Kind::Int),
];

/// Shared settable simulated throttled word for tests and simulated boards.
#[derive(Debug, Clone, Default)]
pub struct SimWord {
    word: Arc<AtomicU32>,
}

impl SimWord {
    /// Creates a simulated word initialized to `initial`.
    #[must_use]
    pub fn new(initial: u32) -> Self {
        Self {
            word: Arc::new(AtomicU32::new(initial)),
        }
    }

    /// Updates the simulated throttled word returned by subsequent reads.
    pub fn set(&self, word: u32) {
        self.word.store(word, Ordering::Relaxed);
    }

    /// Current simulated word.
    #[must_use]
    pub fn get(&self) -> u32 {
        self.word.load(Ordering::Relaxed)
    }
}

enum Source {
    #[cfg(target_os = "linux")]
    Mailbox(PathBuf),
    #[cfg(not(target_os = "linux"))]
    Unsupported,
    Sim(SimWord),
}

/// Root phase: opens and holds the firmware mailbox node before the daemon drops root, unless the
/// device is configured with `sim_word`.
pub fn root_phase(cfg: &Config<'_>) -> String {
    if cfg.int("sim_word").is_some() {
        return "simulated (sim_word set; mailbox not opened)".to_string();
    }
    let vcio = PathBuf::from(cfg.str("vcio").unwrap_or(DEFAULT_VCIO));
    #[cfg(target_os = "linux")]
    {
        match lemnos_driver_rpi_firmware_sys::hold(&vcio) {
            Ok(()) => format!("{}: held for throttled reads", vcio.display()),
            Err(error) => format!("{}: not held ({error})", vcio.display()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("{}: mailbox unavailable on this OS", vcio.display())
    }
}

/// Driver serving `system.throttled/1` over the firmware property mailbox or a simulated word.
#[driver("rpi-throttled", provides = [SystemThrottled])]
pub struct RpiThrottled {
    source: Source,
    location: String,
    read_failed: bool,
}

impl RpiThrottled {
    /// Builds a driver backed by a live settable [`SimWord`] (no device node is opened).
    #[must_use]
    pub fn simulated(word: SimWord) -> Self {
        Self {
            source: Source::Sim(word),
            location: "sim".to_string(),
            read_failed: false,
        }
    }
}

fn check_sim_word<'a>(cfg: &Config<'a>) -> core::result::Result<Option<u32>, ConfigError<'a>> {
    match cfg.int("sim_word") {
        None => Ok(None),
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| ConfigError::new("sim_word", "must be a 32-bit unsigned integer")),
    }
}

impl Lifecycle for RpiThrottled {
    type Needs = RpiThrottledNeeds;
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if cfg.str("vcio").is_some_and(str::is_empty) {
            return Err(ConfigError::new("vcio", "must not be empty"));
        }
        check_sim_word(cfg)?;
        Ok(())
    }

    fn start(_needs: RpiThrottledNeeds, cfg: &Config<'_>) -> Result<Self> {
        let sim_word = check_sim_word(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
        if let Some(word) = sim_word {
            return Ok(Self::simulated(SimWord::new(word)));
        }
        let vcio = cfg.str("vcio").unwrap_or(DEFAULT_VCIO);
        if vcio.is_empty() {
            return Err(Status::INVALID_ARGUMENT);
        }
        #[cfg(target_os = "linux")]
        let source = Source::Mailbox(PathBuf::from(vcio));
        #[cfg(not(target_os = "linux"))]
        let source = Source::Unsupported;
        Ok(Self {
            source,
            location: vcio.to_string(),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("firmware mailbox read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, description: &mut Description) {
        description.set_location(&self.location);
        description.add(
            Item::value("raw", READ)
                .dimensionless()
                .field("raw")
                .range(0, i64::from(u32::MAX))
                .step(1),
        );
        for name in [
            "under_voltage_now",
            "frequency_capped_now",
            "throttled_now",
            "soft_temperature_limit_now",
            "under_voltage_occurred",
            "frequency_capped_occurred",
            "throttled_occurred",
            "soft_temperature_limit_occurred",
        ] {
            description.add(
                Item::value(name, READ)
                    .dimensionless()
                    .field(name)
                    .reading(Reading::Switch),
            );
        }
    }
}

impl SystemThrottled for RpiThrottled {
    fn read(&mut self) -> Result<ThrottledState> {
        match &self.source {
            Source::Sim(sim) => {
                self.read_failed = false;
                Ok(ThrottledState::from_raw(sim.get()))
            }
            #[cfg(target_os = "linux")]
            Source::Mailbox(path) => {
                match lemnos_driver_rpi_firmware_sys::Mailbox::open(path)
                    .and_then(|mailbox| mailbox.throttled())
                {
                    Ok(state) => {
                        self.read_failed = false;
                        Ok(ThrottledState::from_raw(state.0))
                    }
                    Err(_) => {
                        self.read_failed = true;
                        Err(Status::IO)
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            Source::Unsupported => {
                self.read_failed = true;
                Err(Status::NOT_SUPPORTED)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{ConfigValue, Driver, Resources};
    use lemnos_sim::SimBoard;

    fn bind(entries: &[(&str, ConfigValue<'_>)]) -> Result<RpiThrottled> {
        let mut board = SimBoard::new();
        let mut resources = Resources::new(&mut board, None);
        RpiThrottled::bind(&mut resources, &Config::new(entries))
    }

    #[test]
    fn simulated_driver_reads_named_bits_and_tracks_updates() {
        let sim = SimWord::new(0);
        let mut driver = RpiThrottled::simulated(sim.clone());
        assert_eq!(driver.read().unwrap(), ThrottledState::from_raw(0));
        assert_eq!(Driver::health(&driver), Health::Ok);

        sim.set(0x5_0005);
        let state = driver.read().unwrap();
        assert_eq!(state.raw, 0x5_0005);
        assert!(state.under_voltage_now);
        assert!(state.throttled_now);
        assert!(state.under_voltage_occurred);
        assert!(state.throttled_occurred);
        assert!(!state.frequency_capped_now);
        assert!(!state.soft_temperature_limit_now);

        // Reading again never clears sticky bits.
        assert_eq!(driver.read().unwrap(), state);
    }

    #[test]
    fn config_binds_sim_word_and_rejects_out_of_range() {
        let mut driver = bind(&[("sim_word", ConfigValue::Int(0xa_000a))]).unwrap();
        let state = driver.read().unwrap();
        assert_eq!(state.raw, 0xa_000a);
        assert!(state.frequency_capped_now);
        assert!(state.soft_temperature_limit_now);
        assert!(state.frequency_capped_occurred);
        assert!(state.soft_temperature_limit_occurred);

        assert_eq!(
            <RpiThrottled as Driver>::check_config(&Config::new(&[(
                "sim_word",
                ConfigValue::Int(-1)
            )]))
            .unwrap_err()
            .key,
            "sim_word"
        );
        assert_eq!(
            <RpiThrottled as Driver>::check_config(&Config::new(&[(
                "sim_word",
                ConfigValue::Int(i64::from(u32::MAX) + 1)
            )]))
            .unwrap_err()
            .key,
            "sim_word"
        );
        assert_eq!(
            <RpiThrottled as Driver>::check_config(&Config::new(&[("vcio", ConfigValue::Str(""))]))
                .unwrap_err()
                .key,
            "vcio"
        );
    }

    #[test]
    fn missing_mailbox_node_reports_io_and_degrades_health() {
        let mut driver = bind(&[("vcio", ConfigValue::Str("/nonexistent/vcio-test"))]).unwrap();
        assert_eq!(Driver::health(&driver), Health::Ok);
        assert_eq!(driver.read(), Err(Status::IO));
        assert_eq!(
            Driver::health(&driver),
            Health::Degraded("firmware mailbox read failed")
        );
    }
}
