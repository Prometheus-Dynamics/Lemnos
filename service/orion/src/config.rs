//! The service's environment.

use std::path::PathBuf;
use std::time::Duration;

use lemnos_linux_sys::stderr::LogLevel;
use orion::Address;

/// lemnosd's socket, as `lemnos-ctl` finds it.
pub const DEFAULT_LEMNOSD_SOCKET: &str = "/run/lemnos/lemnosd.sock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub lemnosd_socket: PathBuf,
    /// The comm core to publish to: the board's own socket unless `ORION_ADDRESS` says.
    pub orion: Address,
    /// The node the devices must be published on, when `ORION_NODE_ID` names one. A comm core
    /// that welcomes this service as any other node gets nothing.
    pub node_id: Option<String>,
    /// Who the service runs as, when it starts as root: `LEMNOS_ORION_USER`. `None` runs it as it
    /// was started.
    pub run_as: Option<RunAs>,
    /// Devices that take files sent through Orion, and the directory each one's go into.
    pub files: Vec<(String, PathBuf)>,
    /// USB function devices whose bulk endpoints are offered to the comm core, each as the link
    /// it is for: `LEMNOS_ORION_LINKS`.
    pub links: Vec<Link>,
    /// How long a file or stream may go without a chunk before it is dropped, with the device job
    /// it feeds. The default is the files' idle bound, [`crate::files::IDLE`].
    pub stall: Duration,
    /// How long a caller's holds last after its last silence: `LEMNOS_ORION_LEASE`, in whole seconds.
    /// `None` when it is 0: no lease, and the bridge says nothing about one. See [`crate::calls`].
    pub lease: Option<Duration>,
    /// The files each device takes as a stream, fed to its long job as they arrive
    /// (`LEMNOS_ORION_STREAMS`).
    pub streams: Vec<(String, Vec<String>)>,
    /// How often each published reading is asked of lemnosd (`LEMNOS_ORION_PERIOD_MS`). A value is
    /// sent on only when it changed. A value that reads a series of samples is not read at this
    /// period: it uses [`Self::samples_period`].
    pub period: Duration,
    /// How often a sample-series reading (`#[samples]`) is asked of lemnosd
    /// (`LEMNOS_ORION_SAMPLES_PERIOD_MS`). Unset uses [`crate::source::SAMPLES_PERIOD`], below any
    /// read floor, so lemnosd reads it at the board's read floor.
    pub samples_period: Duration,
}

/// A device's bulk endpoints offered to the comm core as a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The device's name in the board file.
    pub device: String,
    /// The link the comm core knows it by.
    pub link: String,
}

/// The unprivileged identity the service drops to: a user, a primary group, and the supplementary
/// groups it needs (the daemon's group for its socket, and the Orion node's group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunAs {
    /// The user, by name or number (`LEMNOS_ORION_USER`).
    pub user: String,
    /// The primary group, by name or number (`LEMNOS_ORION_GROUP`); the user's own when unset.
    pub group: Option<String>,
    /// The supplementary groups, by name or number (`LEMNOS_ORION_GROUPS`, comma-separated).
    pub groups: Vec<String>,
}

impl Config {
    /// Reads `LEMNOSD_SOCKET`, `ORION_ADDRESS`, `ORION_NODE_ID`, `LEMNOS_ORION_USER`, `_GROUP`, `_GROUPS` and
    /// `LEMNOS_ORION_FILES`.
    ///
    /// # Errors
    ///
    /// When `ORION_ADDRESS` is not an address, or `LEMNOS_ORION_FILES` isn't a list of
    /// `device=directory`.
    pub fn from_env() -> Result<Self, String> {
        Ok(Self {
            lemnosd_socket: std::env::var_os("LEMNOSD_SOCKET")
                .map_or_else(|| PathBuf::from(DEFAULT_LEMNOSD_SOCKET), PathBuf::from),
            orion: address(std::env::var("ORION_ADDRESS").ok().as_deref())?,
            node_id: node_id(std::env::var("ORION_NODE_ID").ok().as_deref()),
            run_as: run_as(
                std::env::var("LEMNOS_ORION_USER").ok().as_deref(),
                std::env::var("LEMNOS_ORION_GROUP").ok().as_deref(),
                std::env::var("LEMNOS_ORION_GROUPS").ok().as_deref(),
            ),
            files: files(std::env::var("LEMNOS_ORION_FILES").ok().as_deref())?,
            links: links(std::env::var("LEMNOS_ORION_LINKS").ok().as_deref())?,
            streams: streams(std::env::var("LEMNOS_ORION_STREAMS").ok().as_deref())?,
            lease: lease(std::env::var("LEMNOS_ORION_LEASE").ok().as_deref())?,
            stall: crate::files::IDLE,
            period: period(std::env::var("LEMNOS_ORION_PERIOD_MS").ok().as_deref())?,
            samples_period: samples_period(
                std::env::var("LEMNOS_ORION_SAMPLES_PERIOD_MS")
                    .ok()
                    .as_deref(),
            )?,
        })
    }
}

