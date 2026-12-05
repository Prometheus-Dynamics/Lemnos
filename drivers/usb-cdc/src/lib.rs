//! A USB serial port and a USB network link at once, over any [`UsbFunction`].
//!
//! Status: `untested on board`. Checked against the hal's USB function double in this crate's
//! tests; `testing/board-runs/USB-CDC.md` is the check for a board.
//!
//! [`Cdc`] is a composite device with two functions, each grouped by an interface association
//! so every host binds its own class driver to each without setup:
//!
//! - **CDC-ACM**, a serial port: [`Cdc::serial_read`] and [`Cdc::serial_write`] move its bytes,
//!   and [`Cdc::serial_open`] says whether the host has the port open (it raised DTR).
//! - **CDC-NCM**, an Ethernet link: [`Cdc`] is an [`EthernetFrames`] and a [`NetLink`]. Put it
//!   under `net-link`'s [`UsbNcmAutoLink`](lemnos_contract_net_link::UsbNcmAutoLink) and the
//!   host is handed an address by DHCP with no route and no resolver, so plugging the board in
//!   gives the host a link to it and changes nothing else:
//!
//! ```ignore
//! loop {
//!     cdc.poll()?;
//!     auto.set_link_up_at(cdc.link_up(), now_ms);
//!     while let Some(n) = cdc.receive_frame(&mut frame)? {
//!         if let ResponderAction::Reply(len) =
//!             auto.handle_ethernet_frame(&frame[..n], now_us, now_ms, &mut reply)
//!         {
//!             cdc.send_frame(&reply[..len])?;
//!         }
//!     }
//!     if let Some(len) = auto.poll_tx(now_ms, &mut reply) {
//!         cdc.send_frame(&reply[..len])?;
//!     }
//! }
//! ```
//!
//! Nothing here waits: every call looks and returns, and [`Cdc::poll`] does what the host asked
//! since the last call. Nothing allocates. The network link carries one datagram per transfer
//! block it sends and reads every datagram of a block the host sends.

#![no_std]
#![forbid(unsafe_code)]

pub mod descriptors;
pub mod ntb;

use core::time::Duration;

use lemnos_contract_net_link::{
    EthernetFrames, Ipv4Config, LinkState, LinkTransport, MAX_ETHERNET_FRAME, MIN_ETHERNET_FRAME,
    NetLink, NetLinkCounters, NetLinkSnapshot,
};
use lemnos_core::{Result, Status, status_of};
use lemnos_hal::blocks::{ControlSetup, UsbFunction, UsbFunctionEvent};
use lemnos_hal::{ErrorKind, HalError};

pub use descriptors::{
    ACM_CONTROL, ACM_DATA, ACM_IN, ACM_NOTIFY, ACM_OUT, Identity, MAX_DESCRIPTORS, NCM_CONTROL,
    NCM_DATA, NCM_IN, NCM_NOTIFY, NCM_OUT,
};

/// How long a control request's data stage is given before it is finished in a later poll.
const STAGE: Duration = Duration::from_millis(2);

/// How the device is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub identity: Identity,
    /// Offer the high-speed configuration too, for a controller that runs at high speed.
    pub high_speed: bool,
    /// The network link's name in its snapshots (`"usb0"`).
    pub link_id: &'static str,
    /// The device's own MAC address on the network link.
    pub device_mac: [u8; 6],
}

/// The serial port's line coding, as the host last set it (CDC PSTN 1.2, 6.3.11). The port
/// carries bytes whatever it says; it is kept for a firmware that bridges to a real UART.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCoding {
    pub baud: u32,
    /// 0: 1 stop bit, 1: 1.5, 2: 2.
    pub stop_bits: u8,
    /// 0: none, 1: odd, 2: even, 3: mark, 4: space.
    pub parity: u8,
    pub data_bits: u8,
}

impl LineCoding {
    /// 115200 8N1, until the host sets one.
    pub const DEFAULT: Self = Self {
        baud: 115_200,
        stop_bits: 0,
        parity: 0,
        data_bits: 8,
    };

