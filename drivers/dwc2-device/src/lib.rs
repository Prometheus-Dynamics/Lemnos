//! The Synopsys DesignWare USB 2.0 OTG core (DWC2) as a USB device, full or high speed.
//!
//! Status: `untested on board`. Checked against a register model of the core in this crate's
//! tests; `testing/board-runs/DWC2-DEVICE.md` is the check for a board.
//!
//! [`Dwc2`] drives the core's device mode in its FIFO mode (the CPU moves every packet through
//! the core's data FIFO, no DMA), and is a [`FunctionPort`] of the microcontroller backend: put it
//! in [`lemnos_mcu::usb::Function`] and the result is a [`lemnos_hal::UsbFunction`], so any
//! USB function written over that trait runs on it. The port answers the requests every device
//! answers itself (`SET_ADDRESS`, `SET_CONFIGURATION`, `GET_CONFIGURATION`, `GET_STATUS`, the
//! endpoint halt features) and hands every other one up.
//!
//! The driver reaches the core only through a [`Registers`] window over the core's whole
//! register space, data FIFO windows included (`0x0000` to `0x1fff` and one `0x1000` window per
//! IN endpoint used, so `0x1000 * (endpoints + 1)` bytes). What sits around the core on a chip is
//! the firmware's to set up before [`Dwc2::init`]: its clocks and resets, the PHY (an internal
//! UTMI+ PHY or full-speed transceiver, and any routing of the pins to it), and the VBUS sensing
//! wiring.
//!
//! What it does not do:
//!
//! - Isochronous endpoints: [`FunctionPort::configure`] refuses them with `Unsupported`.
//! - Packets over 512 bytes, which only isochronous and high-bandwidth endpoints have.
//! - The core's shared-FIFO mode: a core without dedicated transmit FIFOs is refused at
//!   [`Dwc2::init`].
//!
//! Register facts are from Linux v7.3.5 `drivers/usb/dwc2/hw.h` and `drivers/usb/dwc2/core.c`
//! (GPL-2.0). The order of the high-speed core's bring-up after its PHY is powered (core soft
//! reset waiting on `CSFTRST_DONE`, then the forced mode and its 25 ms settle) follows the
//! high-speed host bring-up HeliOS's bench firmware ran on the reference board.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_hal::Registers;
use lemnos_hal::blocks::{ControlSetup, UsbSpeed};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::{ErrorKind, HalError};
use lemnos_mcu::usb::{Endpoint, FunctionPort, PortEvent, TransferKind};

/// The core's register offsets and bits (Linux `drivers/usb/dwc2/hw.h`).
pub mod reg {
    pub const GOTGCTL: usize = 0x000;
    pub const GAHBCFG: usize = 0x008;
    pub const GUSBCFG: usize = 0x00c;
    pub const GRSTCTL: usize = 0x010;
    pub const GINTSTS: usize = 0x014;
    pub const GINTMSK: usize = 0x018;
    /// Pops the receive FIFO's next status word.
    pub const GRXSTSP: usize = 0x020;
    pub const GRXFSIZ: usize = 0x024;
    pub const GNPTXFSIZ: usize = 0x028;
    pub const GSNPSID: usize = 0x040;
    pub const GHWCFG2: usize = 0x048;
    pub const GHWCFG3: usize = 0x04c;
    pub const GHWCFG4: usize = 0x050;
    pub const DCFG: usize = 0x800;
    pub const DCTL: usize = 0x804;
    pub const DSTS: usize = 0x808;
    pub const DIEPMSK: usize = 0x810;
    pub const DOEPMSK: usize = 0x814;
    pub const DAINTMSK: usize = 0x81c;
    pub const PCGCTL: usize = 0xe00;

    /// Transmit FIFO `n`'s size and start (`n` from 1).
    pub const fn dptxfsiz(n: usize) -> usize {
        0x104 + (n - 1) * 4
    }
    pub const fn diepctl(ep: usize) -> usize {
        0x900 + ep * 0x20
    }
    pub const fn diepint(ep: usize) -> usize {
        0x908 + ep * 0x20
    }
    pub const fn dieptsiz(ep: usize) -> usize {
        0x910 + ep * 0x20
    }
    /// Free space in IN endpoint `ep`'s transmit FIFO, in words.
    pub const fn dtxfsts(ep: usize) -> usize {
        0x918 + ep * 0x20
    }
    pub const fn doepctl(ep: usize) -> usize {
        0xb00 + ep * 0x20
    }
    pub const fn doepint(ep: usize) -> usize {
        0xb08 + ep * 0x20
    }
    pub const fn doeptsiz(ep: usize) -> usize {
        0xb10 + ep * 0x20
    }
    /// The data FIFO window: a write pushes to IN endpoint `ep`'s transmit FIFO; a read of
    /// window 0 pops the receive FIFO.
    pub const fn fifo(ep: usize) -> usize {
        0x1000 + ep * 0x1000
    }

    pub const GOTGCTL_BVALOVAL: u32 = 1 << 7;
    pub const GOTGCTL_BVALOEN: u32 = 1 << 6;
    pub const GOTGCTL_VBVALOVAL: u32 = 1 << 3;
    pub const GOTGCTL_VBVALOEN: u32 = 1 << 2;

    pub const GAHBCFG_GLBL_INTR_EN: u32 = 1 << 0;

    pub const GUSBCFG_FORCEDEVMODE: u32 = 1 << 30;
    pub const GUSBCFG_FORCEHOSTMODE: u32 = 1 << 29;
    pub const GUSBCFG_USBTRDTIM_SHIFT: u32 = 10;
    pub const GUSBCFG_USBTRDTIM_MASK: u32 = 0xf << 10;
    pub const GUSBCFG_PHYSEL: u32 = 1 << 6;
    pub const GUSBCFG_ULPI_UTMI_SEL: u32 = 1 << 4;
    pub const GUSBCFG_PHYIF16: u32 = 1 << 3;
    pub const GUSBCFG_TOUTCAL_MASK: u32 = 0x7;

    pub const GRSTCTL_AHBIDLE: u32 = 1 << 31;
    pub const GRSTCTL_CSFTRST_DONE: u32 = 1 << 29;
    pub const GRSTCTL_TXFNUM_SHIFT: u32 = 6;
    /// `TXFNUM` value that flushes every transmit FIFO.
    pub const GRSTCTL_TXFNUM_ALL: u32 = 0x10;
    pub const GRSTCTL_TXFFLSH: u32 = 1 << 5;
    pub const GRSTCTL_RXFFLSH: u32 = 1 << 4;
    pub const GRSTCTL_CSFTRST: u32 = 1 << 0;

