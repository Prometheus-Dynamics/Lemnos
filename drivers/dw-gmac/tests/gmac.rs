//! The driver against a model of the core: the MAC's registers and MDIO master, a Clause 22 PHY
//! behind it, and a DMA engine that walks the driver's descriptors in the hal's DMA memory
//! double the way the core does. The model fails the test when the driver lets the engine touch
//! a descriptor or buffer the driver has not handed over.

use std::cell::RefCell;
use std::rc::Rc;

use lemnos_contract_net_link::{EthernetFrames, LinkState, LinkTransport, NetLink};
use lemnos_core::Status;
use lemnos_driver_dw_gmac::{
    Config, Descriptors, Duplex, Gmac, LinkMode, LinkSpeed, Mdio, PhyId, csr_range, desc, reg,
};
use lemnos_driver_mdio_phy::Clause22Phy;
use lemnos_hal::mock::{MockDelay, MockDma};
use lemnos_hal::{ErrorKind, MdioBus, Registers};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

const PHY: u8 = 1;
const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const MII_BUSY_READS: u32 = 2;
const RESET_READS: u32 = 3;
/// The model's FCS, appended to every frame the wire delivers.
const FCS: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

const BMCR: usize = 0;
const BMSR: usize = 1;
const ADVERTISE: usize = 4;
const LPA: usize = 5;
const BMSR_LINK: u16 = 1 << 2;
const BMSR_ANEG_DONE: u16 = 1 << 5;

struct State {
    mem: MockDma,
    enhanced: bool,
    mac: [u32; 64],
    dma: [u32; 32],
    phy: [u16; 32],
    mii_busy_reads: u32,
    mii_stuck: bool,
    reset_reads: u32,
    clock_dead: bool,
    rx_cur: u32,
    tx_cur: u32,
    stopped: bool,
    /// The engine found no descriptor and waits for a poll demand, as the core does.
    rx_suspended: bool,
    tx_suspended: bool,
    missed: u32,
    tx_error_next: bool,
    sent: Vec<Vec<u8>>,
    keep_sent: bool,
    sent_count: usize,
    scratch: [u8; 2048],
}

#[derive(Clone)]
struct Core(Rc<RefCell<State>>);

impl Core {
    fn new(mem: MockDma, enhanced: bool) -> Self {
        let mut phy = [0u16; 32];
        phy[BMCR] = 0x1000;
        phy[BMSR] = 0x7809;
        phy[2] = 0x0243;
        phy[3] = 0x0c54;
        phy[LPA] = 0x45e1;
        Self(Rc::new(RefCell::new(State {
            mem,
            enhanced,
            mac: [0; 64],
            dma: [0; 32],
            phy,
            mii_busy_reads: 0,
            mii_stuck: false,
            reset_reads: 0,
            clock_dead: false,
            rx_cur: 0,
            tx_cur: 0,
            stopped: false,
            rx_suspended: false,
            tx_suspended: false,
            missed: 0,
            tx_error_next: false,
            sent: Vec::new(),
            keep_sent: true,
            sent_count: 0,
            scratch: [0; 2048],
        })))
    }

    fn mac_reg(&self, offset: usize) -> u32 {
        self.0.borrow().mac[offset / 4]
    }

    fn dma_reg(&self, offset: usize) -> u32 {
        self.0.borrow().dma[offset / 4]
    }

    fn cable(&self, up: bool) {
        let mut s = self.0.borrow_mut();
        if up {
            s.phy[BMSR] |= BMSR_LINK | BMSR_ANEG_DONE;
        } else {
            s.phy[BMSR] &= !(BMSR_LINK | BMSR_ANEG_DONE);
        }
    }

