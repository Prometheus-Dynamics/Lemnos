//! What the gadget's stall watch reads and sends on Linux ([`UsbFunction::net_counters`],
//! [`UsbFunction::net_probe`], [`UsbFunction::controller_interrupts`]).
//!
//! - The counts are the NCM interface's own, from `/sys/class/net/IF/carrier` and
//!   `statistics/{tx_packets,rx_packets,tx_errors,tx_dropped}`. The files are opened once and read
//!   again from the start each time, so a check allocates nothing. `carrier` reads as an error while
//!   the interface is down; that is no carrier.
//! - The probe is one UDP datagram of one byte to `ff02::1` (all nodes on the link), port 9 (discard),
//!   with the interface's index as the scope, so it leaves by that interface whatever the routes say.
//!   It needs no privilege. An interface in a bridge has no IPv6 address of its own on most systems,
//!   so when the send is refused the probe goes to the bridge, which floods it out of every port,
//!   this one included. When neither takes it there is no probe (`false`), and the driver watches the
//!   counts on their own.
//! - The interrupt count is the controller's line in `/proc/interrupts`: the line whose action is
//!   the controller's name (`dev_name`, as a platform controller's driver names its interrupt),
//!   summed over the CPUs. Read in pieces into a fixed buffer.
//!
//! [`UsbFunction::net_counters`]: lemnos_hal::UsbFunction::net_counters
//! [`UsbFunction::net_probe`]: lemnos_hal::UsbFunction::net_probe
//! [`UsbFunction::controller_interrupts`]: lemnos_hal::UsbFunction::controller_interrupts

use std::fs::{self, File};
use std::io::Read;
use std::net::{Ipv6Addr, SocketAddrV6, UdpSocket};
use std::os::unix::fs::FileExt;
use std::path::Path;

use lemnos_hal::NetCounters;

/// All nodes on the link.
const ALL_NODES: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
/// The discard port: nothing answers.
const DISCARD: u16 = 9;
/// The longest `/proc/interrupts` line looked at whole; a longer one is skipped.
const LINE: usize = 1024;

/// The open files and the socket of one network interface's watch.
pub(crate) struct NetWatch {
    carrier: File,
    tx_packets: File,
    rx_packets: File,
    tx_errors: File,
    tx_dropped: File,
    /// The interface's index, and its bridge's when it is in one.
    scopes: [Option<u32>; 2],
    socket: Option<UdpSocket>,
    /// The controller's name, as its interrupt line names it.
    controller: String,
    /// Where the interrupt counts are (`/proc/interrupts`).
    interrupts: std::path::PathBuf,
}

/// The number at the start of a sysfs attribute, read again from the start.
fn number(file: &File) -> Option<u64> {
    let mut bytes = [0u8; 32];
    let n = file.read_at(&mut bytes, 0).ok()?;
    let text = core::str::from_utf8(&bytes[..n]).ok()?;
    text.trim().parse().ok()
}