    pub const GINTSTS_WKUPINT: u32 = 1 << 31;
    pub const GINTSTS_OEPINT: u32 = 1 << 19;
    pub const GINTSTS_IEPINT: u32 = 1 << 18;
    pub const GINTSTS_ENUMDONE: u32 = 1 << 13;
    pub const GINTSTS_USBRST: u32 = 1 << 12;
    pub const GINTSTS_USBSUSP: u32 = 1 << 11;
    pub const GINTSTS_RXFLVL: u32 = 1 << 4;
    pub const GINTSTS_CURMODE_HOST: u32 = 1 << 0;

    pub const GRXSTS_PKTSTS_SHIFT: u32 = 17;
    pub const GRXSTS_BYTECNT_SHIFT: u32 = 4;
    pub const PKTSTS_OUT_DATA: u32 = 2;
    pub const PKTSTS_OUT_DONE: u32 = 3;
    pub const PKTSTS_SETUP_DONE: u32 = 4;
    pub const PKTSTS_SETUP_DATA: u32 = 6;

    pub const GHWCFG2_NUM_DEV_EP_SHIFT: u32 = 10;
    pub const GHWCFG4_NUM_IN_EPS_SHIFT: u32 = 26;
    pub const GHWCFG4_DED_FIFO_EN: u32 = 1 << 25;

    pub const DCFG_DEVADDR_SHIFT: u32 = 4;
    pub const DCFG_DEVADDR_MASK: u32 = 0x7f << 4;
    pub const DCFG_DEVSPD_HS: u32 = 0;
    pub const DCFG_DEVSPD_FS: u32 = 1;
    pub const DCFG_DEVSPD_FS48: u32 = 3;

    pub const DCTL_SFTDISCON: u32 = 1 << 1;

    pub const DSTS_ENUMSPD_SHIFT: u32 = 1;

    pub const DXEPCTL_EPENA: u32 = 1 << 31;
    pub const DXEPCTL_EPDIS: u32 = 1 << 30;
    pub const DXEPCTL_SETD0PID: u32 = 1 << 28;
    pub const DXEPCTL_SNAK: u32 = 1 << 27;
    pub const DXEPCTL_CNAK: u32 = 1 << 26;
    pub const DXEPCTL_TXFNUM_SHIFT: u32 = 22;
    pub const DXEPCTL_STALL: u32 = 1 << 21;
    pub const DXEPCTL_EPTYPE_SHIFT: u32 = 18;
    pub const DXEPCTL_USBACTEP: u32 = 1 << 15;

    pub const DXEPTSIZ_MC_ONE: u32 = 1 << 29;
    pub const DXEPTSIZ_PKTCNT_SHIFT: u32 = 19;
    pub const DOEPTSIZ0_SUPCNT_THREE: u32 = 3 << 29;

    pub const DXEPINT_SETUP: u32 = 1 << 3;
    pub const DXEPINT_XFERCOMPL: u32 = 1 << 0;
}

use reg::*;

/// The largest packet the driver moves: a high-speed bulk packet.
pub const MAX_PACKET: usize = 512;
/// Endpoint 0's packet size, at both speeds.
const EP0_PACKET: usize = 64;
/// Looks each register wait takes before it gives up, a microsecond apart in `init`: 100 ms.
const WAIT_POLLS: u32 = 100_000;
/// Words of transmit FIFO a FIFO is given at least, the core's smallest depth.
const MIN_TX_FIFO_WORDS: u32 = 16;
/// The core identities this driver knows: the high bits of `GSNPSID` (`OT2`, `OT3`, `OT4`).
const KNOWN_CORES: [u32; 3] = [0x4f54_2000, 0x4f54_3000, 0x4f54_4000];

/// How the core reaches the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phy {
    /// A UTMI+ PHY with a 16-bit interface, at high or full speed.
    Utmi16,
    /// A UTMI+ PHY with an 8-bit interface, at high or full speed.
    Utmi8,
    /// A dedicated full-speed transceiver: full speed only.
    FullSpeed,
}

/// Where the core learns that a host is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VbusSense {
    /// The session is valid always: the core's B-session and VBUS-valid inputs are held valid by
    /// its override bits. For a board that wires no VBUS sensing to the core.
    Forced,
    /// The core's own inputs, as the chip wires them.
    Sensed,
}

/// How the core is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub phy: Phy,
    /// Whether to offer high speed. Needs a UTMI+ PHY.
    pub high_speed: bool,
    pub vbus: VbusSense,
}

impl Config {
    /// A full-speed core with its own transceiver and no VBUS sensing.
    pub const fn full_speed() -> Self {
        Self {
            phy: Phy::FullSpeed,
            high_speed: false,
            vbus: VbusSense::Forced,
        }
    }

    /// A high-speed core on a 16-bit UTMI+ PHY with no VBUS sensing.
    pub const fn high_speed() -> Self {
        Self {
            phy: Phy::Utmi16,
            high_speed: true,
            vbus: VbusSense::Forced,
        }
    }

    /// The same, with `vbus` sensing.
    #[must_use]
    pub const fn with_vbus(mut self, vbus: VbusSense) -> Self {
        self.vbus = vbus;
        self
    }
}

/// What the core says about itself, read by [`Dwc2::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreInfo {
    /// `GSNPSID`: `0x4f54` then the release, as `0x4f54_430a` for 4.30a.
    pub id: u32,
    /// Endpoints besides endpoint 0.
    pub endpoints: u8,
    /// Transmit FIFOs besides endpoint 0's: how many IN endpoints can be in use at once.
    pub in_fifos: u8,
    /// The data FIFO's size, in 32-bit words.
    pub fifo_words: u16,
    /// The widest transfer size and packet count the core counts.
    max_transfer: u32,
    max_packets: u32,
}

/// Endpoint 0's control transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ep0 {
    Idle,
    /// A request handed up, waiting for the function. `reported` once `poll` has given it.
    /// For a request with data from the host, `got` bytes of it have come into `buffer`: the
    /// host sends them right after the setup, before the function has looked.
    Pending {
        setup: ControlSetup,
        length: u16,
        reported: bool,
        got: u16,
    },
    /// An IN data stage from `buffer[..len]`: `sent` bytes done, `chunk` more in flight, and a
    /// zero-length packet still owed when `zlp`.
    In {
        len: u16,
        sent: u16,
        chunk: u16,
        zlp: bool,
    },
    /// An OUT data stage into `buffer`: `got` of `len` bytes so far.
    Out {
        len: u16,
        got: u16,
    },
}