    fn bytes(self) -> [u8; 7] {
        let [a, b, c, d] = self.baud.to_le_bytes();
        [a, b, c, d, self.stop_bits, self.parity, self.data_bits]
    }
}

/// A class request whose data comes from the host, waiting for its data stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutRequest {
    LineCoding,
    NtbInputSize,
    /// Taken and its data not used.
    Ignored,
}

/// The two CDC functions over `F`, with `RX` bytes for a transfer block from the host and `TX`
/// for one to it. Both are at least 2048, the smallest block a host may use.
pub struct Cdc<F, const RX: usize = 2048, const TX: usize = 2048> {
    function: F,
    config: Config,
    enabled: bool,
    configured: bool,
    suspended: bool,
    line: LineCoding,
    dtr: bool,
    rts: bool,
    /// A zero-length packet owed on the serial port's IN endpoint, to end a write that filled
    /// whole packets.
    serial_zlp: bool,
    ncm_alternate: u8,
    /// The largest block the host takes, from `SET_NTB_INPUT_SIZE`.
    ntb_in_max: usize,
    sequence: u16,
    out_stage: Option<(OutRequest, u16)>,
    notify: [u8; 16],
    notify_len: usize,
    notify_sent: usize,
    speed_owed: bool,
    connect_owed: Option<bool>,
    rx: [u8; RX],
    rx_got: usize,
    rx_block: usize,
    rx_walk: Option<ntb::Datagrams>,
    tx: [u8; TX],
    tx_len: usize,
    tx_sent: usize,
    counters: NetLinkCounters,
    ipv4: Ipv4Config,
}

fn kind_status<E: HalError>(e: &E) -> Status {
    status_of(e.kind())
}

impl<F: UsbFunction, const RX: usize, const TX: usize> Cdc<F, RX, TX> {
    pub const fn new(function: F, config: Config) -> Self {
        Self {
            function,
            config,
            enabled: false,
            configured: false,
            suspended: false,
            line: LineCoding::DEFAULT,
            dtr: false,
            rts: false,
            serial_zlp: false,
            ncm_alternate: 0,
            ntb_in_max: TX,
            sequence: 0,
            out_stage: None,
            notify: [0; 16],
            notify_len: 0,
            notify_sent: 0,
            speed_owed: false,
            connect_owed: None,
            rx: [0; RX],
            rx_got: 0,
            rx_block: 0,
            rx_walk: None,
            tx: [0; TX],
            tx_len: 0,
            tx_sent: 0,
            counters: NetLinkCounters::zero(),
            ipv4: Ipv4Config::Dhcp,
        }
    }

    /// Presents the device to the host. The errors are the function's `enable`'s.
    pub fn start(&mut self) -> Result<()> {
        let mut bytes = [0u8; MAX_DESCRIPTORS];
        let len = descriptors::write(&self.config.identity, self.config.high_speed, &mut bytes)?;
        self.function
            .enable(&bytes[..len])
            .map_err(|e| kind_status(&e))?;
        self.enabled = true;
        self.reset_state();
        Ok(())
    }

    /// Leaves the bus.
    pub fn stop(&mut self) -> Result<()> {
        self.enabled = false;
        self.reset_state();
        self.function.disable().map_err(|e| kind_status(&e))
    }

    /// The function, for what this type does not wrap.
    pub fn function(&mut self) -> &mut F {
        &mut self.function
    }

    /// Whether the host has configured the device.
    pub const fn configured(&self) -> bool {
        self.configured
    }

    /// Whether the bus is suspended.
    pub const fn suspended(&self) -> bool {
        self.suspended
    }

    /// Whether the network link is up: the host selected its data interface.
    pub const fn link_up(&self) -> bool {
        self.configured && self.ncm_alternate == 1
    }

    /// Whether the host has the serial port open (DTR raised).
    pub const fn serial_open(&self) -> bool {
        self.configured && self.dtr
    }

    /// Whether the host raised RTS.
    pub const fn serial_rts(&self) -> bool {
        self.rts
    }

    pub const fn line_coding(&self) -> LineCoding {
        self.line
    }

    fn reset_state(&mut self) {
        self.configured = false;
        self.suspended = false;
        self.dtr = false;
        self.rts = false;
        self.serial_zlp = false;
        self.out_stage = None;
        self.link_down();
    }