/// Parses `LEMNOS_LOG` and optional `--log-level LEVEL` arguments (`--log-level` wins over the
/// environment; default [`LogLevel::Info`]).
///
/// # Errors
///
/// When an unknown flag is passed, `--log-level` lacks its value, or a level name is not one of
/// `error`, `warn`, `info`, `debug`.
pub fn parse_log_level(
    env: Option<&str>,
    args: impl IntoIterator<Item = String>,
) -> Result<LogLevel, String> {
    let mut chosen = env.filter(|v| !v.is_empty()).map(str::to_owned);
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--log-level" {
            let value = iter.next().ok_or_else(|| {
                "--log-level needs a value: error, warn, info or debug".to_owned()
            })?;
            chosen = Some(value);
        } else if let Some(value) = arg.strip_prefix("--log-level=") {
            chosen = Some(value.to_owned());
        } else {
            return Err(format!(
                "unknown argument {arg:?}; usage: lemnos-orion [--log-level error|warn|info|debug]"
            ));
        }
    }
    match chosen {
        None => Ok(LogLevel::Info),
        Some(text) => LogLevel::parse(&text).ok_or_else(|| {
            format!("invalid log level {text:?}: expected error, warn, info or debug")
        }),
    }
}

/// The identity to drop to, from the three variables. A user is needed for any of them to count.
pub fn run_as(user: Option<&str>, group: Option<&str>, groups: Option<&str>) -> Option<RunAs> {
    let user = user.filter(|value| !value.is_empty())?;
    let groups = groups
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    Some(RunAs {
        user: user.to_owned(),
        group: group.filter(|value| !value.is_empty()).map(str::to_owned),
        groups,
    })
}

/// `ORION_ADDRESS` as an address. Unset or empty means the board's own comm core.
///
/// # Errors
///
/// When it is set and is not an address.
pub fn address(value: Option<&str>) -> Result<Address, String> {
    match value {
        Some(text) if !text.is_empty() => {
            let address: Address = text
                .parse()
                .map_err(|error| format!("ORION_ADDRESS {text:?}: {error}"))?;
            publishes_on(&address).map_err(|why| format!("ORION_ADDRESS {text:?}: {why}"))?;
            Ok(address)
        }
        _ => Ok(Address::default()),
    }
}

/// Whether the bridge can publish through `address`, from the address alone. The bridge publishes as a
/// provider (`publish.rs`, `Open`), so the carrier must offer that role. At Orion 8e37a8a the network
/// carrier (`orion+tcp://`) offers only `CLIENT` and `PEER` (`crates/comm/tcp/src/lib.rs`, `NETWORK_ROLES`),
/// and a signed serial link offers the same two (`crates/comm/link-serial/src/carrier.rs`, `offers`); an
/// unsigned serial link offers the provider role. A local socket offers every role the board serves.
///
/// # Errors
///
/// The reason, in words, for a carrier that cannot publish, and what to use instead.
pub fn publishes_on(address: &Address) -> Result<(), String> {
    match address {
        // A socket path too long for a Unix socket is a configuration error, said here at start (C55:
        // `ClientError::PathTooLong`), not tried again.
        Address::Local(path) => orion_connect::socket_path(path).map_err(|error| match error {
            orion_connect::ClientError::PathTooLong { path, len } => format!(
                "ORION_ADDRESS: the socket path {} is {len} bytes, longer than a Unix socket's {} bytes: \
                 use a shorter path. Stopping; a configuration error is not retried",
                path.display(),
                orion_connect::SOCKET_PATH_MAX
            ),
            other => format!("ORION_ADDRESS: {other}"),
        }),
        Address::Network { .. } => Err(
            "this carrier cannot publish: at Orion 8e37a8a the network carrier offers only the CLIENT \
             and PEER roles, and the bridge publishes as a provider. Leave ORION_ADDRESS unset to use the \
             board's own socket, or give a unix:<path> socket"
                .to_owned(),
        ),
        Address::Serial { key: Some(_), .. } => Err(
            "this carrier cannot publish: a signed serial link offers only the CLIENT and PEER roles at \
             Orion 8e37a8a, and the bridge publishes as a provider. Use an unsigned serial link, or leave \
             ORION_ADDRESS unset"
                .to_owned(),
        ),
        Address::Serial { key: None, .. } => Ok(()),
        Address::Through { .. } => Err(
            "this carrier cannot publish: a routed Address::Through peer offers only client access, and the \
             bridge publishes as a provider. Leave ORION_ADDRESS unset to use the board's own socket, or \
             give a unix:<path> socket"
                .to_owned(),
        ),
    }
}