/// One OUT endpoint's packet, held until the function reads it.
#[derive(Debug, Clone, Copy)]
struct OutSlot {
    /// Endpoint number, or 0 for a free slot.
    number: u8,
    held: Option<u16>,
    data: [u8; MAX_PACKET],
}

impl OutSlot {
    const FREE: Self = Self {
        number: 0,
        held: None,
        data: [0; MAX_PACKET],
    };
}

/// Bus events not yet given to [`FunctionPort::poll`], oldest first.
#[derive(Debug, Clone, Copy)]
struct Events {
    items: [Option<PortEvent>; 8],
    len: usize,
}

impl Events {
    const fn new() -> Self {
        Self {
            items: [None; 8],
            len: 0,
        }
    }

    fn push(&mut self, event: PortEvent) {
        if self.len == self.items.len() {
            // The oldest goes: a later state says more than an earlier one.
            self.items.copy_within(1.., 0);
            self.len -= 1;
        }
        self.items[self.len] = Some(event);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<PortEvent> {
        if self.len == 0 {
            return None;
        }
        let event = self.items[0];
        self.items.copy_within(1.., 0);
        self.len -= 1;
        self.items[self.len] = None;
        event
    }

    /// Takes out a request not yet given, which a newer one replaces.
    fn drop_setup(&mut self) {
        let mut kept = 0;
        for i in 0..self.len {
            if !matches!(self.items[i], Some(PortEvent::Setup { .. })) {
                self.items[kept] = self.items[i];
                kept += 1;
            }
        }
        for item in &mut self.items[kept..self.len] {
            *item = None;
        }
        self.len = kept;
    }

    fn clear(&mut self) {
        *self = Self::new();
    }
}

/// The core in device mode, holding `OUT` OUT endpoints' packets and `EP0` bytes of a control
/// transfer's data stage.
pub struct Dwc2<R, const OUT: usize = 4, const EP0: usize = 512> {
    regs: R,
    config: Config,
    info: Option<CoreInfo>,
    speed: UsbSpeed,
    connected: bool,
    configured: bool,
    configuration: u8,
    /// IN endpoints by number, each with its transmit FIFO.
    ins: [Option<(Endpoint, u8)>; 16],
    outs: [Option<Endpoint>; 16],
    slots: [OutSlot; OUT],
    ep0: Ep0,
    buffer: [u8; EP0],
    setup: [u8; 8],
    setup_ready: bool,
    events: Events,
    /// OUT packets dropped: for an endpoint not configured, or past what endpoint 0 holds.
    dropped: u32,
}

const fn kind_bits(kind: TransferKind) -> u32 {
    match kind {
        TransferKind::Control => 0,
        TransferKind::Isochronous => 1,
        TransferKind::Bulk => 2,
        TransferKind::Interrupt => 3,
    }
}

fn err<E: HalError>(e: E) -> ErrorKind {
    e.kind()
}

impl<R: Registers, const OUT: usize, const EP0: usize> Dwc2<R, OUT, EP0> {
    /// The core behind `regs`, set up as `config` says once [`init`](Self::init) has run.
    pub const fn new(regs: R, config: Config) -> Self {
        Self {
            regs,
            config,
            info: None,
            speed: UsbSpeed::Unknown,
            connected: false,
            configured: false,
            configuration: 0,
            ins: [None; 16],
            outs: [None; 16],
            slots: [OutSlot::FREE; OUT],
            ep0: Ep0::Idle,
            buffer: [0; EP0],
            setup: [0; 8],
            setup_ready: false,
            events: Events::new(),
            dropped: 0,
        }
    }

    /// The register window, given back.
    pub fn release(self) -> R {
        self.regs
    }

    /// What [`init`](Self::init) read of the core; `None` before it has run.
    pub const fn info(&self) -> Option<CoreInfo> {
        self.info
    }

    /// OUT packets dropped since the start: for an endpoint not configured, or past what
    /// endpoint 0's buffer holds.
    pub const fn dropped(&self) -> u32 {
        self.dropped
    }

    fn read(&mut self, offset: usize) -> Result<u32, ErrorKind> {
        self.regs.read32(offset).map_err(err)
    }

    fn write(&mut self, offset: usize, value: u32) -> Result<(), ErrorKind> {
        self.regs.write32(offset, value).map_err(err)
    }

    fn modify(&mut self, offset: usize, clear: u32, set: u32) -> Result<(), ErrorKind> {
        self.regs.modify32(offset, clear, set).map_err(err)
    }

    /// Waits until `done` holds for the register at `offset`, a microsecond between looks.
    fn wait<D: DelayNs>(
        &mut self,
        delay: &mut D,
        offset: usize,
        done: impl Fn(u32) -> bool,
    ) -> Result<u32, ErrorKind> {
        for _ in 0..WAIT_POLLS {
            let value = self.read(offset)?;
            if done(value) {
                return Ok(value);
            }
            delay.delay_us(1);
        }
        Err(ErrorKind::Timeout)
    }

    /// Waits for `done` without a delay, for the short waits inside a bus event: a fixed count
    /// of looks.
    fn spin(&mut self, offset: usize, done: impl Fn(u32) -> bool) -> Result<(), ErrorKind> {
        for _ in 0..WAIT_POLLS {
            if done(self.read(offset)?) {
                return Ok(());
            }
        }
        Err(ErrorKind::Timeout)
    }

