use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_enc28j60::{
    Enc28j60, InitConfig, Ipv4Addr, LinkState, LinkTransport, MacAddr, PhyStatus, RX_BUF_END,
    RX_BUF_START, Status, TX_BUF_START, bits, opcode, phy_bits, phy_reg, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::MockDelay;
use lemnos_hal::spi::{ErrorType as SpiErrorType, Operation, SpiDevice};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Default)]
struct TestPin {
    log: Vec<bool>,
}

impl PinErrorType for TestPin {
    type Error = ErrorKind;
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), ErrorKind> {
        self.log.push(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), ErrorKind> {
        self.log.push(true);
        Ok(())
    }
}

/// Fixed-size in-memory ENC28J60 emulator (zero heap allocations during steady-state tests).
struct FakeEnc28j60Spi {
    banks: [[u8; 32]; 4],
    common: [u8; 5], // 0x1B..=0x1F (EIE, EIR, ESTAT, ECON2, ECON1)
    phy: [u16; 32],
    sram: [u8; 8192],
    rx_write_cursor: u16,
    last_tx_len: usize,
    fail_next: Option<ErrorKind>,
}

impl FakeEnc28j60Spi {
    fn new() -> Self {
        let mut s = Self {
            banks: [[0; 32]; 4],
            common: [0; 5],
            phy: [0; 32],
            sram: [0; 8192],
            rx_write_cursor: RX_BUF_START,
            last_tx_len: 0,
            fail_next: None,
        };
        s.common[reg::ESTAT.addr as usize - 0x1B] = bits::ESTAT_CLKRDY;
        s.banks[3][reg::EREVID.addr as usize] = 0x06; // Rev B7
        s.phy[phy_reg::PHSTAT1 as usize] = phy_bits::PHSTAT1_LLSTAT;
        s.phy[phy_reg::PHSTAT2 as usize] = phy_bits::PHSTAT2_LSTAT | phy_bits::PHSTAT2_DPXSTAT;
        s
    }

    fn current_bank(&self) -> usize {
        (self.common[reg::ECON1.addr as usize - 0x1B] & bits::ECON1_BSEL_MASK) as usize
    }

    fn erdpt(&self) -> u16 {
        u16::from_le_bytes([self.banks[0][0x00], self.banks[0][0x01]])
    }

    fn set_erdpt(&mut self, v: u16) {
        let [lo, hi] = v.to_le_bytes();
        self.banks[0][0x00] = lo;
        self.banks[0][0x01] = hi;
    }

    fn ewrpt(&self) -> u16 {
        u16::from_le_bytes([self.banks[0][0x02], self.banks[0][0x03]])
    }

    fn set_ewrpt(&mut self, v: u16) {
        let [lo, hi] = v.to_le_bytes();
        self.banks[0][0x02] = lo;
        self.banks[0][0x03] = hi;
    }

    fn enqueue_rx_frame(&mut self, frame: &[u8]) {
        let rx_len = (frame.len() + 4) as u16; // includes 4-byte FCS
        let total = 6 + rx_len as usize;
        let rx_ring_size = (RX_BUF_END as usize) + 1;
        let next_ptr = ((self.rx_write_cursor as usize + total) % rx_ring_size) as u16;
        // Align next_ptr to even boundary like hardware does.
        let next_ptr = if (next_ptr & 1) != 0 {
            ((next_ptr as usize + 1) % rx_ring_size) as u16
        } else {
            next_ptr
        };
        let hdr = [
            next_ptr.to_le_bytes()[0],
            next_ptr.to_le_bytes()[1],
            rx_len.to_le_bytes()[0],
            rx_len.to_le_bytes()[1],
            0x80,
            0x00,
        ];
        let mut p = self.rx_write_cursor as usize;
        for &b in hdr
            .iter()
            .chain(frame.iter())
            .chain([0xDE, 0xAD, 0xBE, 0xEF].iter())
        {
            self.sram[p % rx_ring_size] = b;
            p = (p + 1) % rx_ring_size;
        }
        self.rx_write_cursor = next_ptr;
        self.banks[1][reg::EPKTCNT.addr as usize] =
            self.banks[1][reg::EPKTCNT.addr as usize].saturating_add(1);
    }

    fn read_ctrl(&self, addr: u8) -> u8 {
        if addr >= 0x1B {
            self.common[(addr - 0x1B) as usize]
        } else {
            self.banks[self.current_bank()][addr as usize]
        }
    }