/// `ORION_NODE_ID` as the node to publish on. Unset or empty means whichever node the comm
/// core is.
pub fn node_id(value: Option<&str>) -> Option<String> {
    value.filter(|id| !id.is_empty()).map(str::to_owned)
}

/// `LEMNOS_ORION_FILES` as devices and their directories: `device=/a/dir`, comma separated.
/// Unset or empty means no device takes files.
///
/// # Errors
///
/// When an entry isn't `device=absolute directory`.
pub fn files(value: Option<&str>) -> Result<Vec<(String, PathBuf)>, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    text.split(',')
        .map(str::trim)
        .map(|entry| {
            let (device, dir) = entry
                .split_once('=')
                .filter(|(device, dir)| !device.is_empty() && dir.starts_with('/'))
                .ok_or_else(|| {
                    format!("LEMNOS_ORION_FILES {entry:?}: want device=/absolute/directory")
                })?;
            Ok((device.to_owned(), PathBuf::from(dir)))
        })
        .collect()
}

/// The streams each device takes: `device=name+name,device=name`, each name a file name the device's
/// directory takes (one path part of `[A-Za-z0-9._-]`, not starting with a dot).
///
/// # Errors
///
/// When an entry is not `device=names`, or a name is not a file name.
pub fn streams(value: Option<&str>) -> Result<Vec<(String, Vec<String>)>, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    text.split(',')
        .map(str::trim)
        .map(|entry| {
            let (device, names) = entry
                .split_once('=')
                .filter(|(device, names)| !device.is_empty() && !names.is_empty())
                .ok_or_else(|| format!("LEMNOS_ORION_STREAMS {entry:?}: want device=name+name"))?;
            let names: Vec<String> = names.split('+').map(str::to_owned).collect();
            if let Some(bad) = names.iter().find(|n| !crate::files::valid_name(n)) {
                return Err(format!(
                    "LEMNOS_ORION_STREAMS names {bad:?}, which isn't a file name"
                ));
            }
            Ok((device.to_owned(), names))
        })
        .collect()
}

/// `device=link` pairs, comma-separated, from `LEMNOS_ORION_LINKS`.
/// The lease when `LEMNOS_ORION_LEASE` is unset: a caller's holds last a minute after its last request.
pub const LEASE: Duration = Duration::from_secs(60);

/// How often a published reading is asked of lemnosd when `LEMNOS_ORION_PERIOD_MS` is unset: four
/// times a second. The topics carry status for a person or a dashboard; a consumer that needs a
/// fast series takes the device's stream from lemnosd. A series of samples (an IMU's) is published
/// as it comes whatever the period, so the period need not be short for its sake.
pub const PERIOD: Duration = Duration::from_millis(250);
/// The longest `LEMNOS_ORION_PERIOD_MS`.
pub const MAX_PERIOD_MS: u64 = 60_000;

/// `LEMNOS_ORION_PERIOD_MS`: whole milliseconds, 1 to [`MAX_PERIOD_MS`]. Unset is [`PERIOD`].
/// lemnosd grants no reading faster than its board's read floor (10 ms unless the board file sets
/// it), so a period under that is read at the floor.
///
/// # Errors
///
/// When the value is not a whole number of milliseconds in that range.
pub fn period(value: Option<&str>) -> Result<Duration, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(PERIOD);
    };
    match text.trim().parse::<u64>() {
        Ok(ms) if (1..=MAX_PERIOD_MS).contains(&ms) => Ok(Duration::from_millis(ms)),
        _ => Err(format!(
            "LEMNOS_ORION_PERIOD_MS {text:?}: want whole milliseconds, 1 to {MAX_PERIOD_MS}"
        )),
    }
}