    /// Resets the core and puts it in device mode, disconnected. The chip's clocks, resets and
    /// PHY must be up. `NotFound` when the window holds no DWC2 core, `Unsupported` for one in
    /// shared-FIFO mode, `Timeout` when the core does not come out of reset. Waits about 50 ms.
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<CoreInfo, ErrorKind> {
        self.info = None;
        let id = self.read(GSNPSID)?;
        if !KNOWN_CORES.contains(&(id & 0xffff_f000)) {
            return Err(ErrorKind::NotFound);
        }
        let hw2 = self.read(GHWCFG2)?;
        let hw3 = self.read(GHWCFG3)?;
        let hw4 = self.read(GHWCFG4)?;
        if hw4 & GHWCFG4_DED_FIFO_EN == 0 {
            return Err(ErrorKind::Unsupported);
        }
        if self.config.high_speed && self.config.phy == Phy::FullSpeed {
            return Err(ErrorKind::InvalidInput);
        }
        let xfer_bits = (hw3 & 0xf) + 11;
        let packet_bits = ((hw3 >> 4) & 0x7) + 4;
        let info = CoreInfo {
            id,
            endpoints: ((hw2 >> GHWCFG2_NUM_DEV_EP_SHIFT) & 0xf) as u8,
            in_fifos: ((hw4 >> GHWCFG4_NUM_IN_EPS_SHIFT) & 0xf) as u8,
            fifo_words: (hw3 >> 16) as u16,
            max_transfer: (1 << xfer_bits) - 1,
            max_packets: (1 << packet_bits) - 1,
        };

        if self.config.vbus == VbusSense::Forced {
            self.modify(
                GOTGCTL,
                0,
                GOTGCTL_BVALOEN | GOTGCTL_BVALOVAL | GOTGCTL_VBVALOEN | GOTGCTL_VBVALOVAL,
            )?;
        }
        // Core soft reset. Cores from 4.20a raise CSFTRST_DONE and keep CSFTRST until it is
        // cleared; older ones clear CSFTRST themselves.
        self.wait(delay, GRSTCTL, |v| v & GRSTCTL_AHBIDLE != 0)?;
        self.write(GRSTCTL, GRSTCTL_CSFTRST)?;
        let done = self.wait(delay, GRSTCTL, |v| {
            v & GRSTCTL_CSFTRST == 0 || v & GRSTCTL_CSFTRST_DONE != 0
        })?;
        if done & GRSTCTL_CSFTRST_DONE != 0 {
            self.write(GRSTCTL, (done & !GRSTCTL_CSFTRST) | GRSTCTL_CSFTRST_DONE)?;
        }
        self.wait(delay, GRSTCTL, |v| v & GRSTCTL_AHBIDLE != 0)?;

        let (phy_bits, turnaround) = match self.config.phy {
            Phy::Utmi16 => (GUSBCFG_PHYIF16, 5),
            Phy::Utmi8 => (0, 9),
            Phy::FullSpeed => (GUSBCFG_PHYSEL, 5),
        };
        self.modify(
            GUSBCFG,
            GUSBCFG_FORCEHOSTMODE
                | GUSBCFG_PHYSEL
                | GUSBCFG_ULPI_UTMI_SEL
                | GUSBCFG_PHYIF16
                | GUSBCFG_USBTRDTIM_MASK
                | GUSBCFG_TOUTCAL_MASK,
            GUSBCFG_FORCEDEVMODE
                | phy_bits
                | (turnaround << GUSBCFG_USBTRDTIM_SHIFT)
                | GUSBCFG_TOUTCAL_MASK,
        )?;
        // The core takes up to 25 ms to change mode.
        delay.delay_ms(50);
        if self.read(GINTSTS)? & GINTSTS_CURMODE_HOST != 0 {
            return Err(ErrorKind::Failed);
        }
        // Restart the PHY clock in case the boot left it stopped.
        self.write(PCGCTL, 0)?;
        let speed = match (self.config.high_speed, self.config.phy) {
            (true, _) => DCFG_DEVSPD_HS,
            (false, Phy::FullSpeed) => DCFG_DEVSPD_FS48,
            (false, _) => DCFG_DEVSPD_FS,
        };
        self.write(DCFG, speed)?;
        self.write(DCTL, DCTL_SFTDISCON)?;
        // Polled: the global interrupt stays off until the firmware asks for it.
        self.write(GAHBCFG, 0)?;
        self.write(
            GINTMSK,
            GINTSTS_USBRST
                | GINTSTS_ENUMDONE
                | GINTSTS_USBSUSP
                | GINTSTS_WKUPINT
                | GINTSTS_RXFLVL
                | GINTSTS_IEPINT
                | GINTSTS_OEPINT,
        )?;
        self.write(DIEPMSK, DXEPINT_XFERCOMPL)?;
        self.write(DOEPMSK, DXEPINT_XFERCOMPL | DXEPINT_SETUP)?;
        self.write(DAINTMSK, u32::MAX)?;
        self.write(GINTSTS, u32::MAX)?;
        self.speed = UsbSpeed::Unknown;
        self.info = Some(info);
        Ok(info)
    }

    /// Turns the core's interrupt line on or off. The driver polls either way; the line only
    /// wakes a firmware that sleeps between polls. The core raises it for a bus event, a packet
    /// in the receive FIFO, or a transfer done.
    pub fn set_interrupt_line(&mut self, on: bool) -> Result<(), ErrorKind> {
        let set = if on { GAHBCFG_GLBL_INTR_EN } else { 0 };
        self.modify(GAHBCFG, GAHBCFG_GLBL_INTR_EN, set)
    }

    /// The packet size of `endpoint` at the speed in force.
    fn packet(&self, endpoint: &Endpoint) -> u32 {
        u32::from(endpoint.max_packet_at(self.speed) & 0x7ff)
    }

    fn largest_packet(endpoint: &Endpoint) -> u32 {
        u32::from(
            endpoint
                .max_packet_at(UsbSpeed::High)
                .max(endpoint.max_packet),
        ) & 0x7ff
    }

    /// Splits the data FIFO: the receive FIFO, endpoint 0's transmit FIFO, and one transmit
    /// FIFO for each IN endpoint, each twice its largest packet when the FIFO has room.
    fn size_fifos(&mut self, info: CoreInfo) -> Result<(), ErrorKind> {
        let total = u32::from(info.fifo_words);
        let outs = self.outs.iter().flatten().count() as u32;
        let largest_out = self
            .outs
            .iter()
            .flatten()
            .map(Self::largest_packet)
            .max()
            .unwrap_or(0)
            .max(EP0_PACKET as u32);
        // The databook's rule for the receive FIFO: room for setup packets of one control
        // endpoint, one largest packet and its status, and the status of each OUT endpoint.
        let rx = 13 + (largest_out / 4 + 1) + 2 * outs + 1;
        let ep0 = MIN_TX_FIFO_WORDS;
        let mut sizes = [0u32; 16];
        let mut need = rx + ep0;
        for (endpoint, fifo) in self.ins.iter().flatten() {
            let words = Self::largest_packet(endpoint)
                .div_ceil(4)
                .max(MIN_TX_FIFO_WORDS);
            sizes[usize::from(*fifo)] = words;
            need += words;
        }
        if need > total {
            return Err(ErrorKind::Unsupported);
        }
        // A second packet's room for each bulk IN endpoint, while there is space.
        for (endpoint, fifo) in self.ins.iter().flatten() {
            let words = sizes[usize::from(*fifo)];
            if endpoint.kind == TransferKind::Bulk && need + words <= total {
                sizes[usize::from(*fifo)] += words;
                need += words;
            }
        }
        self.write(GRXFSIZ, rx)?;
        self.write(GNPTXFSIZ, (ep0 << 16) | rx)?;
        let mut start = rx + ep0;
        for (n, words) in sizes
            .into_iter()
            .enumerate()
            .take(usize::from(info.in_fifos) + 1)
            .skip(1)
        {
            self.write(dptxfsiz(n), (words << 16) | start)?;
            start += words;
        }
        self.flush_fifos()
    }