    fn sent(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.0.borrow_mut().sent)
    }

    /// The wire hands the MAC a frame. `flip` toggles bits of the status word the engine writes
    /// back. Whether the engine took it.
    fn deliver_with(&self, frame: &[u8], flip: u32) -> bool {
        let mut s = self.0.borrow_mut();
        let s = &mut *s;
        let receiving = s.mac[reg::MAC_CONFIG / 4] & reg::CONFIG_RE != 0
            && s.dma[reg::OP_MODE / 4] & reg::OP_SR != 0
            && !s.stopped;
        if !receiving {
            return false;
        }
        if !s.rx_suspended {
            let words = s.descriptor(s.rx_cur, "receive");
            if words[0] & desc::OWN == 0 {
                s.dma[reg::STATUS / 4] |= reg::STATUS_RU;
                s.rx_suspended = true;
            }
        }
        if s.rx_suspended {
            s.missed += 1;
            return false;
        }
        let words = s.descriptor(s.rx_cur, "receive");
        let (chained, size) = if s.enhanced {
            (desc::ENHANCED_RX_RCH, words[1] & desc::ENHANCED_SIZE)
        } else {
            (desc::NORMAL_RX_RCH, words[1] & desc::NORMAL_SIZE)
        };
        assert_ne!(words[1] & chained, 0, "receive descriptor not chained");
        let total = frame.len() + FCS.len();
        assert!(total <= size as usize, "frame larger than the buffer");
        let (buf, at) = s.held(words[2], "receive buffer");
        s.mem.device_write(buf, at, frame);
        s.mem.device_write(buf, at + frame.len(), &FCS);
        let status = (desc::RX_FS | desc::RX_LS | ((total as u32) << desc::RX_FL_SHIFT)) ^ flip;
        let (id, at) = s.held(s.rx_cur, "receive descriptor");
        s.mem.device_write(id, at, &status.to_le_bytes());
        s.rx_cur = words[3];
        s.dma[reg::STATUS / 4] |= reg::STATUS_RI;
        true
    }

    fn deliver(&self, frame: &[u8]) -> bool {
        self.deliver_with(frame, 0)
    }

    /// The engine sends what it has been handed. How many frames went.
    fn transmit(&self) -> usize {
        let mut s = self.0.borrow_mut();
        let s = &mut *s;
        let mut count = 0;
        loop {
            let sending = s.mac[reg::MAC_CONFIG / 4] & reg::CONFIG_TE != 0
                && s.dma[reg::OP_MODE / 4] & reg::OP_ST != 0
                && !s.stopped;
            if !sending || s.tx_suspended {
                return count;
            }
            let words = s.descriptor(s.tx_cur, "transmit");
            if words[0] & desc::OWN == 0 {
                s.dma[reg::STATUS / 4] |= reg::STATUS_TU;
                s.tx_suspended = true;
                return count;
            }
            let (len, whole) = if s.enhanced {
                let flags = desc::ENHANCED_TX_FS | desc::ENHANCED_TX_LS | desc::ENHANCED_TX_TCH;
                (words[1] & desc::ENHANCED_SIZE, words[0] & flags == flags)
            } else {
                let flags = desc::NORMAL_TX_FS | desc::NORMAL_TX_LS | desc::NORMAL_TX_TCH;
                (words[1] & desc::NORMAL_SIZE, words[1] & flags == flags)
            };
            assert!(whole, "transmit descriptor is not one whole chained frame");
            let len = len as usize;
            let (buf, at) = s.held(words[2], "transmit buffer");
            s.mem
                .device_read(buf, at, &mut s.scratch[..len])
                .expect("buffer range");
            if s.keep_sent {
                s.sent.push(s.scratch[..len].to_vec());
            }
            s.sent_count += 1;
            let mut status = words[0] & !desc::OWN;
            if std::mem::take(&mut s.tx_error_next) {
                status |= desc::TX_ES;
            }
            let (id, at) = s.held(s.tx_cur, "transmit descriptor");
            s.mem.device_write(id, at, &status.to_le_bytes());
            s.tx_cur = words[3];
            s.dma[reg::STATUS / 4] |= reg::STATUS_TI;
            count += 1;
        }
    }

    fn bus_error(&self) {
        let mut s = self.0.borrow_mut();
        s.dma[reg::STATUS / 4] |= reg::STATUS_FBI | reg::STATUS_AIS;
        s.stopped = true;
    }
}

impl State {
    /// The buffer at `address`, which the engine must hold.
    fn held(&self, address: u32, what: &str) -> (u32, usize) {
        let (id, at) = self
            .mem
            .buffer_at(u64::from(address))
            .unwrap_or_else(|| panic!("{what} at {address:#x} is not DMA memory"));
        assert!(
            self.mem.device_holds(id),
            "{what} at {address:#x} was not handed to the engine"
        );
        (id, at)
    }

    fn descriptor(&self, address: u32, what: &str) -> [u32; 4] {
        let (id, at) = self.held(address, what);
        let mut bytes = [0u8; 16];
        self.mem
            .device_read(id, at, &mut bytes)
            .expect("descriptor");
        let mut words = [0u32; 4];
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*chunk);
        }
        words
    }

    fn phy_write(&mut self, register: usize, value: u16) {
        // Reset and auto-negotiation restart finish at once.
        self.phy[register] = if register == BMCR {
            value & !(1 << 15 | 1 << 9)
        } else {
            value
        };
    }
}

