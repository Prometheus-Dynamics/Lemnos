//! The Synopsys DesignWare Ethernet MAC (GMAC 3.x, the core Linux's stmmac calls `dwmac1000`)
//! with its descriptor DMA, as a `net-link` link.
//!
//! Status: `untested on board`. Checked against a model of the MAC, its DMA engine and a PHY
//! in this crate's tests; `testing/board-runs/DW-GMAC.md` is the check for a board.
//!
//! [`Gmac`] is an [`EthernetFrames`] and a [`NetLink`], so the `net-link` stack runs on it the
//! way it runs on the USB network link. It owns the PHY's driver, any [`EthernetPhy`], and
//! follows the PHY's link: [`Gmac::poll`] reads it and sets the MAC's speed and duplex to match.
//! [`Mdio`] is the MAC's MDIO master as a [`lemnos_hal::MdioBus`], so the PHY drivers in this
//! repository (`ip101`, `lan8720`, the generic `mdio-phy`) run on it unchanged.
//!
//! The driver reaches the core through two [`Registers`] windows, one over the MAC block and
//! one over the DMA block, because chips place the two differently (Linux's layout puts the DMA
//! block 0x1000 after the MAC's; some chips put it first). Memory the DMA engine reaches comes
//! from [`DmaBuffers`]: each descriptor and each frame buffer is its own buffer, and the
//! descriptors are chained by address, so a cache clean of one descriptor never writes over
//! another the engine has just updated. The firmware's [`DmaBuffers`] must hand out buffers that
//! start on a cache line and fill whole lines, and addresses below 4 GiB.
//!
//! What the firmware sets up before [`Gmac::init`]: the block's clocks and reset, the pins, the
//! RMII reference clock (the DMA's soft reset does not finish without it), and the PHY's reset
//! line.
//!
//! The driver is polled. The core's interrupts stay off. Nothing waits in the frame calls and
//! nothing allocates after [`Gmac::init`].
//!
//! The failure rule: a fatal bus error stops the core's DMA. The next [`Gmac::poll`] brings the
//! DMA up again, and every later poll tries again until it comes up. Frames in flight when it
//! stopped are counted as transmit errors, never sent again.
//!
//! Register and descriptor facts are from Linux v7.3.5 `drivers/net/ethernet/stmicro/stmmac/`
//! (`dwmac1000.h`, `dwmac_dma.h`, `common.h`, `descs.h`, `dwmac_lib.c`; GPL-2.0).

#![no_std]
#![forbid(unsafe_code)]

mod mdio;

pub use mdio::{Mdio, csr_range};

use lemnos_contract_net_link::{
    EthernetFrames, Ipv4Config, LinkState, LinkTransport, MAX_ETHERNET_FRAME, MIN_ETHERNET_FRAME,
    NetLink, NetLinkCounters, NetLinkSnapshot,
};
pub use lemnos_contract_net_phy::{Duplex, EthernetPhy, LinkMode, LinkSpeed, PhyId};
use lemnos_core::{Result, Status, status_of};
use lemnos_hal::blocks::DmaBuffer;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::{DmaBuffers, HalError, Registers};

/// Register offsets and bits.
pub mod reg {
    // The MAC window, from the MAC block's start.
    pub const MAC_CONFIG: usize = 0x00;
    pub const FRAME_FILTER: usize = 0x04;
    pub const MII_ADDR: usize = 0x10;
    pub const MII_DATA: usize = 0x14;
    pub const FLOW_CTRL: usize = 0x18;
    pub const INT_MASK: usize = 0x3c;
    pub const ADDR0_HIGH: usize = 0x40;
    pub const ADDR0_LOW: usize = 0x44;

    pub const CONFIG_RE: u32 = 1 << 2;
    pub const CONFIG_TE: u32 = 1 << 3;
    pub const CONFIG_DM: u32 = 1 << 11;
    pub const CONFIG_FES: u32 = 1 << 14;
    /// Port select: MII (10 and 100 Mbit/s) when set, GMII when clear.
    pub const CONFIG_PS: u32 = 1 << 15;
    /// Pass every multicast frame (the stack filters them).
    pub const FILTER_PM: u32 = 1 << 4;
    pub const ADDR_HIGH_AE: u32 = 1 << 31;
    /// The MAC interrupts masked: RGMII, PCS link, PCS auto-negotiation, PMT and timestamp.
    pub const INT_MASK_ALL: u32 = 0x20f;