fn index_of(net_class: &Path, name: &str) -> Option<u32> {
    fs::read_to_string(net_class.join(name).join("ifindex"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

impl NetWatch {
    /// The watch of interface `ifname` under `net_class` (`/sys/class/net`), for the controller
    /// named `controller`. `None` when the interface's files can't be opened.
    pub(crate) fn open(
        net_class: &Path,
        ifname: &str,
        controller: &str,
        interrupts: &Path,
    ) -> Option<Self> {
        let dir = net_class.join(ifname);
        let stat = |name: &str| File::open(dir.join("statistics").join(name)).ok();
        let master = fs::read_link(dir.join("master"))
            .ok()
            .and_then(|link| link.file_name().map(|n| n.to_string_lossy().into_owned()))
            .and_then(|name| index_of(net_class, &name));
        Some(Self {
            carrier: File::open(dir.join("carrier")).ok()?,
            tx_packets: stat("tx_packets")?,
            rx_packets: stat("rx_packets")?,
            tx_errors: stat("tx_errors")?,
            tx_dropped: stat("tx_dropped")?,
            scopes: [index_of(net_class, ifname), master],
            socket: None,
            controller: controller.to_owned(),
            interrupts: interrupts.to_owned(),
        })
    }

    /// The counts now. `None` when a count can't be read (the interface went away).
    pub(crate) fn counters(&self) -> Option<NetCounters> {
        Some(NetCounters {
            carrier: number(&self.carrier) == Some(1),
            tx_packets: number(&self.tx_packets)?,
            rx_packets: number(&self.rx_packets)?,
            tx_errors: number(&self.tx_errors)?,
            tx_dropped: number(&self.tx_dropped)?,
        })
    }

    /// Sends the probe: by the interface, else by its bridge. Whether one took it.
    pub(crate) fn probe(&mut self) -> bool {
        if self.socket.is_none() {
            // Never blocking: on a stalled IN path the probes queue unsent, and a full send buffer
            // must cost the daemon's loop nothing.
            self.socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
                .and_then(|socket| socket.set_nonblocking(true).map(|()| socket))
                .ok();
        }
        let Some(socket) = self.socket.as_ref() else {
            return false;
        };
        self.scopes.iter().flatten().any(|&scope| {
            socket
                .send_to(&[0], SocketAddrV6::new(ALL_NODES, DISCARD, 0, scope))
                .is_ok()
        })
    }

    /// The controller's interrupts since the system started, summed over the CPUs. `None` when no
    /// line names the controller.
    pub(crate) fn interrupts(&self) -> Option<u64> {
        let mut file = File::open(&self.interrupts).ok()?;
        let mut chunk = [0u8; 4096];
        let mut line = [0u8; LINE];
        let mut len = 0usize;
        let mut long = false;
        let mut found = None;
        loop {
            let n = file.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            for &byte in &chunk[..n] {
                if byte == b'\n' {
                    if !long && found.is_none() {
                        found = count_of(&line[..len], &self.controller);
                    }
                    len = 0;
                    long = false;
                } else if len < LINE {
                    line[len] = byte;
                    len += 1;
                } else {
                    long = true;
                }
            }
        }
        if !long && found.is_none() && len > 0 {
            found = count_of(&line[..len], &self.controller);
        }
        found
    }
}

/// The sum of the per-CPU counts on one `/proc/interrupts` line, when a word of it after the counts
/// is `name`.
pub(crate) fn count_of(line: &[u8], name: &str) -> Option<u64> {
    let text = core::str::from_utf8(line).ok()?;
    let mut words = text.split_ascii_whitespace();
    let first = words.next()?;
    if !first.ends_with(':') {
        return None;
    }
    // The counts, one per CPU, run up to the first word that is not a number; the chip, its line
    // and the actions follow.
    let mut sum = 0u64;
    let mut counting = true;
    let mut named = false;
    for word in words {
        if counting && let Ok(n) = word.parse::<u64>() {
            sum = sum.saturating_add(n);
            continue;
        }
        counting = false;
        named |= word.trim_end_matches(',') == name;
    }
    named.then_some(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_line_is_summed_over_the_cpus_when_its_action_is_the_controller() {
        let line = b" 159:        120         35          0          9     GICv2 105 Level     1000480000.usb, dwc2_hsotg:usb1";
        assert_eq!(count_of(line, "1000480000.usb"), Some(164));
        let line = b" 159:        120         35     GICv2 105 Level     1000480000.usb";
        assert_eq!(count_of(line, "1000480000.usb"), Some(155));
        assert_eq!(count_of(line, "1000490000.usb"), None);
        assert_eq!(count_of(b"           CPU0       CPU1", "CPU0"), None);
        assert_eq!(count_of(b"ERR:          0", "0"), None);
    }

    #[test]
    fn the_counts_are_read_again_from_the_start_and_a_down_interface_has_no_carrier() {
        let dir = lemnos_scratch::Scratch::adopt(
            std::env::temp_dir().join(format!("lemnos-gadget-watch-{}", std::process::id())),
        );
        let net = dir.join("net");
        let iface = net.join("lemnos0");
        fs::create_dir_all(iface.join("statistics")).unwrap();
        fs::write(iface.join("ifindex"), "7\n").unwrap();
        fs::write(iface.join("carrier"), "1\n").unwrap();
        for name in ["tx_packets", "rx_packets", "tx_errors", "tx_dropped"] {
            fs::write(iface.join("statistics").join(name), "5\n").unwrap();
        }
        let irqs = dir.join("interrupts");
        fs::write(
            &irqs,
            "           CPU0       CPU1\n  42:  10  20  GICv2 1 Level  fe.usb\n  43:  1  1  GICv2 2 Level  other\n",
        )
        .unwrap();
        let watch = NetWatch::open(&net, "lemnos0", "fe.usb", &irqs).unwrap();
        let first = watch.counters().unwrap();
        assert!(first.carrier);
        assert_eq!(first.tx_packets, 5);
        fs::write(iface.join("statistics").join("tx_packets"), "6\n").unwrap();
        fs::write(iface.join("carrier"), "").unwrap();
        let next = watch.counters().unwrap();
        assert_eq!(next.tx_packets, 6, "read again from the start");
        assert!(!next.carrier, "unreadable carrier is none");
        assert_eq!(watch.interrupts(), Some(30));
        assert_eq!(watch.scopes, [Some(7), None]);
    }
}