    fn link_down(&mut self) {
        self.ncm_alternate = 0;
        self.ntb_in_max = TX;
        self.sequence = 0;
        self.notify_len = 0;
        self.notify_sent = 0;
        self.speed_owed = false;
        self.connect_owed = None;
        self.rx_got = 0;
        self.rx_walk = None;
        self.tx_len = 0;
        self.tx_sent = 0;
    }

    /// Does what the host asked since the last call: bus events, control requests, and the
    /// notifications and transfer block still owed. `NO_DEVICE` before [`start`](Self::start)
    /// and when the controller has let go of the function.
    pub fn poll(&mut self) -> Result<()> {
        if !self.enabled {
            return Err(Status::NO_DEVICE);
        }
        for _ in 0..16 {
            match self.function.next_event() {
                Ok(Some(event)) => self.event(event),
                Ok(None) => break,
                Err(e) => return Err(kind_status(&e)),
            }
        }
        self.finish_out_stage();
        if self.configured {
            self.pump_notify();
            self.pump_tx();
            if self.serial_zlp && self.function.write(ACM_IN, &[], Duration::ZERO).is_ok() {
                self.serial_zlp = false;
            }
        }
        Ok(())
    }

    fn event(&mut self, event: UsbFunctionEvent) {
        match event {
            UsbFunctionEvent::Configured => {
                self.reset_state();
                self.configured = true;
            }
            UsbFunctionEvent::Deconfigured => self.reset_state(),
            UsbFunctionEvent::Suspended => self.suspended = true,
            UsbFunctionEvent::Resumed => self.suspended = false,
            UsbFunctionEvent::Setup { setup, length } => self.request(setup, length),
        }
    }

    fn reply(&mut self, data: &[u8]) {
        // A stage the host has not ended in time goes on by itself.
        let _ = self.function.control_in(data, STAGE);
    }

    fn accept(&mut self) {
        let _ = self.function.control_out(&mut [], STAGE);
    }

    fn refuse(&mut self) {
        let _ = self.function.control_stall();
    }

    /// Takes the data stage of a request from the host, now or in a later poll.
    fn take(&mut self, request: OutRequest, length: u16) {
        let mut data = [0u8; 8];
        let Some(into) = data.get_mut(..usize::from(length)) else {
            return self.refuse();
        };
        match self.function.control_out(into, STAGE) {
            Ok(n) => self.apply(request, &data[..n]),
            Err(e) if e.kind() == ErrorKind::Timeout => self.out_stage = Some((request, length)),
            Err(_) => {}
        }
    }

    fn finish_out_stage(&mut self) {
        let Some((request, length)) = self.out_stage else {
            return;
        };
        let mut data = [0u8; 8];
        match self.function.control_end(&mut data[..usize::from(length)]) {
            Ok(None) => {}
            Ok(Some(n)) => {
                self.out_stage = None;
                self.apply(request, &data[..n.min(8)]);
            }
            Err(_) => self.out_stage = None,
        }
    }

    fn apply(&mut self, request: OutRequest, data: &[u8]) {
        match request {
            OutRequest::LineCoding => {
                if let [a, b, c, d, stop_bits, parity, data_bits, ..] = *data {
                    self.line = LineCoding {
                        baud: u32::from_le_bytes([a, b, c, d]),
                        stop_bits,
                        parity,
                        data_bits,
                    };
                }
            }
            OutRequest::NtbInputSize => {
                if let [a, b, c, d, ..] = *data {
                    let size = u32::from_le_bytes([a, b, c, d]) as usize;
                    // A host may lower the size, never below a block with one small frame.
                    self.ntb_in_max = size.clamp(ntb::DATAGRAM_OFFSET + 64, TX);
                }
            }
            OutRequest::Ignored => {}
        }
    }