    fn flush_fifos(&mut self) -> Result<(), ErrorKind> {
        self.write(
            GRSTCTL,
            (GRSTCTL_TXFNUM_ALL << GRSTCTL_TXFNUM_SHIFT) | GRSTCTL_TXFFLSH,
        )?;
        self.spin(GRSTCTL, |v| v & GRSTCTL_TXFFLSH == 0)?;
        self.write(GRSTCTL, GRSTCTL_RXFFLSH)?;
        self.spin(GRSTCTL, |v| v & GRSTCTL_RXFFLSH == 0)
    }

    fn flush_tx(&mut self, fifo: u32) -> Result<(), ErrorKind> {
        self.write(GRSTCTL, (fifo << GRSTCTL_TXFNUM_SHIFT) | GRSTCTL_TXFFLSH)?;
        self.spin(GRSTCTL, |v| v & GRSTCTL_TXFFLSH == 0)
    }

    /// Takes the endpoint whose control register is at `offset` out of use, ending a transfer
    /// it had under way.
    fn deactivate(&mut self, offset: usize) -> Result<(), ErrorKind> {
        let ctl = self.read(offset)?;
        if ctl & DXEPCTL_EPENA != 0 {
            self.write(offset, ctl | DXEPCTL_EPDIS | DXEPCTL_SNAK)?;
            // Bounded: a core that never ends the transfer leaves the endpoint as it is.
            let _ = self.spin(offset, |v| v & DXEPCTL_EPENA == 0);
        }
        self.write(offset, DXEPCTL_SNAK)
    }

    /// Puts every configured endpoint in use, at the speed in force, OUT endpoints ready for a
    /// packet.
    fn activate(&mut self) -> Result<(), ErrorKind> {
        for number in 1..16 {
            if let Some((endpoint, fifo)) = self.ins[number] {
                let ctl = DXEPCTL_USBACTEP
                    | DXEPCTL_SETD0PID
                    | DXEPCTL_SNAK
                    | (u32::from(fifo) << DXEPCTL_TXFNUM_SHIFT)
                    | (kind_bits(endpoint.kind) << DXEPCTL_EPTYPE_SHIFT)
                    | self.packet(&endpoint);
                self.write(diepctl(number), ctl)?;
            }
            if let Some(endpoint) = self.outs[number] {
                let ctl = DXEPCTL_USBACTEP
                    | DXEPCTL_SETD0PID
                    | DXEPCTL_SNAK
                    | (kind_bits(endpoint.kind) << DXEPCTL_EPTYPE_SHIFT)
                    | self.packet(&endpoint);
                self.write(doepctl(number), ctl)?;
                self.arm_out(number)?;
            }
        }
        Ok(())
    }

    fn deactivate_all(&mut self) -> Result<(), ErrorKind> {
        for number in 1..16 {
            if self.ins[number].is_some() {
                self.deactivate(diepctl(number))?;
            }
            if self.outs[number].is_some() {
                self.deactivate(doepctl(number))?;
            }
        }
        for slot in &mut self.slots {
            slot.held = None;
        }
        Ok(())
    }

    /// Lets OUT endpoint `number` take one packet.
    fn arm_out(&mut self, number: usize) -> Result<(), ErrorKind> {
        let Some(endpoint) = self.outs[number] else {
            return Ok(());
        };
        let packet = self.packet(&endpoint);
        self.write(doeptsiz(number), (1 << DXEPTSIZ_PKTCNT_SHIFT) | packet)?;
        self.modify(doepctl(number), 0, DXEPCTL_EPENA | DXEPCTL_CNAK)
    }

    /// Lets endpoint 0 take setup packets and one data or status packet.
    fn arm_ep0_out(&mut self) -> Result<(), ErrorKind> {
        self.write(
            doeptsiz(0),
            DOEPTSIZ0_SUPCNT_THREE | (1 << DXEPTSIZ_PKTCNT_SHIFT) | EP0_PACKET as u32,
        )?;
        self.modify(doepctl(0), 0, DXEPCTL_EPENA | DXEPCTL_CNAK)
    }

    /// Pushes `data` into IN endpoint `ep`'s transmit FIFO, a word at a time.
    fn push(&mut self, ep: usize, data: &[u8]) -> Result<(), ErrorKind> {
        for chunk in data.chunks(4) {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write(fifo(ep), u32::from_le_bytes(word))?;
        }
        Ok(())
    }

    /// Starts an IN transfer of `buffer[from..from + len]` on endpoint 0, one packet.
    fn ep0_send(&mut self, from: usize, len: usize) -> Result<(), ErrorKind> {
        self.write(dieptsiz(0), (1 << DXEPTSIZ_PKTCNT_SHIFT) | len as u32)?;
        self.modify(diepctl(0), 0, DXEPCTL_EPENA | DXEPCTL_CNAK)?;
        for i in (from..from + len).step_by(4) {
            let end = (i + 4).min(from + len);
            let mut word = [0u8; 4];
            word[..end - i].copy_from_slice(&self.buffer[i..end]);
            self.write(fifo(0), u32::from_le_bytes(word))?;
        }
        Ok(())
    }

    /// Sends the status stage of a request with no data or with data from the host.
    fn ep0_status_in(&mut self) -> Result<(), ErrorKind> {
        self.ep0_send(0, 0)?;
        self.ep0 = Ep0::Idle;
        Ok(())
    }

    /// Begins an IN data stage of `len` bytes already in `buffer`, for a request of `length`.
    fn ep0_begin_in(&mut self, len: usize, length: u16) -> Result<(), ErrorKind> {
        let len = len.min(usize::from(length));
        // A stage shorter than asked ends with a short packet: a zero-length one when it is a
        // whole number of packets.
        let zlp = len < usize::from(length) && len % EP0_PACKET == 0;
        let chunk = len.min(EP0_PACKET);
        self.ep0 = Ep0::In {
            len: len as u16,
            sent: 0,
            chunk: chunk as u16,
            zlp,
        };
        self.ep0_send(0, chunk)
    }