    fn write_ctrl(&mut self, addr: u8, val: u8) {
        if addr >= 0x1B {
            self.common[(addr - 0x1B) as usize] = val;
            if addr == reg::ECON1.addr && (val & bits::ECON1_TXRTS) != 0 {
                let start = u16::from_le_bytes([self.banks[0][0x04], self.banks[0][0x05]]);
                let end = u16::from_le_bytes([self.banks[0][0x06], self.banks[0][0x07]]);
                self.last_tx_len = end.saturating_sub(start) as usize;
                // Auto-complete TX immediately in mock.
                self.common[(addr - 0x1B) as usize] &= !bits::ECON1_TXRTS;
            }
            if addr == reg::ECON2.addr && (val & bits::ECON2_PKTDEC) != 0 {
                self.banks[1][reg::EPKTCNT.addr as usize] =
                    self.banks[1][reg::EPKTCNT.addr as usize].saturating_sub(1);
                self.common[(addr - 0x1B) as usize] &= !bits::ECON2_PKTDEC;
            }
            return;
        }
        let bank = self.current_bank();
        self.banks[bank][addr as usize] = val;
        // Handle MII read/write triggers in Bank 2.
        if bank == 2 && addr == reg::MICMD.addr && (val & bits::MICMD_MIIRD) != 0 {
            let phy_addr = (self.banks[2][reg::MIREGADR.addr as usize] & 0x1F) as usize;
            let [lo, hi] = self.phy[phy_addr].to_le_bytes();
            self.banks[2][reg::MIRDL.addr as usize] = lo;
            self.banks[2][reg::MIRDH.addr as usize] = hi;
        }
        if bank == 2 && addr == reg::MIWRH.addr {
            let phy_addr = (self.banks[2][reg::MIREGADR.addr as usize] & 0x1F) as usize;
            let word = u16::from_le_bytes([self.banks[2][reg::MIWRL.addr as usize], val]);
            self.phy[phy_addr] = word;
        }
    }
}

impl SpiErrorType for FakeEnc28j60Spi {
    type Error = ErrorKind;
}

impl SpiDevice for FakeEnc28j60Spi {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        let first = match &operations[0] {
            Operation::Write(b) if !b.is_empty() => b,
            _ => return Err(ErrorKind::InvalidInput),
        };
        let op = first[0];
        if op == opcode::SRC {
            self.common[reg::ECON1.addr as usize - 0x1B] = 0;
            self.common[reg::ESTAT.addr as usize - 0x1B] = bits::ESTAT_CLKRDY;
            return Ok(());
        }
        if op == opcode::RBM {
            let Operation::Read(out) = &mut operations[1] else {
                return Err(ErrorKind::InvalidInput);
            };
            let rx_ring_size = (RX_BUF_END as usize) + 1;
            let mut ptr = self.erdpt();
            for slot in out.iter_mut() {
                *slot = self.sram[ptr as usize % self.sram.len()];
                ptr = if (ptr as usize) < rx_ring_size {
                    ((ptr as usize + 1) % rx_ring_size) as u16
                } else {
                    ptr.wrapping_add(1) % 8192
                };
            }
            self.set_erdpt(ptr);
            return Ok(());
        }
        if op == opcode::WBM {
            let mut ptr = self.ewrpt();
            for &b in &first[1..] {
                self.sram[ptr as usize % self.sram.len()] = b;
                ptr = (ptr + 1) % 8192;
            }
            if operations.len() > 1
                && let Operation::Write(data) = &operations[1]
            {
                for &b in *data {
                    self.sram[ptr as usize % self.sram.len()] = b;
                    ptr = (ptr + 1) % 8192;
                }
            }
            self.set_ewrpt(ptr);
            return Ok(());
        }

        let cmd = op & 0xE0;
        let addr = op & 0x1F;
        match cmd {
            opcode::RCR => {
                let Operation::Read(out) = &mut operations[1] else {
                    return Err(ErrorKind::InvalidInput);
                };
                let val = self.read_ctrl(addr);
                if out.len() == 2 {
                    out[0] = 0xAA; // dummy byte for MAC/MII registers
                    out[1] = val;
                } else {
                    out[0] = val;
                }
                Ok(())
            }
            opcode::WCR => {
                self.write_ctrl(addr, first[1]);
                Ok(())
            }
            opcode::BFS => {
                let cur = self.read_ctrl(addr);
                self.write_ctrl(addr, cur | first[1]);
                Ok(())
            }
            opcode::BFC => {
                let cur = self.read_ctrl(addr);
                self.write_ctrl(addr, cur & !first[1]);
                Ok(())
            }
            _ => Err(ErrorKind::InvalidInput),
        }
    }
}