struct MacView(Core);
struct DmaView(Core);

impl Registers for MacView {
    type Error = ErrorKind;

    fn size(&self) -> usize {
        0x100
    }

    fn read32(&mut self, offset: usize) -> Result<u32, ErrorKind> {
        let mut s = self.0.0.borrow_mut();
        let value = s.mac[offset / 4];
        if offset == reg::MII_ADDR {
            if s.mii_stuck {
                return Ok(value | reg::MII_BUSY);
            }
            if s.mii_busy_reads > 0 {
                s.mii_busy_reads -= 1;
                return Ok(value | reg::MII_BUSY);
            }
            return Ok(value & !reg::MII_BUSY);
        }
        Ok(value)
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), ErrorKind> {
        let mut s = self.0.0.borrow_mut();
        s.mac[offset / 4] = value;
        if offset == reg::MII_ADDR && value & reg::MII_BUSY != 0 {
            assert_eq!(s.mii_busy_reads, 0, "MDIO command while one is running");
            let phy = ((value >> reg::MII_PHY_SHIFT) & 0x1f) as u8;
            let register = ((value >> reg::MII_REG_SHIFT) & 0x1f) as usize;
            if value & reg::MII_WRITE != 0 {
                if phy == PHY {
                    let data = s.mac[reg::MII_DATA / 4] as u16;
                    s.phy_write(register, data);
                }
            } else {
                s.mac[reg::MII_DATA / 4] = if phy == PHY {
                    u32::from(s.phy[register])
                } else {
                    0xffff
                };
            }
            s.mii_busy_reads = MII_BUSY_READS;
        }
        Ok(())
    }
}

impl Registers for DmaView {
    type Error = ErrorKind;

    fn size(&self) -> usize {
        0x80
    }

    fn read32(&mut self, offset: usize) -> Result<u32, ErrorKind> {
        let mut s = self.0.0.borrow_mut();
        match offset {
            reg::BUS_MODE if s.dma[0] & reg::BUS_SFT_RESET != 0 => {
                if !s.clock_dead {
                    if s.reset_reads == 0 {
                        s.dma[0] &= !reg::BUS_SFT_RESET;
                    } else {
                        s.reset_reads -= 1;
                    }
                }
                Ok(s.dma[0])
            }
            reg::MISSED => Ok(std::mem::take(&mut s.missed)),
            _ => Ok(s.dma[offset / 4]),
        }
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), ErrorKind> {
        let mut s = self.0.0.borrow_mut();
        match offset {
            reg::BUS_MODE if value & reg::BUS_SFT_RESET != 0 => {
                s.mac = [0; 64];
                s.dma = [0; 32];
                s.dma[0] = reg::BUS_SFT_RESET;
                s.reset_reads = RESET_READS;
                s.stopped = false;
                s.rx_suspended = false;
                s.tx_suspended = false;
                s.rx_cur = 0;
                s.tx_cur = 0;
            }
            reg::STATUS => s.dma[offset / 4] &= !(value & reg::STATUS_CLEAR),
            reg::RX_POLL => s.rx_suspended = false,
            reg::TX_POLL => s.tx_suspended = false,
            reg::RX_BASE => {
                s.rx_cur = value;
                s.dma[offset / 4] = value;
            }
            reg::TX_BASE => {
                s.tx_cur = value;
                s.dma[offset / 4] = value;
            }
            _ => s.dma[offset / 4] = value,
        }
        Ok(())
    }
}

type Phy = Clause22Phy<Mdio<MacView, MockDelay>>;
type Driver = Gmac<MacView, DmaView, MockDma, Phy, 4, 4>;

fn rig(descriptors: Descriptors) -> (Core, MockDma, Driver) {
    let mem = MockDma::at(0x4000_0000);
    let core = Core::new(mem.clone(), descriptors == Descriptors::Enhanced);
    let mdio = Mdio::new(MacView(core.clone()), MockDelay::new(), 80_000_000).unwrap();
    let phy = Clause22Phy::new(mdio, PHY).unwrap();
    let config = Config {
        mac_address: MAC,
        descriptors,
        link_id: "eth0",
    };
    let gmac = Gmac::new(
        MacView(core.clone()),
        DmaView(core.clone()),
        mem.clone(),
        phy,
        config,
    );
    (core, mem, gmac)
}