    /// Answers a request from bytes of the port's own.
    fn ep0_reply(&mut self, bytes: &[u8], length: u16) -> Result<(), ErrorKind> {
        self.buffer[..bytes.len()].copy_from_slice(bytes);
        self.ep0_begin_in(bytes.len(), length)
    }

    fn ep0_stall(&mut self) -> Result<(), ErrorKind> {
        self.modify(diepctl(0), 0, DXEPCTL_STALL)?;
        self.modify(doepctl(0), 0, DXEPCTL_STALL)?;
        self.ep0 = Ep0::Idle;
        Ok(())
    }

    /// Moves an IN data stage on once its packet is gone.
    fn ep0_progress(&mut self) -> Result<(), ErrorKind> {
        let Ep0::In {
            len,
            sent,
            chunk,
            zlp,
        } = self.ep0
        else {
            return Ok(());
        };
        if self.read(diepctl(0))? & DXEPCTL_EPENA != 0 {
            return Ok(());
        }
        self.write(diepint(0), DXEPINT_XFERCOMPL)?;
        let sent = sent + chunk;
        if sent < len {
            let next = usize::from(len - sent).min(EP0_PACKET);
            self.ep0 = Ep0::In {
                len,
                sent,
                chunk: next as u16,
                zlp,
            };
            return self.ep0_send(usize::from(sent), next);
        }
        if zlp {
            self.ep0 = Ep0::In {
                len,
                sent,
                chunk: 0,
                zlp: false,
            };
            return self.ep0_send(0, 0);
        }
        // The host's status stage comes in on endpoint 0, which stays armed.
        self.ep0 = Ep0::Idle;
        Ok(())
    }

    fn endpoint_halted(&mut self, address: u8) -> Result<Option<bool>, ErrorKind> {
        let number = usize::from(address & 0x0f);
        let offset = if address & 0x80 != 0 {
            if number != 0 && self.ins[number].is_none() {
                return Ok(None);
            }
            diepctl(number)
        } else {
            if number != 0 && self.outs[number].is_none() {
                return Ok(None);
            }
            doepctl(number)
        };
        Ok(Some(self.read(offset)? & DXEPCTL_STALL != 0))
    }

    fn halt(&mut self, address: u8, halted: bool) -> Result<(), ErrorKind> {
        let number = usize::from(address & 0x0f);
        if address & 0x80 != 0 {
            if halted {
                self.modify(diepctl(number), 0, DXEPCTL_STALL)
            } else {
                self.modify(diepctl(number), DXEPCTL_STALL, DXEPCTL_SETD0PID)
            }
        } else if halted {
            self.modify(doepctl(number), 0, DXEPCTL_STALL)
        } else {
            self.modify(doepctl(number), DXEPCTL_STALL, DXEPCTL_SETD0PID)?;
            let armed = self.read(doepctl(number))? & DXEPCTL_EPENA != 0;
            let held = self
                .slots
                .iter()
                .any(|s| usize::from(s.number) == number && s.held.is_some());
            if self.configured && !armed && !held {
                self.arm_out(number)?;
            }
            Ok(())
        }
    }

    /// Acts on the setup packet just received: answers what the port answers, hands up the
    /// rest.
    fn take_setup(&mut self) -> Result<(), ErrorKind> {
        self.setup_ready = false;
        let s = self.setup;
        let setup = ControlSetup {
            request_type: s[0],
            request: s[1],
            value: u16::from_le_bytes([s[2], s[3]]),
            index: u16::from_le_bytes([s[4], s[5]]),
        };
        let length = u16::from_le_bytes([s[6], s[7]]);
        // A new request ends whatever endpoint 0 was doing.
        if matches!(self.ep0, Ep0::In { .. }) {
            self.deactivate(diepctl(0))?;
            self.flush_tx(0)?;
        }
        self.events.drop_setup();
        self.ep0 = Ep0::Idle;
        self.arm_ep0_out()?;

        const STANDARD: u8 = 0x00;
        let [value_low, _] = setup.value.to_le_bytes();
        match (setup.request_type, setup.request) {
            // SET_ADDRESS: the core uses the address once the status stage is done.
            (STANDARD, 5) => {
                self.modify(
                    DCFG,
                    DCFG_DEVADDR_MASK,
                    (u32::from(value_low) & 0x7f) << DCFG_DEVADDR_SHIFT,
                )?;
                self.ep0_status_in()
            }
            // SET_CONFIGURATION
            (STANDARD, 9) => {
                if value_low == 0 {
                    self.deactivate_all()?;
                    if core::mem::take(&mut self.configured) {
                        self.events.push(PortEvent::Deconfigured);
                    }
                } else {
                    if self.configured {
                        self.deactivate_all()?;
                    }
                    self.activate()?;
                    self.configured = true;
                    self.events.push(PortEvent::Configured);
                }
                self.configuration = value_low;
                self.ep0_status_in()
            }
            // GET_CONFIGURATION
            (0x80, 8) => {
                let value = if self.configured {
                    self.configuration
                } else {
                    0
                };
                self.ep0_reply(&[value], length)
            }
            // GET_STATUS of the device or an interface: nothing to report.
            (0x80 | 0x81, 0) => self.ep0_reply(&[0, 0], length),
            // GET_STATUS of an endpoint: its halt.
            (0x82, 0) => {
                let [address, _] = setup.index.to_le_bytes();
                match self.endpoint_halted(address)? {
                    Some(halted) => self.ep0_reply(&[u8::from(halted), 0], length),
                    None => self.ep0_stall(),
                }
            }
            // CLEAR_FEATURE and SET_FEATURE (ENDPOINT_HALT) on an endpoint.
            (0x02, request @ (1 | 3)) if setup.value == 0 => {
                let [address, _] = setup.index.to_le_bytes();
                if address & 0x0f == 0 {
                    return self.ep0_status_in();
                }
                match self.endpoint_halted(address)? {
                    Some(_) => {
                        self.halt(address, request == 3)?;
                        self.ep0_status_in()
                    }
                    None => self.ep0_stall(),
                }
            }
            // CLEAR_FEATURE and SET_FEATURE (DEVICE_REMOTE_WAKEUP) on the device: taken.
            (STANDARD, 1 | 3) if setup.value == 1 => self.ep0_status_in(),
            (STANDARD, 1 | 3) => self.ep0_stall(),
            _ => {
                self.ep0 = Ep0::Pending {
                    setup,
                    length,
                    reported: false,
                    got: 0,
                };
                self.events.push(PortEvent::Setup { setup, length });
                Ok(())
            }
        }
    }