#[test]
fn probes_revid_inits_mac_phy_and_exports_snapshot() {
    let mut bad_spi = FakeEnc28j60Spi::new();
    bad_spi.banks[3][reg::EREVID.addr as usize] = 0x00;
    let mut bad = Enc28j60::new(bad_spi);
    let mut delay = MockDelay::new();
    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        bad.init(&InitConfig::new(mac), &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);

    let mut rst = TestPin::default();
    Enc28j60::<FakeEnc28j60Spi>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 12_000_000);

    let mut dev = Enc28j60::new(FakeEnc28j60Spi::new());
    let mut init_delay = MockDelay::new();
    assert_eq!(dev.init(&InitConfig::new(mac), &mut init_delay), Ok(0x06));
    assert_eq!(dev.read_mac_address(), Ok(mac));
    assert_eq!(
        dev.spi().phy[phy_reg::PHCON1 as usize],
        phy_bits::PHCON1_PDPXMD
    );
    assert_eq!(
        dev.spi().phy[phy_reg::PHCON2 as usize],
        phy_bits::PHCON2_HDLDIS
    );

    let phy = dev.read_phy_status().unwrap();
    assert!(phy.link_up && phy.full_duplex);
    let snap = dev
        .to_net_link_snapshot("eth0", Some(Ipv4Addr::new(10, 42, 7, 1)), 24)
        .unwrap();
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 10);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, Some(mac.octets()));

    let mut reg_map: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg_map
        .register(DeviceDescriptor::new(
            "eth0",
            DeviceClass::NetworkPhy,
            "enc28j60",
        ))
        .unwrap();
    snap.sync_to_registry(&mut reg_map).unwrap();
    let entry = reg_map.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(10));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

    let down = PhyStatus::decode(0, 0).to_snapshot("eth0", None, None, 0);
    assert_eq!(down.state, LinkState::Down);
    assert_eq!(down.speed_mbps, 0);
}

#[test]
fn sram_ring_buffer_rx_tx_and_errors() {
    let mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let mut dev = Enc28j60::new(FakeEnc28j60Spi::new());
    let mut delay = MockDelay::new();
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();

    assert_eq!(dev.recv_frame(&mut [0u8; 64]), Ok(None));

    let frame = [0xABu8; 42];
    dev.spi_mut().enqueue_rx_frame(&frame);
    assert_eq!(dev.pending_rx_packets(), Ok(1));
    // Undersized buffer fails closed without decrementing EPKTCNT.
    assert_eq!(
        dev.recv_frame(&mut [0u8; 16]),
        Err(Status::BUFFER_TOO_SMALL)
    );
    assert_eq!(dev.pending_rx_packets(), Ok(1));

    let mut out = [0u8; 64];
    assert_eq!(dev.recv_frame(&mut out), Ok(Some(42)));
    assert_eq!(&out[..42], &frame);
    assert_eq!(dev.pending_rx_packets(), Ok(0));
    // Verify Errata #14 odd ERXRDPT pointer!
    let erxrdpt = u16::from_le_bytes([dev.spi().banks[0][0x0C], dev.spi().banks[0][0x0D]]);
    assert_eq!(erxrdpt % 2, 1);

    // TX frame validation & transmit
    assert_eq!(dev.send_frame(&[]), Err(Status::INVALID_ARGUMENT));
    dev.send_frame(&frame).unwrap();
    assert_eq!(dev.spi().last_tx_len, 42);
    assert_eq!(dev.spi().sram[TX_BUF_START as usize], 0x00); // control byte
    assert_eq!(
        &dev.spi().sram[TX_BUF_START as usize + 1..TX_BUF_START as usize + 43],
        &frame
    );

    // Invalid PHY address & SPI bus error
    assert_eq!(dev.read_phy(32), Err(Status::INVALID_ARGUMENT));
    dev.spi_mut().fail_next = Some(ErrorKind::Timeout);
    assert_eq!(dev.read_phy_status(), Err(Status::IO));
}

#[test]
fn steady_state_rx_tx_and_phy_poll_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]);
    let mut dev = Enc28j60::new(FakeEnc28j60Spi::new());
    let mut delay = MockDelay::new();
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();

    let tx = [0x42u8; 42];
    let mut rx = [0u8; 64];
    dev.spi_mut().enqueue_rx_frame(&tx);

    let ((), allocs) = allocations(|| {
        let snap = dev.to_net_link_snapshot("eth0", None, 0).unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(dev.recv_frame(&mut rx), Ok(Some(42)));
        dev.send_frame(&tx).unwrap();
    });
    assert_eq!(allocs, 0);
}