    pub const MII_BUSY: u32 = 1 << 0;
    pub const MII_WRITE: u32 = 1 << 1;
    pub const MII_CR_SHIFT: u32 = 2;
    pub const MII_REG_SHIFT: u32 = 6;
    pub const MII_PHY_SHIFT: u32 = 11;

    // The DMA window, from the DMA block's start (Linux numbers these from the MAC block's
    // start, 0x1000 higher).
    pub const BUS_MODE: usize = 0x00;
    pub const TX_POLL: usize = 0x04;
    pub const RX_POLL: usize = 0x08;
    pub const RX_BASE: usize = 0x0c;
    pub const TX_BASE: usize = 0x10;
    pub const STATUS: usize = 0x14;
    pub const OP_MODE: usize = 0x18;
    pub const INTR_ENA: usize = 0x1c;
    /// Frames the core dropped for want of a descriptor (bits 15:0) or FIFO room (bits 27:17).
    /// Reading clears it.
    pub const MISSED: usize = 0x20;

    pub const BUS_SFT_RESET: u32 = 1 << 0;
    /// Alternate (32-byte) descriptors.
    pub const BUS_ATDS: u32 = 1 << 7;
    pub const BUS_PBL_SHIFT: u32 = 8;
    pub const BUS_FB: u32 = 1 << 16;
    pub const BUS_AAL: u32 = 1 << 25;

    pub const STATUS_TI: u32 = 1 << 0;
    pub const STATUS_TU: u32 = 1 << 2;
    pub const STATUS_RI: u32 = 1 << 6;
    pub const STATUS_RU: u32 = 1 << 7;
    pub const STATUS_FBI: u32 = 1 << 13;
    pub const STATUS_AIS: u32 = 1 << 15;
    /// Every status bit that writing one clears.
    pub const STATUS_CLEAR: u32 = 0x0001_ffff;

    pub const OP_SR: u32 = 1 << 1;
    pub const OP_OSF: u32 = 1 << 2;
    pub const OP_ST: u32 = 1 << 13;
    pub const OP_TSF: u32 = 1 << 21;
    pub const OP_RSF: u32 = 1 << 25;
}

/// Descriptor bits.
pub mod desc {
    /// The engine owns the descriptor.
    pub const OWN: u32 = 1 << 31;

    // The first receive word, the same in both formats.
    pub const RX_FL_SHIFT: u32 = 16;
    pub const RX_FL_MASK: u32 = 0x3fff;
    pub const RX_ES: u32 = 1 << 15;
    pub const RX_FS: u32 = 1 << 9;
    pub const RX_LS: u32 = 1 << 8;
    // The first transmit word's error summary, the same in both formats.
    pub const TX_ES: u32 = 1 << 15;

    // Normal descriptors: control in the second word.
    pub const NORMAL_RX_RCH: u32 = 1 << 24;
    pub const NORMAL_TX_TCH: u32 = 1 << 24;
    pub const NORMAL_TX_FS: u32 = 1 << 29;
    pub const NORMAL_TX_LS: u32 = 1 << 30;
    pub const NORMAL_SIZE: u32 = 0x7ff;

    // Enhanced descriptors: transmit control in the first word.
    pub const ENHANCED_RX_RCH: u32 = 1 << 14;
    pub const ENHANCED_TX_TCH: u32 = 1 << 20;
    pub const ENHANCED_TX_FS: u32 = 1 << 28;
    pub const ENHANCED_TX_LS: u32 = 1 << 29;
    pub const ENHANCED_SIZE: u32 = 0x1fff;
}

/// Bytes of each frame buffer: a 1518-byte tagged frame, its 4-byte FCS, rounded up.
pub const BUFFER: usize = 1536;

/// How long the DMA's soft reset may take: polled every 100 µs, 1 s in all.
const RESET_POLLS: u32 = 10_000;
const RESET_POLL_US: u32 = 100;

/// The descriptor format the core was built with. Which one a core has is fixed when the chip is
/// made; the chip's manual or vendor code says (the ESP32 family's EMAC has enhanced ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Descriptors {
    /// The base 16-byte format.
    Normal,
    /// The enhanced format, used at its alternate 32-byte size.
    Enhanced,
}

impl Descriptors {
    const fn bytes(self) -> usize {
        match self {
            Self::Normal => 16,
            Self::Enhanced => 32,
        }
    }