/// A rig whose link is up at 100 Mbit/s full duplex.
fn running(descriptors: Descriptors) -> (Core, MockDma, Driver) {
    let (core, mem, mut gmac) = rig(descriptors);
    let mut delay = MockDelay::new();
    gmac.init(&mut delay).unwrap();
    core.cable(true);
    assert_eq!(gmac.poll(&mut delay), Ok(true));
    (core, mem, gmac)
}

fn frame(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7) ^ seed).collect()
}

#[test]
fn init_reads_the_phy_and_programs_the_core() {
    let (core, _mem, mut gmac) = rig(Descriptors::Enhanced);
    let id = gmac.init(&mut MockDelay::new()).unwrap();
    assert_eq!(
        id,
        PhyId {
            id1: 0x0243,
            id2: 0x0c54
        }
    );

    let bus = core.dma_reg(reg::BUS_MODE);
    assert_eq!(bus & reg::BUS_SFT_RESET, 0);
    assert_ne!(
        bus & reg::BUS_ATDS,
        0,
        "enhanced descriptors at their 32-byte size"
    );
    assert_eq!((bus >> reg::BUS_PBL_SHIFT) & 0x3f, 8);
    assert_eq!(core.dma_reg(reg::INTR_ENA), 0, "the driver is polled");
    let op = core.dma_reg(reg::OP_MODE);
    for bit in [reg::OP_ST, reg::OP_SR, reg::OP_TSF, reg::OP_RSF] {
        assert_ne!(op & bit, 0);
    }
    assert_eq!(core.mac_reg(reg::ADDR0_HIGH), 0x8000_5544);
    assert_eq!(core.mac_reg(reg::ADDR0_LOW), 0x3322_1102);
    assert_eq!(core.mac_reg(reg::FRAME_FILTER), reg::FILTER_PM);
    // No link yet: the port is MII and the transmitter and receiver are off.
    assert_eq!(core.mac_reg(reg::MAC_CONFIG), reg::CONFIG_PS);
    // The PHY advertises 10 and 100 Mbit/s at both duplexes and negotiates.
    assert_eq!(core.0.borrow().phy[ADVERTISE], 0x01e1);
    assert_ne!(core.0.borrow().phy[BMCR] & (1 << 12), 0);

    assert!(!gmac.link_up());
    assert_eq!(gmac.send_frame(&frame(60, 0)), Err(Status::NO_DEVICE));
    assert_eq!(gmac.receive_frame(&mut [0; 1514]), Err(Status::NO_DEVICE));
}

#[test]
fn the_mac_follows_the_phys_link() {
    let (core, _mem, mut gmac) = rig(Descriptors::Enhanced);
    let mut delay = MockDelay::new();
    gmac.init(&mut delay).unwrap();
    assert_eq!(gmac.poll(&mut delay), Ok(false));

    core.cable(true);
    assert_eq!(gmac.poll(&mut delay), Ok(true));
    let up = reg::CONFIG_PS | reg::CONFIG_FES | reg::CONFIG_DM | reg::CONFIG_TE | reg::CONFIG_RE;
    assert_eq!(core.mac_reg(reg::MAC_CONFIG), up);
    assert_eq!(
        gmac.link_mode(),
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full
        })
    );
    let snapshot = gmac.link_snapshot().unwrap();
    assert_eq!(snapshot.state, LinkState::Up);
    assert_eq!(snapshot.transport, LinkTransport::EthernetRmii);
    assert_eq!(snapshot.speed_mbps, 100);
    assert!(snapshot.full_duplex);
    assert_eq!(snapshot.mac, Some(MAC));

    core.cable(false);
    assert_eq!(gmac.poll(&mut delay), Ok(false));
    assert_eq!(core.mac_reg(reg::MAC_CONFIG), reg::CONFIG_PS);
    assert_eq!(gmac.link_snapshot().unwrap().state, LinkState::Down);

    // A partner that only does 10 Mbit/s half duplex.
    core.0.borrow_mut().phy[LPA] = 0x0021;
    core.cable(true);
    assert_eq!(gmac.poll(&mut delay), Ok(true));
    assert_eq!(
        core.mac_reg(reg::MAC_CONFIG),
        reg::CONFIG_PS | reg::CONFIG_TE | reg::CONFIG_RE
    );
}