/// `LEMNOS_ORION_SAMPLES_PERIOD_MS`: whole milliseconds, 1 to [`MAX_PERIOD_MS`]. Unset is
/// [`crate::source::SAMPLES_PERIOD`], so lemnosd reads sample-series methods (`#[samples]`) at
/// the board's read floor. Setting a larger period caps Orion's subscription rate for sample
/// series without raising `lemnosd`'s read floor for local clients or changing
/// `LEMNOS_ORION_PERIOD_MS`.
///
/// # Errors
///
/// When the value is not a whole number of milliseconds in that range.
pub fn samples_period(value: Option<&str>) -> Result<Duration, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(crate::source::SAMPLES_PERIOD);
    };
    match text.trim().parse::<u64>() {
        Ok(ms) if (1..=MAX_PERIOD_MS).contains(&ms) => Ok(Duration::from_millis(ms)),
        _ => Err(format!(
            "LEMNOS_ORION_SAMPLES_PERIOD_MS {text:?}: want whole milliseconds, 1 to {MAX_PERIOD_MS}"
        )),
    }
}

/// `LEMNOS_ORION_LEASE`: whole seconds. Unset is [`LEASE`]; `0` turns the lease off (`None`).
///
/// # Errors
///
/// When the value is not a whole number of seconds.
pub fn lease(value: Option<&str>) -> Result<Option<Duration>, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(Some(LEASE));
    };
    match text.trim().parse::<u64>() {
        Ok(0) => Ok(None),
        Ok(seconds) => Ok(Some(Duration::from_secs(seconds))),
        _ => Err(format!(
            "LEMNOS_ORION_LEASE {text:?}: want whole seconds (0 turns the lease off)"
        )),
    }
}