    /// A receive descriptor handed to the engine.
    const fn rx(self, buffer: u32, next: u32) -> [u32; 4] {
        let chained = match self {
            Self::Normal => desc::NORMAL_RX_RCH,
            Self::Enhanced => desc::ENHANCED_RX_RCH,
        };
        [desc::OWN, chained | BUFFER as u32, buffer, next]
    }

    /// A transmit descriptor with nothing to send.
    const fn tx_idle(self, buffer: u32, next: u32) -> [u32; 4] {
        match self {
            Self::Normal => [0, desc::NORMAL_TX_TCH, buffer, next],
            Self::Enhanced => [desc::ENHANCED_TX_TCH, 0, buffer, next],
        }
    }

    /// The first two words of a transmit descriptor holding a whole frame of `len` bytes.
    const fn tx_ready(self, len: u32) -> [u32; 2] {
        match self {
            Self::Normal => [
                desc::OWN,
                desc::NORMAL_TX_TCH
                    | desc::NORMAL_TX_FS
                    | desc::NORMAL_TX_LS
                    | (len & desc::NORMAL_SIZE),
            ],
            Self::Enhanced => [
                desc::OWN | desc::ENHANCED_TX_TCH | desc::ENHANCED_TX_FS | desc::ENHANCED_TX_LS,
                len & desc::ENHANCED_SIZE,
            ],
        }
    }
}

/// What the driver is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// The link's own MAC address.
    pub mac_address: [u8; 6],
    pub descriptors: Descriptors,
    /// The link's name in snapshots, such as `"eth0"`.
    pub link_id: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    desc: DmaBuffer,
    buf: DmaBuffer,
}

const EMPTY: DmaBuffer = DmaBuffer {
    id: 0,
    len: 0,
    device_address: 0,
};
const NO_SLOT: Slot = Slot {
    desc: EMPTY,
    buf: EMPTY,
};

fn hal<E: HalError>(e: E) -> Status {
    status_of(e.kind())
}