    fn request(&mut self, setup: ControlSetup, length: u16) {
        const STANDARD_TO_INTERFACE: u8 = 0x01;
        const STANDARD_FROM_INTERFACE: u8 = 0x81;
        const CLASS_TO_INTERFACE: u8 = 0x21;
        const CLASS_FROM_INTERFACE: u8 = 0xa1;
        let [interface, _] = setup.index.to_le_bytes();
        let [value, _] = setup.value.to_le_bytes();
        match (setup.request_type, setup.request, interface) {
            // SET_INTERFACE: the network link's data interface goes up at setting 1.
            (STANDARD_TO_INTERFACE, 11, NCM_DATA) if value <= 1 => {
                self.accept();
                self.select_link(value);
            }
            (STANDARD_TO_INTERFACE, 11, i) if i < NCM_DATA && value == 0 => self.accept(),
            // GET_INTERFACE
            (STANDARD_FROM_INTERFACE, 10, NCM_DATA) => self.reply(&[self.ncm_alternate]),
            (STANDARD_FROM_INTERFACE, 10, i) if i < NCM_DATA => self.reply(&[0]),

            // The serial port (CDC PSTN 1.2, 6.3).
            (CLASS_TO_INTERFACE, 0x20, ACM_CONTROL) if length == 7 => {
                self.take(OutRequest::LineCoding, length);
            }
            (CLASS_FROM_INTERFACE, 0x21, ACM_CONTROL) => {
                let bytes = self.line.bytes();
                self.reply(&bytes[..bytes.len().min(usize::from(length))]);
            }
            (CLASS_TO_INTERFACE, 0x22, ACM_CONTROL) => {
                self.dtr = setup.value & 1 != 0;
                self.rts = setup.value & 2 != 0;
                self.accept();
            }
            (CLASS_TO_INTERFACE, 0x23, ACM_CONTROL) => self.accept(),

            // The network link (CDC NCM 1.0, 6.2).
            (CLASS_FROM_INTERFACE, 0x80, NCM_CONTROL) => {
                let parameters = self.ntb_parameters();
                self.reply(&parameters[..parameters.len().min(usize::from(length))]);
            }
            (CLASS_FROM_INTERFACE, 0x83 | 0x89, NCM_CONTROL) => self.reply(&[0, 0]),
            (CLASS_TO_INTERFACE, 0x84 | 0x8a, NCM_CONTROL) if setup.value == 0 => self.accept(),
            (CLASS_FROM_INTERFACE, 0x85, NCM_CONTROL) => {
                let mut size = [0u8; 8];
                size[..4].copy_from_slice(&(self.ntb_in_max as u32).to_le_bytes());
                self.reply(&size[..usize::from(length).clamp(4, 8)]);
            }
            (CLASS_TO_INTERFACE, 0x86, NCM_CONTROL) if matches!(length, 4 | 8) => {
                self.take(OutRequest::NtbInputSize, length);
            }
            (CLASS_FROM_INTERFACE, 0x87, NCM_CONTROL) => {
                self.reply(&descriptors::MAX_DATAGRAM.to_le_bytes());
            }
            (CLASS_TO_INTERFACE, 0x88, NCM_CONTROL) if length == 2 => {
                self.take(OutRequest::Ignored, length);
            }
            (CLASS_TO_INTERFACE, 0x43, NCM_CONTROL) => self.accept(),
            _ => self.refuse(),
        }
    }

    fn ntb_parameters(&self) -> [u8; 28] {
        let mut p = [0u8; 28];
        p[0..2].copy_from_slice(&28u16.to_le_bytes());
        p[2..4].copy_from_slice(&1u16.to_le_bytes()); // NTB16 only
        p[4..8].copy_from_slice(&(TX as u32).to_le_bytes());
        p[8..10].copy_from_slice(&4u16.to_le_bytes()); // datagrams at a multiple of 4
        p[12..14].copy_from_slice(&4u16.to_le_bytes()); // tables at a multiple of 4
        p[16..20].copy_from_slice(&(RX as u32).to_le_bytes());
        p[20..22].copy_from_slice(&4u16.to_le_bytes());
        p[24..26].copy_from_slice(&4u16.to_le_bytes());
        // wNtbOutMaxDatagrams 0: any number of datagrams in a block from the host.
        p
    }

