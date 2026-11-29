//! The configuration descriptors a device serves, read for the interfaces and endpoints the checks
//! need. Parsing only: nothing here touches a device.

/// The endpoint fields the checks use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub attributes: u8,
    pub max_packet: u16,
}

impl Endpoint {
    pub fn is_in(self) -> bool {
        self.address & 0x80 != 0
    }

    pub fn transfer(self) -> &'static str {
        match self.attributes & 0x3 {
            0 => "control",
            1 => "isochronous",
            2 => "bulk",
            _ => "interrupt",
        }
    }

    /// Bytes one packet of an isochronous endpoint can carry: the size, times the high-speed
    /// transactions per microframe.
    pub fn packet_bytes(self) -> u32 {
        u32::from(self.max_packet & 0x7ff) * (u32::from(self.max_packet >> 11 & 0x3) + 1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub interfaces: Vec<Interface>,
}

/// Parses one configuration descriptor (the bytes the device returns for it, its descriptors
/// included). Every length is checked against the bytes given.
pub fn parse(bytes: &[u8]) -> Result<Configuration, String> {
    if bytes.len() < 9 || bytes[1] != 2 {
        return Err("not a configuration descriptor".to_owned());
    }
    let mut config = Configuration {
        value: bytes[5],
        interfaces: Vec::new(),
    };
    let mut at = 0;
    while at < bytes.len() {
        let length = usize::from(bytes[at]);
        if length < 2 || at + length > bytes.len() {
            return Err(format!("malformed descriptor at byte {at}"));
        }
        let d = &bytes[at..at + length];
        match d[1] {
            4 if length >= 9 => config.interfaces.push(Interface {
                number: d[2],
                alternate: d[3],
                class: d[5],
                endpoints: Vec::new(),
            }),
            5 if length >= 7 => {
                let Some(interface) = config.interfaces.last_mut() else {
                    return Err("an endpoint before any interface".to_owned());
                };
                interface.endpoints.push(Endpoint {
                    address: d[2],
                    attributes: d[3],
                    max_packet: u16::from_le_bytes([d[4], d[5]]),
                });
            }
            _ => {}
        }
        at += length;
    }
    Ok(config)
}

/// Where configuration `index` sits in the raw descriptors sysfs serves (the device descriptor,
/// then each configuration): its start and its `wTotalLength`.
pub fn config_span(raw: &[u8], index: u8) -> Option<(usize, usize)> {
    let configs = *raw.get(17)?;
    if index >= configs {
        return None;
    }
    let mut at = 18usize;
    for i in 0..=index {
        let total = usize::from(u16::from_le_bytes([*raw.get(at + 2)?, *raw.get(at + 3)?]));
        if i == index {
            return Some((at, total));
        }
        at += total;
    }
    None
}

/// One device, one configuration of three interfaces. Interface
/// 0 is a video control interface with no endpoints, interface 1 a streaming interface whose
/// alternate 1 has an isochronous IN endpoint of 1024 bytes, and interface 2 a vendor interface
/// with a bulk IN, a bulk OUT and an interrupt IN endpoint. The rehearsal serves this.
#[cfg(any(test, feature = "stand-in"))]
pub fn fixture_descriptors() -> Vec<u8> {
    let device: [u8; 18] = [
        18, 1, 0x00, 0x02, 0, 0, 0, 64, // length, type, bcdUSB, classes, bMaxPacketSize0
        0x34, 0x12, 0x78, 0x56, 0x00, 0x01, 0, 0, 0,
        1, // IDs, bcdDevice, strings, configurations
    ];
    let mut config: Vec<u8> = vec![9, 2, 0, 0, 3, 1, 0, 0x80, 50];
    config.extend([9, 4, 0, 0, 0, 0x0e, 0x01, 0, 0]);
    config.extend([9, 4, 1, 0, 0, 0x0e, 0x02, 0, 0]);
    config.extend([9, 4, 1, 1, 1, 0x0e, 0x02, 0, 0]);
    config.extend([7, 5, 0x81, 0x05, 0x00, 0x04, 1]);
    config.extend([9, 4, 2, 0, 3, 0xff, 0, 0, 0]);
    config.extend([7, 5, 0x82, 0x02, 0x00, 0x02, 0]);
    config.extend([7, 5, 0x02, 0x02, 0x00, 0x02, 0]);
    config.extend([7, 5, 0x83, 0x03, 0x08, 0x00, 10]);
    let total = config.len() as u16;
    config[2..4].copy_from_slice(&total.to_le_bytes());
    let mut raw = device.to_vec();
    raw.extend(config);
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_parses_to_its_three_interfaces() {
        let raw = fixture_descriptors();
        let (start, total) = config_span(&raw, 0).expect("config 0");
        assert_eq!(start, 18);
        assert_eq!(start + total, raw.len());
        let config = parse(&raw[start..start + total]).expect("parses");
        assert_eq!(config.value, 1);
        let numbers: Vec<(u8, u8)> = config
            .interfaces
            .iter()
            .map(|i| (i.number, i.alternate))
            .collect();
        assert_eq!(numbers, vec![(0, 0), (1, 0), (1, 1), (2, 0)]);
        let iso = config.interfaces[2].endpoints[0];
        assert_eq!(
            (iso.address, iso.transfer(), iso.is_in()),
            (0x81, "isochronous", true)
        );
        assert_eq!(iso.packet_bytes(), 1024);
        let vendor = &config.interfaces[3].endpoints;
        assert_eq!(
            vendor.iter().map(|e| e.transfer()).collect::<Vec<_>>(),
            vec!["bulk", "bulk", "interrupt"]
        );
    }

    #[test]
    fn a_length_past_the_end_is_refused() {
        let raw = fixture_descriptors();
        let (start, total) = config_span(&raw, 0).expect("config 0");
        let cut = &raw[start..start + total - 1];
        assert!(parse(cut).is_err());
    }

    #[test]
    fn a_span_past_the_last_configuration_is_none() {
        let raw = fixture_descriptors();
        assert!(config_span(&raw, 1).is_none());
    }

    #[test]
    fn high_speed_multiplier_counts_transactions() {
        let e = Endpoint {
            address: 0x81,
            attributes: 1,
            max_packet: 0x1000 | 0x400,
        };
        assert_eq!(e.packet_bytes(), 3 * 1024);
    }
}