#[test]
fn frames_go_out_and_come_in_in_both_descriptor_formats() {
    for format in [Descriptors::Normal, Descriptors::Enhanced] {
        let (core, _mem, mut gmac) = running(format);
        let mut out = [0u8; 1514];
        // Three times round both rings.
        for round in 0..12u8 {
            let outgoing = frame(60 + usize::from(round) * 100, round);
            gmac.send_frame(&outgoing).unwrap();
            assert_eq!(core.transmit(), 1, "{format:?} round {round}");
            assert_eq!(core.sent(), vec![outgoing]);

            let incoming = frame(64 + usize::from(round) * 110, !round);
            assert!(core.deliver(&incoming));
            assert_eq!(gmac.receive_frame(&mut out), Ok(Some(incoming.len())));
            assert_eq!(
                &out[..incoming.len()],
                &incoming[..],
                "the FCS is not passed up"
            );
            assert_eq!(gmac.receive_frame(&mut out), Ok(None));
        }
        let counters = gmac.link_snapshot().unwrap().counters;
        assert_eq!((counters.tx_frames, counters.rx_frames), (12, 12));
        assert_eq!((counters.tx_errors, counters.rx_errors), (0, 0));
    }
}

#[test]
fn a_full_transmit_ring_is_busy_until_the_core_sends() {
    let (core, _mem, mut gmac) = running(Descriptors::Enhanced);
    for i in 0..4 {
        gmac.send_frame(&frame(100, i)).unwrap();
    }
    assert_eq!(gmac.send_frame(&frame(100, 9)), Err(Status::BUSY));
    assert_eq!(core.transmit(), 4);
    gmac.send_frame(&frame(100, 9)).unwrap();
    assert_eq!(core.transmit(), 1);
    assert_eq!(core.sent().len(), 5);

    assert_eq!(gmac.send_frame(&[0; 13]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(gmac.send_frame(&[0; 1515]), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn transmit_errors_are_counted() {
    let (core, _mem, mut gmac) = running(Descriptors::Normal);
    core.0.borrow_mut().tx_error_next = true;
    gmac.send_frame(&frame(80, 1)).unwrap();
    core.transmit();
    gmac.send_frame(&frame(80, 2)).unwrap();
    assert_eq!(gmac.link_snapshot().unwrap().counters.tx_errors, 1);
}

#[test]
fn bad_frames_are_dropped_counted_and_their_descriptors_reused() {
    let (core, _mem, mut gmac) = running(Descriptors::Enhanced);
    let mut out = [0u8; 1514];
    // Twice round the ring of bad frames: an error, a piece without its end, one too long
    // for the caller's buffer, and one shorter than an Ethernet header.
    for _ in 0..2 {
        assert!(core.deliver_with(&frame(100, 1), desc::RX_ES));
        assert!(core.deliver_with(&frame(100, 2), desc::RX_LS));
        assert!(core.deliver(&frame(1000, 3)));
        assert!(core.deliver(&frame(9, 4)));
        let mut small = [0u8; 600];
        // The too-long frame is dropped only for a caller whose buffer is too small.
        assert_eq!(gmac.receive_frame(&mut small), Ok(None));
    }
    let counters = gmac.link_snapshot().unwrap().counters;
    assert_eq!((counters.rx_errors, counters.rx_frames), (8, 0));

    let good = frame(300, 5);
    assert!(core.deliver(&good));
    assert_eq!(gmac.receive_frame(&mut out), Ok(Some(300)));
    assert_eq!(&out[..300], &good[..]);
}

#[test]
fn frames_the_core_had_no_descriptor_for_are_counted() {
    let (core, _mem, mut gmac) = running(Descriptors::Enhanced);
    for i in 0..4 {
        assert!(core.deliver(&frame(100, i)));
    }
    assert!(!core.deliver(&frame(100, 4)));
    assert!(!core.deliver(&frame(100, 5)));
    assert_eq!(gmac.poll(&mut MockDelay::new()), Ok(true));
    assert_eq!(gmac.link_snapshot().unwrap().counters.rx_errors, 2);

    let mut out = [0u8; 1514];
    for i in 0..4 {
        assert_eq!(gmac.receive_frame(&mut out), Ok(Some(100)));
        assert_eq!(&out[..100], &frame(100, i)[..]);
    }
    assert!(core.deliver(&frame(100, 6)));
    assert_eq!(gmac.receive_frame(&mut out), Ok(Some(100)));
}

#[test]
fn a_fatal_bus_error_brings_the_dma_back_and_drops_what_was_in_flight() {
    let (core, mem, mut gmac) = running(Descriptors::Enhanced);
    let buffers = mem.live_buffers();
    gmac.send_frame(&frame(100, 1)).unwrap();
    gmac.send_frame(&frame(100, 2)).unwrap();
    core.bus_error();
    assert!(!core.deliver(&frame(100, 3)));

    assert_eq!(gmac.poll(&mut MockDelay::new()), Ok(true));
    assert_eq!(gmac.faults(), 1);
    assert_eq!(gmac.link_snapshot().unwrap().counters.tx_errors, 2);
    assert_eq!(
        mem.live_buffers(),
        buffers,
        "the rings are reused, not allocated again"
    );
    // The frames in flight are not sent again.
    assert_eq!(core.transmit(), 0);

    gmac.send_frame(&frame(100, 4)).unwrap();
    assert_eq!(core.transmit(), 1);
    assert_eq!(core.sent(), vec![frame(100, 4)]);
    assert!(core.deliver(&frame(100, 5)));
    let mut out = [0u8; 1514];
    assert_eq!(gmac.receive_frame(&mut out), Ok(Some(100)));
}

#[test]
fn a_missing_reference_clock_times_out_and_every_poll_tries_again() {
    let (core, _mem, mut gmac) = rig(Descriptors::Enhanced);
    let mut delay = MockDelay::new();
    core.0.borrow_mut().clock_dead = true;
    core.cable(true);
    assert_eq!(gmac.init(&mut delay), Err(Status::TIMED_OUT));
    assert_eq!(gmac.poll(&mut delay), Err(Status::TIMED_OUT));
    assert!(!gmac.link_up());

    core.0.borrow_mut().clock_dead = false;
    assert_eq!(gmac.poll(&mut delay), Ok(true));
    gmac.send_frame(&frame(100, 1)).unwrap();
    assert_eq!(core.transmit(), 1);
}

#[test]
fn memory_the_engine_cannot_reach_is_refused_and_released() {
    // Buffers above 4 GiB.
    let mem = MockDma::new();
    let core = Core::new(mem.clone(), true);
    let mdio = Mdio::new(MacView(core.clone()), MockDelay::new(), 80_000_000).unwrap();
    let config = Config {
        mac_address: MAC,
        descriptors: Descriptors::Enhanced,
        link_id: "eth0",
    };
    let mut gmac: Driver = Gmac::new(
        MacView(core.clone()),
        DmaView(core),
        mem.clone(),
        Clause22Phy::new(mdio, PHY).unwrap(),
        config,
    );
    assert_eq!(
        gmac.init(&mut MockDelay::new()),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(mem.live_buffers(), 0);
}

#[test]
fn mdio_moves_registers_through_the_mac() {
    let core = Core::new(MockDma::at(0), true);
    let mut mdio = Mdio::new(MacView(core.clone()), MockDelay::new(), 125_000_000).unwrap();
    assert_eq!(mdio.read(PHY, 2), Ok(0x0243));
    assert_eq!(mdio.read(7, 2), Ok(0xffff));
    mdio.write(PHY, ADVERTISE as u8, 0x0181).unwrap();
    assert_eq!(core.0.borrow().phy[ADVERTISE], 0x0181);
    // The clock range for 100 to 150 MHz.
    assert_eq!((core.mac_reg(reg::MII_ADDR) >> reg::MII_CR_SHIFT) & 0xf, 1);
    assert_eq!(mdio.read(32, 0), Err(ErrorKind::InvalidInput));
    assert_eq!(mdio.read(PHY, 32), Err(ErrorKind::InvalidInput));

    core.0.borrow_mut().mii_stuck = true;
    assert_eq!(mdio.read(PHY, 1), Err(ErrorKind::Timeout));

    assert_eq!(csr_range(19_999_999), None);
    assert_eq!(csr_range(20_000_000), Some(2));
    assert_eq!(csr_range(80_000_000), Some(0));
    assert_eq!(csr_range(800_000_000), None);
    assert!(Mdio::new(MacView(core), MockDelay::new(), 10_000_000).is_err());
}

#[test]
fn the_frame_path_allocates_nothing() {
    let (core, _mem, mut gmac) = running(Descriptors::Enhanced);
    core.0.borrow_mut().keep_sent = false;
    let outgoing = frame(1000, 1);
    let incoming = frame(1200, 2);
    let mut out = [0u8; 1514];
    let ((), count) = allocations(|| {
        for _ in 0..64 {
            gmac.send_frame(&outgoing).unwrap();
            core.transmit();
            core.deliver(&incoming);
            assert_eq!(gmac.receive_frame(&mut out), Ok(Some(1200)));
        }
    });
    assert_eq!(count, 0);
    assert_eq!(core.0.borrow().sent_count, 64);
}