    fn select_link(&mut self, alternate: u8) {
        let was = self.ncm_alternate;
        self.link_down();
        self.ncm_alternate = alternate;
        if alternate == 1 {
            // The data endpoints start over: their toggles go back to DATA0.
            let _ = self.function.set_halt(NCM_OUT, false);
            let _ = self.function.set_halt(NCM_IN, false);
            self.speed_owed = true;
            self.connect_owed = Some(true);
        } else if was == 1 {
            self.connect_owed = Some(false);
        }
    }

    /// Sends the next notification owed, one at a time.
    fn pump_notify(&mut self) {
        if self.notify_sent < self.notify_len {
            match self.function.write(
                NCM_NOTIFY,
                &self.notify[self.notify_sent..self.notify_len],
                Duration::ZERO,
            ) {
                Ok(n) => self.notify_sent += n,
                Err(e) if e.kind() == ErrorKind::Timeout => return,
                Err(_) => self.notify_len = 0,
            }
            if self.notify_sent < self.notify_len {
                return;
            }
        }
        let iface = u16::from(NCM_CONTROL).to_le_bytes();
        if core::mem::take(&mut self.speed_owed) {
            // CONNECTION_SPEED_CHANGE: the bus's bit rate both ways.
            let rate: u32 = if self.config.high_speed {
                480_000_000
            } else {
                12_000_000
            };
            self.notify = [0; 16];
            self.notify[..8].copy_from_slice(&[0xa1, 0x2a, 0, 0, iface[0], iface[1], 8, 0]);
            self.notify[8..12].copy_from_slice(&rate.to_le_bytes());
            self.notify[12..16].copy_from_slice(&rate.to_le_bytes());
            self.notify_len = 16;
        } else if let Some(up) = self.connect_owed.take() {
            // NETWORK_CONNECTION.
            self.notify[..8].copy_from_slice(&[
                0xa1,
                0x00,
                u8::from(up),
                0,
                iface[0],
                iface[1],
                0,
                0,
            ]);
            self.notify_len = 8;
        } else {
            return;
        }
        self.notify_sent = 0;
        self.pump_notify();
    }

    fn pump_tx(&mut self) {
        if self.tx_sent >= self.tx_len {
            return;
        }
        match self
            .function
            .write(NCM_IN, &self.tx[self.tx_sent..self.tx_len], Duration::ZERO)
        {
            Ok(n) => self.tx_sent += n,
            Err(e) if e.kind() == ErrorKind::Timeout => {}
            Err(_) => {
                self.counters.record_tx_error();
                self.tx_len = 0;
                self.tx_sent = 0;
            }
        }
    }