fn bytes4(words: [u32; 4]) -> [u8; 16] {
    let mut out = [0; 16];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// The DesignWare GMAC with `RX` receive and `TX` transmit descriptors.
#[derive(Debug)]
pub struct Gmac<M, D, B, P, const RX: usize = 8, const TX: usize = 4> {
    mac: M,
    dma: D,
    mem: B,
    phy: P,
    config: Config,
    rx: [Slot; RX],
    tx: [Slot; TX],
    allocated: bool,
    rx_next: usize,
    tx_next: usize,
    tx_done: usize,
    tx_busy: usize,
    /// The DMA is up and has not stopped on a bus error.
    running: bool,
    link: Option<LinkMode>,
    faults: u32,
    counters: NetLinkCounters,
    ipv4: Ipv4Config,
}

impl<M, D, B, P, const RX: usize, const TX: usize> Gmac<M, D, B, P, RX, TX>
where
    M: Registers,
    D: Registers,
    B: DmaBuffers,
    P: EthernetPhy,
{
    /// The driver over the MAC window `mac`, the DMA window `dma`, the memory `mem` and the PHY's
    /// driver `phy`. Touches nothing until [`Gmac::init`].
    pub const fn new(mac: M, dma: D, mem: B, phy: P, config: Config) -> Self {
        Self {
            mac,
            dma,
            mem,
            phy,
            config,
            rx: [NO_SLOT; RX],
            tx: [NO_SLOT; TX],
            allocated: false,
            rx_next: 0,
            tx_next: 0,
            tx_done: 0,
            tx_busy: 0,
            running: false,
            link: None,
            faults: 0,
            counters: NetLinkCounters::zero(),
            ipv4: Ipv4Config::Dhcp,
        }
    }

    /// The PHY's driver, for what [`EthernetPhy`] does not cover.
    pub fn phy(&mut self) -> &mut P {
        &mut self.phy
    }

    /// The speed and duplex the MAC runs at, `None` while the link is down.
    pub const fn link_mode(&self) -> Option<LinkMode> {
        self.link
    }

    /// Whether frames move: the DMA is up and the PHY has a link.
    pub const fn link_up(&self) -> bool {
        self.running && self.link.is_some()
    }

    /// How many fatal bus errors stopped the DMA.
    pub const fn faults(&self) -> u32 {
        self.faults
    }

    /// Reads the PHY's identifier, resets and starts the MAC and its DMA, and starts the PHY's
    /// auto-negotiation. Returns the PHY's identifier, which says which PHY the board has.
    /// `TIMED_OUT` when the DMA's reset does not finish (no RMII reference clock); the next
    /// [`Gmac::poll`] tries again. `INVALID_ARGUMENT` for an empty ring or memory the engine
    /// cannot reach.
    pub fn init<Dl: DelayNs>(&mut self, delay: &mut Dl) -> Result<PhyId> {
        if RX == 0 || TX == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let id = self.phy.read_id()?;
        self.phy.start_autoneg()?;
        self.bring_up(delay)?;
        Ok(id)
    }

    /// The periodic call: brings a stopped DMA back up, reads the PHY's link and sets the MAC
    /// to match, and counts the frames the core dropped. Returns whether frames move. Each
    /// call reads the PHY over MDIO (tens of µs per register), so call it on a timer, not in
    /// the frame loop.
    pub fn poll<Dl: DelayNs>(&mut self, delay: &mut Dl) -> Result<bool> {
        if self.running {
            let status = self.dma.read32(reg::STATUS).map_err(hal)?;
            self.dma
                .write32(reg::STATUS, status & reg::STATUS_CLEAR)
                .map_err(hal)?;
            if status & reg::STATUS_FBI != 0 {
                self.faults = self.faults.saturating_add(1);
                self.running = false;
                for _ in 0..self.tx_busy {
                    self.counters.record_tx_error();
                }
                self.tx_busy = 0;
            }
        }
        if !self.running {
            self.bring_up(delay)?;
        }
        let missed = self.dma.read32(reg::MISSED).map_err(hal)?;
        for _ in 0..(missed & 0xffff) + ((missed >> 17) & 0x7ff) {
            self.counters.record_rx_error();
        }
        let status = self.phy.link_status()?;
        let mode = if status.up { status.mode } else { None };
        if mode != self.link {
            self.set_mode(mode)?;
        }
        Ok(self.link_up())
    }

    fn set_mode(&mut self, mode: Option<LinkMode>) -> Result<()> {
        let mut config = reg::CONFIG_PS;
        if let Some(mode) = mode {
            match mode.speed {
                LinkSpeed::Mbps1000 => config = 0,
                LinkSpeed::Mbps100 => config |= reg::CONFIG_FES,
                LinkSpeed::Mbps10 => {}
            }
            if mode.duplex == Duplex::Full {
                config |= reg::CONFIG_DM;
            }
            config |= reg::CONFIG_TE | reg::CONFIG_RE;
        }
        self.mac.write32(reg::MAC_CONFIG, config).map_err(hal)?;
        self.link = mode;
        Ok(())
    }

    fn allocate(&mut self) -> Result<()> {
        if self.allocated {
            return Ok(());
        }
        let bytes = self.config.descriptors.bytes();
        let mut done = 0;
        let mut result = Ok(());
        for i in 0..RX + TX {
            match self.allocate_slot(bytes) {
                Ok(slot) => {
                    if i < RX {
                        self.rx[i] = slot;
                    } else {
                        self.tx[i - RX] = slot;
                    }
                    done += 1;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_err() {
            for i in 0..done {
                let slot = if i < RX { self.rx[i] } else { self.tx[i - RX] };
                let _ = self.mem.release(slot.desc.id);
                let _ = self.mem.release(slot.buf.id);
            }
            return result;
        }
        self.allocated = true;
        Ok(())
    }

    fn allocate_slot(&mut self, bytes: usize) -> Result<Slot> {
        let desc = self.mem.allocate(bytes as u64).map_err(hal)?;
        let buf = match self.mem.allocate(BUFFER as u64) {
            Ok(buf) => buf,
            Err(e) => {
                let _ = self.mem.release(desc.id);
                return Err(hal(e));
            }
        };
        let reachable = |b: &DmaBuffer, len: usize| {
            b.len >= len as u64
                && b.device_address.is_multiple_of(4)
                && b.device_address
                    .checked_add(len as u64)
                    .is_some_and(|end| end <= 1 << 32)
        };
        if !reachable(&desc, bytes) || !reachable(&buf, BUFFER) {
            let _ = self.mem.release(desc.id);
            let _ = self.mem.release(buf.id);
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Slot { desc, buf })
    }

    fn bring_up<Dl: DelayNs>(&mut self, delay: &mut Dl) -> Result<()> {
        self.running = false;
        self.link = None;
        // The soft reset clears the MAC's registers and the DMA's together.
        self.dma
            .write32(reg::BUS_MODE, reg::BUS_SFT_RESET)
            .map_err(hal)?;
        let mut left = RESET_POLLS;
        while self.dma.read32(reg::BUS_MODE).map_err(hal)? & reg::BUS_SFT_RESET != 0 {
            if left == 0 {
                return Err(Status::TIMED_OUT);
            }
            left -= 1;
            delay.delay_us(RESET_POLL_US);
        }
        self.allocate()?;
        let format = self.config.descriptors;
        let bytes = format.bytes() as u64;
        for i in 0..RX {
            let slot = self.rx[i];
            let next = self.rx[(i + 1) % RX].desc.device_address as u32;
            let words = format.rx(slot.buf.device_address as u32, next);
            self.put_desc(slot.desc.id, words, bytes)?;
            self.mem.sync_for_device(slot.buf.id).map_err(hal)?;
        }
        for i in 0..TX {
            let slot = self.tx[i];
            let next = self.tx[(i + 1) % TX].desc.device_address as u32;
            let words = format.tx_idle(slot.buf.device_address as u32, next);
            self.put_desc(slot.desc.id, words, bytes)?;
        }
        let mut bus = (8 << reg::BUS_PBL_SHIFT) | reg::BUS_FB | reg::BUS_AAL;
        if format == Descriptors::Enhanced {
            bus |= reg::BUS_ATDS;
        }
        let dma = [
            (reg::BUS_MODE, bus),
            (reg::RX_BASE, self.rx[0].desc.device_address as u32),
            (reg::TX_BASE, self.tx[0].desc.device_address as u32),
            (reg::STATUS, reg::STATUS_CLEAR),
            (reg::INTR_ENA, 0),
        ];
        for (offset, value) in dma {
            self.dma.write32(offset, value).map_err(hal)?;
        }
        let m = self.config.mac_address;
        let mac = [
            (
                reg::ADDR0_HIGH,
                reg::ADDR_HIGH_AE | (u32::from(m[5]) << 8) | u32::from(m[4]),
            ),
            (reg::ADDR0_LOW, u32::from_le_bytes([m[0], m[1], m[2], m[3]])),
            (reg::FRAME_FILTER, reg::FILTER_PM),
            (reg::FLOW_CTRL, 0),
            (reg::INT_MASK, reg::INT_MASK_ALL),
            // Transmitter and receiver stay off until the PHY has a link.
            (reg::MAC_CONFIG, reg::CONFIG_PS),
        ];
        for (offset, value) in mac {
            self.mac.write32(offset, value).map_err(hal)?;
        }
        self.dma
            .write32(
                reg::OP_MODE,
                reg::OP_TSF | reg::OP_RSF | reg::OP_OSF | reg::OP_ST | reg::OP_SR,
            )
            .map_err(hal)?;
        self.rx_next = 0;
        self.tx_next = 0;
        self.tx_done = 0;
        self.tx_busy = 0;
        self.running = true;
        Ok(())
    }

    /// Writes a whole descriptor and hands it to the engine. The words past the fourth (the
    /// alternate size's timestamps) are zero.
    fn put_desc(&mut self, id: u32, words: [u32; 4], bytes: u64) -> Result<()> {
        self.mem.sync_for_cpu(id).map_err(hal)?;
        self.mem.write(id, 0, &bytes4(words)).map_err(hal)?;
        if bytes > 16 {
            self.mem.write(id, 16, &[0; 16]).map_err(hal)?;
        }
        self.mem.sync_for_device(id).map_err(hal)
    }

    /// The first word of a descriptor, `None` while the engine owns it. The descriptor goes
    /// back to the engine's side at once either way: the engine reads the next descriptor in
    /// the ring whenever it finishes one, so every descriptor stays where the engine can see
    /// it except while the CPU rewrites it.
    fn first_word(&mut self, id: u32) -> Result<Option<u32>> {
        self.mem.sync_for_cpu(id).map_err(hal)?;
        let mut word = [0; 4];
        let read = self.mem.read(id, 0, &mut word).map_err(hal);
        self.mem.sync_for_device(id).map_err(hal)?;
        read?;
        let word = u32::from_le_bytes(word);
        Ok((word & desc::OWN == 0).then_some(word))
    }

    /// Takes back the transmit descriptors the engine is done with.
    fn reclaim(&mut self) -> Result<()> {
        while self.tx_busy > 0 {
            let Some(word) = self.first_word(self.tx[self.tx_done].desc.id)? else {
                break;
            };
            if word & desc::TX_ES != 0 {
                self.counters.record_tx_error();
            }
            self.tx_done = (self.tx_done + 1) % TX;
            self.tx_busy -= 1;
        }
        Ok(())
    }

    /// Hands receive descriptor `slot` back to the engine and tells the engine it has one.
    fn give_back(&mut self, slot: Slot) -> Result<()> {
        self.mem.sync_for_device(slot.buf.id).map_err(hal)?;
        self.mem.sync_for_cpu(slot.desc.id).map_err(hal)?;
        self.mem
            .write(slot.desc.id, 0, &desc::OWN.to_le_bytes())
            .map_err(hal)?;
        self.mem.sync_for_device(slot.desc.id).map_err(hal)?;
        self.dma.write32(reg::RX_POLL, 1).map_err(hal)
    }
}

impl<M, D, B, P, const RX: usize, const TX: usize> EthernetFrames for Gmac<M, D, B, P, RX, TX>
where
    M: Registers,
    D: Registers,
    B: DmaBuffers,
    P: EthernetPhy,
{
    /// `BUSY` while every transmit descriptor holds a frame the core has not sent.
    fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        if !self.link_up() {
            return Err(Status::NO_DEVICE);
        }
        if !(MIN_ETHERNET_FRAME..=MAX_ETHERNET_FRAME).contains(&frame.len()) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.reclaim()?;
        if self.tx_busy == TX {
            return Err(Status::BUSY);
        }
        let slot = self.tx[self.tx_next];
        self.mem.sync_for_cpu(slot.buf.id).map_err(hal)?;
        self.mem.write(slot.buf.id, 0, frame).map_err(hal)?;
        self.mem.sync_for_device(slot.buf.id).map_err(hal)?;
        // The core pads a short frame and appends the FCS itself.
        let [first, second] = self.config.descriptors.tx_ready(frame.len() as u32);
        self.mem.sync_for_cpu(slot.desc.id).map_err(hal)?;
        // The control word before the word that hands the descriptor over.
        self.mem
            .write(slot.desc.id, 4, &second.to_le_bytes())
            .map_err(hal)?;
        self.mem
            .write(slot.desc.id, 0, &first.to_le_bytes())
            .map_err(hal)?;
        self.mem.sync_for_device(slot.desc.id).map_err(hal)?;
        self.dma.write32(reg::TX_POLL, 1).map_err(hal)?;
        self.tx_next = (self.tx_next + 1) % TX;
        self.tx_busy += 1;
        self.counters.record_tx(frame.len() as u32);
        Ok(())
    }

    /// A frame that came in pieces, with an error, or longer than `out` is dropped and counted
    /// as a receive error.
    fn receive_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if !self.link_up() {
            return Err(Status::NO_DEVICE);
        }
        for _ in 0..RX {
            let slot = self.rx[self.rx_next];
            let Some(word) = self.first_word(slot.desc.id)? else {
                return Ok(None);
            };
            self.rx_next = (self.rx_next + 1) % RX;
            let whole = word & (desc::RX_FS | desc::RX_LS) == desc::RX_FS | desc::RX_LS
                && word & desc::RX_ES == 0;
            // The length the core reports counts the FCS, which it leaves in the buffer.
            let with_fcs = ((word >> desc::RX_FL_SHIFT) & desc::RX_FL_MASK) as usize;
            let len = with_fcs.saturating_sub(4);
            let fits =
                whole && with_fcs <= BUFFER && (MIN_ETHERNET_FRAME..=out.len()).contains(&len);
            let read = if fits {
                self.mem
                    .sync_for_cpu(slot.buf.id)
                    .and_then(|()| self.mem.read(slot.buf.id, 0, &mut out[..len]))
                    .map_err(hal)
            } else {
                Ok(())
            };
            self.give_back(slot)?;
            read?;
            if fits {
                self.counters.record_rx(len as u32);
                return Ok(Some(len));
            }
            self.counters.record_rx_error();
        }
        Ok(None)
    }
}

impl<M, D, B, P, const RX: usize, const TX: usize> NetLink for Gmac<M, D, B, P, RX, TX>
where
    M: Registers,
    D: Registers,
    B: DmaBuffers,
    P: EthernetPhy,
{
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        let mut snapshot = NetLinkSnapshot::new(self.config.link_id, LinkTransport::EthernetRmii);
        snapshot.mac = Some(self.config.mac_address);
        if let (true, Some(mode)) = (self.running, self.link) {
            snapshot.state = LinkState::Up;
            snapshot.speed_mbps = mode.speed.mbps();
            snapshot.full_duplex = mode.duplex == Duplex::Full;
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