    /// A bus reset: everything the host had set up is gone.
    fn bus_reset(&mut self) -> Result<(), ErrorKind> {
        self.deactivate(diepctl(0))?;
        self.deactivate_all()?;
        self.flush_fifos()?;
        for number in 0..16 {
            self.write(diepint(number), u32::MAX)?;
            self.write(doepint(number), u32::MAX)?;
        }
        self.modify(DCFG, DCFG_DEVADDR_MASK, 0)?;
        self.configured = false;
        self.configuration = 0;
        self.ep0 = Ep0::Idle;
        self.setup_ready = false;
        self.events.clear();
        self.events.push(PortEvent::Reset);
        Ok(())
    }

    /// Takes one entry off the receive FIFO.
    fn receive(&mut self) -> Result<(), ErrorKind> {
        let status = self.read(GRXSTSP)?;
        let number = (status & 0xf) as usize;
        let bytes = ((status >> GRXSTS_BYTECNT_SHIFT) & 0x7ff) as usize;
        match (status >> GRXSTS_PKTSTS_SHIFT) & 0xf {
            PKTSTS_SETUP_DATA => {
                let mut setup = [0u8; 8];
                for i in 0..bytes.div_ceil(4) {
                    let word = self.read(fifo(0))?.to_le_bytes();
                    if i < 2 {
                        setup[i * 4..i * 4 + 4].copy_from_slice(&word);
                    }
                }
                self.setup = setup;
            }
            PKTSTS_SETUP_DONE => self.setup_ready = true,
            PKTSTS_OUT_DATA if number == 0 => {
                let (into, room) = match self.ep0 {
                    Ep0::Out { len, got }
                    | Ep0::Pending {
                        length: len, got, ..
                    } => (usize::from(got), usize::from(len - got)),
                    _ => (0, 0),
                };
                let words = bytes.div_ceil(4);
                for i in 0..words {
                    let word = self.read(fifo(0))?.to_le_bytes();
                    for (j, byte) in word.iter().enumerate() {
                        let at = i * 4 + j;
                        if at < bytes.min(room) && into + at < EP0 {
                            self.buffer[into + at] = *byte;
                        }
                    }
                }
                let taken = bytes.min(room).min(EP0.saturating_sub(into)) as u16;
                match &mut self.ep0 {
                    Ep0::Out { got, .. } | Ep0::Pending { got, .. } => *got += taken,
                    _ => {}
                }
                if usize::from(taken) < bytes {
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            PKTSTS_OUT_DATA => {
                let slot = self
                    .slots
                    .iter()
                    .position(|s| usize::from(s.number) == number && number != 0);
                let words = bytes.div_ceil(4);
                for i in 0..words {
                    let word = self.read(fifo(0))?.to_le_bytes();
                    if let Some(slot) = slot {
                        for (j, byte) in word.iter().enumerate() {
                            let at = i * 4 + j;
                            if at < bytes.min(MAX_PACKET) {
                                self.slots[slot].data[at] = *byte;
                            }
                        }
                    }
                }
                match slot {
                    Some(slot) if self.slots[slot].held.is_none() => {
                        self.slots[slot].held = Some(bytes.min(MAX_PACKET) as u16);
                    }
                    _ => self.dropped = self.dropped.saturating_add(1),
                }
            }
            PKTSTS_OUT_DONE if number == 0 => self.arm_ep0_out()?,
            // An OUT endpoint's transfer done: it is armed again when its packet is read.
            _ => {}
        }
        Ok(())
    }

    /// Does what the core has waiting: bus events, the receive FIFO, endpoint 0's stages.
    fn service(&mut self) -> Result<(), ErrorKind> {
        if self.info.is_none() || !self.connected {
            return Err(ErrorKind::Unavailable);
        }
        let status = self.read(GINTSTS)?;
        if status & GINTSTS_USBRST != 0 {
            self.write(GINTSTS, GINTSTS_USBRST)?;
            self.bus_reset()?;
        }
        if status & GINTSTS_ENUMDONE != 0 {
            self.write(GINTSTS, GINTSTS_ENUMDONE)?;
            self.speed = match (self.read(DSTS)? >> DSTS_ENUMSPD_SHIFT) & 0x3 {
                0 => UsbSpeed::High,
                2 => UsbSpeed::Low,
                _ => UsbSpeed::Full,
            };
            // Endpoint 0's packet size field: 0 is 64 bytes.
            self.modify(diepctl(0), 0x3, 0)?;
            self.arm_ep0_out()?;
        }
        if status & GINTSTS_USBSUSP != 0 {
            self.write(GINTSTS, GINTSTS_USBSUSP)?;
            self.events.push(PortEvent::Suspended);
        }
        if status & GINTSTS_WKUPINT != 0 {
            self.write(GINTSTS, GINTSTS_WKUPINT)?;
            self.events.push(PortEvent::Resumed);
        }
        // Everything waiting in the receive FIFO, bounded so a host that keeps sending can't
        // hold the caller.
        for _ in 0..64 {
            if self.read(GINTSTS)? & GINTSTS_RXFLVL == 0 {
                break;
            }
            self.receive()?;
            if self.setup_ready {
                self.take_setup()?;
            }
        }
        self.ep0_progress()
    }

    fn number(address: u8) -> usize {
        usize::from(address & 0x0f)
    }
}

impl<R: Registers, const OUT: usize, const EP0: usize> FunctionPort for Dwc2<R, OUT, EP0> {
    type Error = ErrorKind;

    /// Takes `endpoint` for the next configuration. `Unavailable` before [`Dwc2::init`];
    /// `Unsupported` for an isochronous endpoint, a packet over [`MAX_PACKET`], an endpoint
    /// number the core does not have, an IN endpoint past its transmit FIFOs, or an OUT endpoint
    /// past the driver's `OUT`.
    fn configure(&mut self, endpoint: Endpoint) -> Result<(), ErrorKind> {
        let info = self.info.ok_or(ErrorKind::Unavailable)?;
        let number = Self::number(endpoint.address);
        if endpoint.kind == TransferKind::Isochronous
            || endpoint.kind == TransferKind::Control
            || Self::largest_packet(&endpoint) as usize > MAX_PACKET
            || number == 0
            || number > usize::from(info.endpoints)
        {
            return Err(ErrorKind::Unsupported);
        }
        if endpoint.address & 0x80 != 0 {
            if self.ins[number].is_some() {
                return Ok(());
            }
            let fifo = self.ins.iter().flatten().count() as u8 + 1;
            if fifo > info.in_fifos {
                return Err(ErrorKind::Unsupported);
            }
            self.ins[number] = Some((endpoint, fifo));
        } else {
            if self.outs[number].is_some() {
                return Ok(());
            }
            let slot = self
                .slots
                .iter()
                .position(|s| s.number == 0)
                .ok_or(ErrorKind::Unsupported)?;
            self.slots[slot] = OutSlot {
                number: number as u8,
                ..OutSlot::FREE
            };
            self.outs[number] = Some(endpoint);
        }
        Ok(())
    }

    fn connect(&mut self) -> Result<(), ErrorKind> {
        let info = self.info.ok_or(ErrorKind::Unavailable)?;
        self.size_fifos(info)?;
        self.events.clear();
        self.ep0 = Ep0::Idle;
        self.configured = false;
        self.modify(DCTL, DCTL_SFTDISCON, 0)?;
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), ErrorKind> {
        if self.info.is_some() {
            self.modify(DCTL, 0, DCTL_SFTDISCON)?;
            if self.connected {
                self.deactivate_all()?;
            }
        }
        self.connected = false;
        self.configured = false;
        self.ins = [None; 16];
        self.outs = [None; 16];
        self.slots = [OutSlot::FREE; OUT];
        self.ep0 = Ep0::Idle;
        self.events.clear();
        Ok(())
    }

    fn speed(&self) -> UsbSpeed {
        match self.speed {
            UsbSpeed::Unknown => UsbSpeed::Full,
            speed => speed,
        }
    }

    fn poll(&mut self) -> Result<Option<PortEvent>, ErrorKind> {
        self.service()?;
        let event = self.events.pop();
        if let Some(PortEvent::Setup { .. }) = event
            && let Ep0::Pending { reported, .. } = &mut self.ep0
        {
            *reported = true;
        }
        Ok(event)
    }

    fn control_in(&mut self, data: &[u8]) -> Result<(), ErrorKind> {
        let Ep0::Pending {
            setup,
            length,
            reported: true,
            ..
        } = self.ep0
        else {
            return Err(ErrorKind::Unavailable);
        };
        if !setup.is_in() {
            return Err(ErrorKind::InvalidInput);
        }
        if data.len() > EP0 {
            self.ep0_stall()?;
            return Err(ErrorKind::Unsupported);
        }
        self.buffer[..data.len()].copy_from_slice(data);
        self.ep0_begin_in(data.len(), length)
    }

    fn control_out(&mut self, data: &mut [u8]) -> Result<Option<usize>, ErrorKind> {
        match self.ep0 {
            Ep0::Pending {
                setup,
                length,
                reported: true,
                got,
            } if !setup.is_in() => {
                if length == 0 {
                    self.ep0_status_in()?;
                    return Ok(Some(0));
                }
                if usize::from(length) > EP0 {
                    self.ep0_stall()?;
                    return Err(ErrorKind::Unsupported);
                }
                self.ep0 = Ep0::Out { len: length, got };
            }
            Ep0::Out { .. } => {}
            _ => return Err(ErrorKind::Unavailable),
        }
        self.service()?;
        match self.ep0 {
            Ep0::Out { len, got } if got >= len => {
                let len = usize::from(len).min(data.len());
                data[..len].copy_from_slice(&self.buffer[..len]);
                self.ep0_status_in()?;
                Ok(Some(len))
            }
            Ep0::Out { .. } => Ok(None),
            // A reset or a new request ended the stage.
            _ => Err(ErrorKind::Unavailable),
        }
    }

    fn stall(&mut self) -> Result<(), ErrorKind> {
        // Only the request that was reported: one that a newer request replaced is already
        // gone, and the newer one is not the caller's to refuse.
        if let Ep0::Pending { reported: true, .. } | Ep0::Out { .. } = self.ep0 {
            self.ep0_stall()?;
        }
        Ok(())
    }

    fn set_halt(&mut self, endpoint: u8, halted: bool) -> Result<(), ErrorKind> {
        match self.endpoint_halted(endpoint)? {
            Some(_) if endpoint & 0x0f != 0 => self.halt(endpoint, halted),
            _ => Err(ErrorKind::InvalidInput),
        }
    }

    fn read(&mut self, endpoint: u8, data: &mut [u8]) -> Result<Option<usize>, ErrorKind> {
        self.service()?;
        let number = Self::number(endpoint);
        let Some(slot) = self
            .slots
            .iter()
            .position(|s| usize::from(s.number) == number && number != 0)
        else {
            return Err(ErrorKind::InvalidInput);
        };
        let Some(held) = self.slots[slot].held.take() else {
            return Ok(None);
        };
        let n = usize::from(held).min(data.len());
        data[..n].copy_from_slice(&self.slots[slot].data[..n]);
        if self.configured {
            self.arm_out(number)?;
        }
        Ok(Some(n))
    }

    fn write(&mut self, endpoint: u8, data: &[u8]) -> Result<Option<usize>, ErrorKind> {
        let info = self.info.ok_or(ErrorKind::Unavailable)?;
        let number = Self::number(endpoint);
        let Some((ep, _)) = self.ins[number] else {
            return Err(ErrorKind::InvalidInput);
        };
        if !self.configured {
            return Err(ErrorKind::Unavailable);
        }
        if self.read(diepctl(number))? & DXEPCTL_EPENA != 0 {
            return Ok(None);
        }
        let packet = self.packet(&ep).max(1) as usize;
        let room = (self.read(dtxfsts(number))? & 0xffff) as usize * 4;
        // As much as fits now, in whole packets unless it is the end of `data`.
        let most = (info.max_transfer as usize)
            .min(info.max_packets as usize * packet)
            .min(room);
        let n = if data.len() <= most {
            data.len()
        } else {
            most / packet * packet
        };
        if n == 0 && !data.is_empty() {
            return Ok(None);
        }
        let packets = n.div_ceil(packet).max(1) as u32;
        let multi = if ep.kind == TransferKind::Interrupt {
            DXEPTSIZ_MC_ONE
        } else {
            0
        };
        self.write(
            dieptsiz(number),
            multi | (packets << DXEPTSIZ_PKTCNT_SHIFT) | n as u32,
        )?;
        self.modify(diepctl(number), 0, DXEPCTL_EPENA | DXEPCTL_CNAK)?;
        self.push(number, &data[..n])?;
        Ok(Some(n))
    }
}