    /// Reads the host's packets until a whole block is in `rx`. `false` when nothing more has
    /// come.
    fn fill(&mut self) -> Result<bool> {
        for _ in 0..(RX / 64 + 4) {
            if self.rx_got >= RX {
                self.counters.record_rx_error();
                self.rx_got = 0;
            }
            let read = self
                .function
                .read(NCM_OUT, &mut self.rx[self.rx_got..], Duration::ZERO);
            match read {
                Ok(0) if self.rx_got == 0 => continue,
                Ok(0) => {
                    // The transfer ended before the block did.
                    self.counters.record_rx_error();
                    self.rx_got = 0;
                }
                Ok(n) => {
                    self.rx_got += n;
                    match ntb::block_len(&self.rx[..self.rx_got]) {
                        Ok(None) => {}
                        Ok(Some(len)) if len > RX => {
                            self.counters.record_rx_error();
                            self.rx_got = 0;
                        }
                        Ok(Some(len)) if self.rx_got >= len => {
                            self.rx_block = len;
                            self.rx_walk = Some(ntb::Datagrams::new(&self.rx[..len]));
                            return Ok(true);
                        }
                        Ok(Some(_)) => {}
                        Err(_) => {
                            self.counters.record_rx_error();
                            self.rx_got = 0;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Timeout => return Ok(false),
                Err(e) => return Err(kind_status(&e)),
            }
        }
        Ok(false)
    }

    /// Reads what the host sent to the serial port into `out`, which should hold a whole packet
    /// (512 bytes at high speed, 64 at full): a packet's bytes past `out` are lost. Returns how
    /// many came, 0 when nothing has. `NO_DEVICE` while not configured.
    pub fn serial_read(&mut self, out: &mut [u8]) -> Result<usize> {
        if !self.configured {
            return Err(Status::NO_DEVICE);
        }
        match self.function.read(ACM_OUT, out, Duration::ZERO) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == ErrorKind::Timeout => Ok(0),
            Err(e) => Err(kind_status(&e)),
        }
    }

    /// Hands `data` to the serial port, as much as the controller takes now: returns how many
    /// bytes it took, 0 when it took none. `NO_DEVICE` while not configured.
    pub fn serial_write(&mut self, data: &[u8]) -> Result<usize> {
        if !self.configured {
            return Err(Status::NO_DEVICE);
        }
        if data.is_empty() {
            return Ok(0);
        }
        match self.function.write(ACM_IN, data, Duration::ZERO) {
            Ok(n) => {
                // A write that ends on a whole packet leaves the host's read waiting for more:
                // a zero-length packet ends it.
                self.serial_zlp = n == data.len() && n.is_multiple_of(64);
                Ok(n)
            }
            Err(e) if e.kind() == ErrorKind::Timeout => Ok(0),
            Err(e) => Err(kind_status(&e)),
        }
    }
}

impl<F: UsbFunction, const RX: usize, const TX: usize> EthernetFrames for Cdc<F, RX, TX> {
    /// One frame in one transfer block. `BUSY` while the block before it is still going out.
    /// `INVALID_ARGUMENT` also for a frame that does not fit the largest block the host takes.
    fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        if !self.link_up() {
            return Err(Status::NO_DEVICE);
        }
        if !(MIN_ETHERNET_FRAME..=MAX_ETHERNET_FRAME).contains(&frame.len()) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.pump_tx();
        if self.tx_sent < self.tx_len {
            return Err(Status::BUSY);
        }
        let limit = self.ntb_in_max.min(TX);
        let len = ntb::write(frame, self.sequence, &mut self.tx[..limit])
            .ok_or(Status::INVALID_ARGUMENT)?;
        self.sequence = self.sequence.wrapping_add(1);
        self.tx_len = len;
        self.tx_sent = 0;
        self.counters.record_tx(frame.len() as u32);
        self.pump_tx();
        Ok(())
    }

    fn receive_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if !self.link_up() {
            return Err(Status::NO_DEVICE);
        }
        for _ in 0..64 {
            if let Some(mut walk) = self.rx_walk {
                let block = &self.rx[..self.rx_block];
                if let Some((offset, len)) = walk.next(block) {
                    self.rx_walk = Some(walk);
                    if !(MIN_ETHERNET_FRAME..=out.len()).contains(&len) {
                        self.counters.record_rx_error();
                        continue;
                    }
                    out[..len].copy_from_slice(&block[offset..offset + len]);
                    self.counters.record_rx(len as u32);
                    return Ok(Some(len));
                }
                if walk.malformed().is_some() {
                    self.counters.record_rx_error();
                }
                self.rx_walk = None;
                self.rx_got = 0;
            }
            if !self.fill()? {
                return Ok(None);
            }
        }
        Ok(None)
    }
}

impl<F: UsbFunction, const RX: usize, const TX: usize> NetLink for Cdc<F, RX, TX> {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        let mut snapshot = NetLinkSnapshot::new(self.config.link_id, LinkTransport::UsbCdcNcm);
        snapshot.mac = Some(self.config.device_mac);
        if self.link_up() {
            snapshot.state = LinkState::Up;
            snapshot.speed_mbps = if self.config.high_speed { 480 } else { 12 };
            snapshot.full_duplex = true;
        }
        snapshot.config = self.ipv4;
        if let Ipv4Config::Static {
            addr,
            prefix_len,
            gateway,
            ..
        } = self.ipv4
        {
            snapshot.ipv4 = Some(addr);
            snapshot.prefix_len = prefix_len;
            snapshot.gateway = gateway;
        }
        snapshot.counters = self.counters;
        Ok(snapshot)
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        self.ipv4 = config.validate()?;
        Ok(())
    }
}