pub fn links(value: Option<&str>) -> Result<Vec<Link>, String> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    text.split(',')
        .map(str::trim)
        .map(|entry| {
            let (device, link) = entry
                .split_once('=')
                .filter(|(device, link)| !device.is_empty() && !link.is_empty())
                .ok_or_else(|| format!("LEMNOS_ORION_LINKS {entry:?}: want device=link"))?;
            Ok(Link {
                device: device.to_owned(),
                link: link.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_period_is_whole_milliseconds_in_range_with_a_quarter_second_by_default() {
        assert_eq!(period(None), Ok(Duration::from_millis(250)));
        assert_eq!(period(Some(" ")), Ok(PERIOD));
        assert_eq!(period(Some("1")), Ok(Duration::from_millis(1)));
        assert_eq!(period(Some("60000")), Ok(Duration::from_secs(60)));
        for bad in ["0", "60001", "0.5", "fast", "-1"] {
            assert!(period(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_samples_period_defaults_below_any_floor_and_accepts_whole_milliseconds() {
        assert_eq!(samples_period(None), Ok(crate::source::SAMPLES_PERIOD));
        assert_eq!(samples_period(Some(" ")), Ok(crate::source::SAMPLES_PERIOD));
        assert_eq!(samples_period(Some("33")), Ok(Duration::from_millis(33)));
        assert_eq!(samples_period(Some("60000")), Ok(Duration::from_secs(60)));
        for bad in ["0", "60001", "0.5", "fast", "-1"] {
            assert!(samples_period(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_lease_is_whole_seconds_with_a_minute_by_default() {
        assert_eq!(lease(None), Ok(Some(LEASE)));
        assert_eq!(lease(Some("  ")), Ok(Some(LEASE)));
        assert_eq!(lease(Some("5")), Ok(Some(Duration::from_secs(5))));
        assert_eq!(lease(Some("0")), Ok(None), "0 turns the lease off");
        assert!(lease(Some("1.5")).is_err());
        assert!(lease(Some("soon")).is_err());
    }

    #[test]
    fn streams_name_the_files_each_device_takes_as_a_stream() {
        assert_eq!(streams(None), Ok(Vec::new()));
        assert_eq!(
            streams(Some("flash=image.img.xz+image.img")),
            Ok(vec![(
                "flash".to_owned(),
                vec!["image.img.xz".to_owned(), "image.img".to_owned()]
            )])
        );
        assert!(streams(Some("flash")).is_err());
        assert!(streams(Some("flash=../x")).is_err());
        assert!(streams(Some("=image.img")).is_err());
    }

    #[test]
    fn links_name_each_usb_device_and_its_link() {
        assert_eq!(links(None), Ok(Vec::new()));
        assert_eq!(
            links(Some("gadget=serial, other=link2")),
            Ok(vec![
                Link {
                    device: "gadget".to_owned(),
                    link: "serial".to_owned(),
                },
                Link {
                    device: "other".to_owned(),
                    link: "link2".to_owned(),
                },
            ])
        );
        assert!(links(Some("gadget")).is_err());
        assert!(links(Some("=serial")).is_err());
        assert!(links(Some("gadget=")).is_err());
    }

    #[test]
    fn files_name_each_device_and_its_directory() {
        assert_eq!(files(None), Ok(Vec::new()));
        assert_eq!(files(Some(" ")), Ok(Vec::new()));
        assert_eq!(
            files(Some("slots=/data/slots/.incoming, other=/x")),
            Ok(vec![
                ("slots".to_owned(), PathBuf::from("/data/slots/.incoming")),
                ("other".to_owned(), PathBuf::from("/x")),
            ])
        );
        assert!(files(Some("slots")).is_err());
        assert!(files(Some("slots=relative")).is_err());
        assert!(files(Some("=/x")).is_err());
    }

    #[test]
    fn an_unset_or_empty_node_id_is_any_node() {
        assert_eq!(node_id(None), None);
        assert_eq!(node_id(Some("")), None);
    }

    #[test]
    fn run_as_needs_a_user_and_splits_the_groups() {
        assert_eq!(run_as(None, Some("lemnos"), Some("lemnos")), None);
        assert_eq!(run_as(Some(""), None, None), None);
        assert_eq!(
            run_as(
                Some("lemnos-orion"),
                Some("lemnos-orion"),
                Some(" lemnos, orion ,,")
            ),
            Some(RunAs {
                user: "lemnos-orion".to_owned(),
                group: Some("lemnos-orion".to_owned()),
                groups: vec!["lemnos".to_owned(), "orion".to_owned()],
            })
        );
    }

    #[test]
    fn a_set_node_id_is_used_as_given() {
        assert_eq!(node_id(Some("node-a")).as_deref(), Some("node-a"));
        assert_eq!(node_id(Some(" node-a")).as_deref(), Some(" node-a"));
    }

    #[test]
    fn an_unset_address_is_the_boards_own_socket() {
        assert_eq!(address(None), Ok(Address::default()));
        assert_eq!(address(Some("")), Ok(Address::default()));
        assert_eq!(
            address(Some("/tmp/o.sock")),
            Ok(Address::Local(PathBuf::from("/tmp/o.sock")))
        );
        assert!(address(Some("nope://x")).is_err());
        // A carrier that cannot publish is refused at start, by name, with what to use instead.
        let refused =
            address(Some("orion+tcp://board.local")).expect_err("the network cannot publish");
        assert!(
            refused.contains("ORION_ADDRESS") && refused.contains("provider"),
            "{refused}"
        );
        assert!(address(Some("orion+tcp://board.local#00")).is_err());
        let signed = format!("serial:/dev/ttyUSB0@115200#{}", "00".repeat(32));
        assert!(
            address(Some(&signed))
                .expect_err("signed serial")
                .contains("signed serial")
        );
        assert!(matches!(
            address(Some("serial:/dev/ttyUSB0")),
            Ok(Address::Serial { key: None, .. })
        ));
    }

    #[test]
    fn log_level_reads_env_and_flag_overrides_it() {
        assert_eq!(parse_log_level(None, []), Ok(LogLevel::Info));
        assert_eq!(parse_log_level(Some(""), []), Ok(LogLevel::Info));
        assert_eq!(parse_log_level(Some("warn"), []), Ok(LogLevel::Warn));
        assert_eq!(
            parse_log_level(
                Some("error"),
                ["--log-level".to_owned(), "debug".to_owned()]
            ),
            Ok(LogLevel::Debug)
        );
        assert_eq!(
            parse_log_level(Some("info"), ["--log-level=error".to_owned()]),
            Ok(LogLevel::Error)
        );
        assert!(parse_log_level(Some("bogus"), []).is_err());
        assert!(parse_log_level(None, ["--log-level".to_owned()]).is_err());
        assert!(parse_log_level(None, ["--unknown".to_owned()]).is_err());
    }
}
