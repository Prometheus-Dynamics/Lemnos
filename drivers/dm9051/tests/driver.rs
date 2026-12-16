use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor, McuDeviceRegistry};
use lemnos_contract_net_link::{Ipv4Addr, LinkState, LinkTransport, MacAddr};
use lemnos_core::Status;
use lemnos_driver_dm9051::{
    Dm9051, FCS_LEN, InitConfig, LinkSpeed, MAX_TX_FRAME_LEN, MIN_FRAME_LEN, PRODUCT_ID,
    RX_READY_BYTE, VENDOR_ID, bits, opcode, phy_reg, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::spi::{ErrorType, Operation, SpiDevice};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

struct NoopDelay;
impl DelayNs for NoopDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

struct MockDm9051 {
    regs: [u8; 128],
    phy: [u16; 32],
    bmsr_latched_low: bool,
    rx_fifo: [u8; 4096],
    rx_head: usize,
    rx_tail: usize,
    mrcmdx_prefetched: bool,
    force_mrcmdx: Option<u8>,
    tx_buf: [u8; 2048],
    tx_write_pos: usize,
    last_tx: [u8; 2048],
    last_tx_len: usize,
    tx_count: usize,
    rx_reset_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockDm9051 {
    fn new() -> Self {
        let mut s = Self {
            regs: [0u8; 128],
            phy: [0u16; 32],
            bmsr_latched_low: false,
            rx_fifo: [0u8; 4096],
            rx_head: 0,
            rx_tail: 0,
            mrcmdx_prefetched: false,
            force_mrcmdx: None,
            tx_buf: [0u8; 2048],
            tx_write_pos: 0,
            last_tx: [0u8; 2048],
            last_tx_len: 0,
            tx_count: 0,
            rx_reset_count: 0,
            fail_next: None,
        };
        let [vid_lo, vid_hi] = VENDOR_ID.to_le_bytes();
        let [pid_lo, pid_hi] = PRODUCT_ID.to_le_bytes();
        s.regs[reg::VIDL as usize] = vid_lo;
        s.regs[reg::VIDH as usize] = vid_hi;
        s.regs[reg::PIDL as usize] = pid_lo;
        s.regs[reg::PIDH as usize] = pid_hi;
        s.regs[reg::CHIPR as usize] = 0x18;
        s.regs[reg::NSR as usize] = bits::NSR_LINKST;
        s.phy[phy_reg::BMSR as usize] = bits::BMSR_LINK_STATUS | bits::BMSR_AN_COMPLETE;
        s.phy[phy_reg::DSCSR as usize] = bits::DSCSR_100M_FDX;
        s
    }

    fn enqueue_rx_frame(&mut self, frame: &[u8], status: u8) {
        let raw_len = (frame.len() + FCS_LEN) as u16;
        let [lo, hi] = raw_len.to_le_bytes();
        let hdr = [RX_READY_BYTE, status, lo, hi];
        for &b in hdr
            .iter()
            .chain(frame.iter())
            .chain([0xDE, 0xAD, 0xBE, 0xEF].iter())
        {
            self.rx_fifo[self.rx_tail] = b;
            self.rx_tail = (self.rx_tail + 1) % self.rx_fifo.len();
        }
    }

    fn rx_available(&self) -> usize {
        if self.rx_tail >= self.rx_head {
            self.rx_tail - self.rx_head
        } else {
            self.rx_fifo.len() - self.rx_head + self.rx_tail
        }
    }

    fn pop_rx_byte(&mut self) -> u8 {
        if self.rx_head == self.rx_tail {
            return 0;
        }
        let b = self.rx_fifo[self.rx_head];
        self.rx_head = (self.rx_head + 1) % self.rx_fifo.len();
        b
    }

    fn peek_rx_byte(&self) -> u8 {
        if self.rx_head == self.rx_tail {
            0x00
        } else {
            self.rx_fifo[self.rx_head]
        }
    }

    fn read_reg(&mut self, addr: u8) -> u8 {
        if addr == reg::MRCMDX {
            if !self.mrcmdx_prefetched {
                self.mrcmdx_prefetched = true;
                return 0xAA; // dummy pre-fetch byte
            }
            self.mrcmdx_prefetched = false;
            if let Some(forced) = self.force_mrcmdx.take() {
                return forced;
            }
            return self.peek_rx_byte();
        }
        self.mrcmdx_prefetched = false;
        self.regs[addr as usize]
    }

    fn write_reg(&mut self, addr: u8, val: u8) {
        self.mrcmdx_prefetched = false;
        match addr {
            reg::NCR => {
                // NCR.RST self-clears immediately in mock.
                self.regs[addr as usize] = val & !bits::NCR_RST;
            }
            reg::MPCR => {
                if (val & bits::MPCR_RSTRX) != 0 {
                    self.rx_head = 0;
                    self.rx_tail = 0;
                    self.rx_reset_count += 1;
                }
                if (val & bits::MPCR_RSTTX) != 0 {
                    self.tx_write_pos = 0;
                }
            }
            reg::EPCR => {
                self.regs[addr as usize] = val & !bits::EPCR_ERRE;
                if (val & bits::EPCR_EPOS) != 0 {
                    let phy_idx = (self.regs[reg::EPAR as usize] & 0x1F) as usize;
                    if (val & bits::EPCR_ERPRR) != 0 {
                        let word = if phy_idx == phy_reg::BMSR as usize && self.bmsr_latched_low {
                            self.bmsr_latched_low = false;
                            self.phy[phy_idx] & !bits::BMSR_LINK_STATUS
                        } else {
                            self.phy[phy_idx]
                        };
                        let [lo, hi] = word.to_le_bytes();
                        self.regs[reg::EPDRL as usize] = lo;
                        self.regs[reg::EPDRH as usize] = hi;
                    } else if (val & bits::EPCR_ERPRW) != 0 {
                        let word = u16::from_le_bytes([
                            self.regs[reg::EPDRL as usize],
                            self.regs[reg::EPDRH as usize],
                        ]);
                        self.phy[phy_idx] = word;
                    }
                }
            }
            reg::TCR => {
                if (val & bits::TCR_TXREQ) != 0 {
                    let tx_len = u16::from_le_bytes([
                        self.regs[reg::TXPLL as usize],
                        self.regs[reg::TXPLH as usize],
                    ]) as usize;
                    let copy_len = tx_len.min(self.tx_write_pos).min(self.last_tx.len());
                    self.last_tx[..copy_len].copy_from_slice(&self.tx_buf[..copy_len]);
                    self.last_tx_len = copy_len;
                    self.tx_write_pos = 0;
                    self.tx_count += 1;
                }
                self.regs[addr as usize] = val & !bits::TCR_TXREQ;
            }
            reg::ISR => {
                // Write-1-to-clear.
                self.regs[addr as usize] &= !val;
            }
            _ => {
                self.regs[addr as usize] = val;
            }
        }
    }
}

impl ErrorType for MockDm9051 {
    type Error = ErrorKind;
}

impl SpiDevice for MockDm9051 {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        let mut cmd_byte: Option<u8> = None;
        let mut offset: usize = 0;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    let mut idx = 0;
                    if cmd_byte.is_none() && !bytes.is_empty() {
                        cmd_byte = Some(bytes[0]);
                        idx = 1;
                    }
                    let Some(cmd) = cmd_byte else {
                        continue;
                    };
                    let is_write = (cmd & opcode::REG_WRITE) != 0;
                    let addr = cmd & 0x7F;
                    if is_write {
                        for &b in &bytes[idx..] {
                            if addr == reg::MWCMD {
                                if self.tx_write_pos < self.tx_buf.len() {
                                    self.tx_buf[self.tx_write_pos] = b;
                                    self.tx_write_pos += 1;
                                }
                            } else {
                                let target = (addr as usize + offset) & 0x7F;
                                self.write_reg(target as u8, b);
                                offset += 1;
                            }
                        }
                    }
                }
                Operation::Read(buf) => {
                    let Some(cmd) = cmd_byte else {
                        continue;
                    };
                    let addr = cmd & 0x7F;
                    if addr == reg::MRCMD {
                        for slot in buf.iter_mut() {
                            *slot = self.pop_rx_byte();
                        }
                    } else {
                        for slot in buf.iter_mut() {
                            let target = (addr as usize + offset) & 0x7F;
                            *slot = self.read_reg(target as u8);
                            offset += 1;
                        }
                    }
                }
                Operation::Transfer(_, _)
                | Operation::TransferInPlace(_)
                | Operation::DelayNs(_) => {}
            }
        }
        Ok(())
    }
}

#[test]
fn probes_vid_pid_inits_mac_phy_and_exports_snapshot() {
    let mut mock = MockDm9051::new();
    mock.regs[reg::VIDL as usize] = 0xFF;
    let mut bad = Dm9051::new(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.regs[reg::VIDL as usize] = (VENDOR_ID & 0xFF) as u8;
    mock.bmsr_latched_low = true;

    let mac = MacAddr::new([0x02, 0xD0, 0x90, 0x51, 0xAB, 0xCD]);
    let mut dev = Dm9051::new(mock);
    let mut delay = NoopDelay;
    let id = dev.init(&InitConfig::new(mac), &mut delay).unwrap();
    assert!(id.is_dm9051());
    assert_eq!(id.chip_rev, 0x18);
    assert_eq!(dev.mac(), mac);
    assert_eq!(dev.read_mac().unwrap(), mac);

    // Double-read BMSR clears latched-low link status and decodes 100M full-duplex.
    let st = dev.phy_status().unwrap();
    assert!(st.link_up);
    assert!(st.an_complete);
    assert_eq!(st.speed, Some(LinkSpeed::Mbps100));
    assert!(st.full_duplex);
    assert!(dev.is_link_up().unwrap());

    // Verify invalid PHY register index rejected.
    assert_eq!(dev.read_phy_reg(32), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write_phy_reg(32, 0), Err(Status::INVALID_ARGUMENT));

    // Verify all 4 DSCSR speed/duplex modes + link down.
    dev.write_phy_reg(phy_reg::DSCSR, bits::DSCSR_100M_HDX)
        .unwrap();
    let st = dev.phy_status().unwrap();
    assert_eq!(st.speed, Some(LinkSpeed::Mbps100));
    assert!(!st.full_duplex);

    dev.write_phy_reg(phy_reg::DSCSR, bits::DSCSR_10M_FDX)
        .unwrap();
    let st = dev.phy_status().unwrap();
    assert_eq!(st.speed, Some(LinkSpeed::Mbps10));
    assert!(st.full_duplex);

    dev.write_phy_reg(phy_reg::DSCSR, bits::DSCSR_10M_HDX)
        .unwrap();
    let st = dev.phy_status().unwrap();
    assert_eq!(st.speed, Some(LinkSpeed::Mbps10));
    assert!(!st.full_duplex);

    // Restore 100M full-duplex and export NetLinkSnapshot into McuDeviceRegistry.
    dev.write_phy_reg(phy_reg::DSCSR, bits::DSCSR_100M_FDX)
        .unwrap();
    let ip = Ipv4Addr::new(10, 42, 1, 10);
    let snap = dev.to_net_link_snapshot("eth0", Some(ip), 24).unwrap();
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, Some(mac.octets()));
    assert_eq!(snap.ipv4, Some(ip));
    assert_eq!(snap.prefix_len, 24);

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(DeviceDescriptor::new(
        "eth0",
        DeviceClass::NetworkPhy,
        "dm9051",
    ))
    .unwrap();
    snap.sync_to_registry(&mut reg).unwrap();

    // Link down sets speed 0 and LinkState::Down.
    dev.write_phy_reg(phy_reg::BMSR, 0x0000).unwrap();
    let down = dev.to_net_link_snapshot("eth0", None, 0).unwrap();
    assert_eq!(down.state, LinkState::Down);
    assert_eq!(down.speed_mbps, 0);
    assert!(!down.full_duplex);
}

#[test]
fn sram_rx_tx_framing_errors_and_drain() {
    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let mut dev = Dm9051::new(MockDm9051::new());
    let mut delay = NoopDelay;
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();

    // Empty RX returns Ok(None).
    let mut rx_buf = [0u8; 256];
    assert_eq!(dev.recv_frame(&mut rx_buf), Ok(None));

    // Frame length bounds on TX.
    assert_eq!(
        dev.send_frame(&[0u8; MIN_FRAME_LEN - 1]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.send_frame(&[0u8; MAX_TX_FRAME_LEN + 1]),
        Err(Status::INVALID_ARGUMENT)
    );

    // Valid TX frame is written via MWCMD and triggered via TCR.TXREQ.
    let tx_frame = [0xFFu8; 64];
    dev.send_frame(&tx_frame).unwrap();
    assert_eq!(dev.counters().tx_frames, 1);
    assert_eq!(dev.counters().tx_bytes, 64);

    // Enqueue 3 RX frames: oversized for small buf, CRC error, then valid frame.
    let mut mock = dev.free();
    assert_eq!(mock.tx_count, 1);
    assert_eq!(mock.last_tx_len, 64);
    assert_eq!(&mock.last_tx[..64], &tx_frame);

    let big_frame = [0x33u8; 100];
    let bad_frame = [0x44u8; 32];
    let good_frame = [0x55u8; 42];
    mock.enqueue_rx_frame(&big_frame, 0x00);
    mock.enqueue_rx_frame(&bad_frame, bits::RSR_CE);
    mock.enqueue_rx_frame(&good_frame, bits::RSR_MF); // multicast bit is NOT an error!

    let mut dev = Dm9051::new(mock);
    let mut small = [0u8; 32];
    assert_eq!(dev.recv_frame(&mut small), Err(Status::BUFFER_TOO_SMALL));
    assert_eq!(dev.recv_frame(&mut rx_buf), Err(Status::IO));
    let n = dev.recv_frame(&mut rx_buf).unwrap().unwrap();
    assert_eq!(n, good_frame.len());
    assert_eq!(&rx_buf[..n], &good_frame);
    assert_eq!(dev.recv_frame(&mut rx_buf), Ok(None));
    assert_eq!(dev.counters().rx_frames, 1);
    assert_eq!(dev.counters().rx_errors, 2);

    // Corrupt MRCMDX byte (> 0x01) triggers RX SRAM reset and returns Err(Status::IO).
    let mut mock = dev.free();
    let resets_before = mock.rx_reset_count;
    mock.force_mrcmdx = Some(0x02);
    let mut dev = Dm9051::new(mock);
    assert_eq!(dev.recv_frame(&mut rx_buf), Err(Status::IO));
    let mut mock = dev.free();
    assert_eq!(mock.rx_reset_count, resets_before + 1);
    assert_eq!(mock.rx_available(), 0);

    // SPI fault propagates cleanly as Err(Status::IO).
    mock.fail_next = Some(ErrorKind::Timeout);
    let mut dev = Dm9051::new(mock);
    assert_eq!(dev.read_nsr(), Err(Status::IO));
}

#[test]
fn steady_state_rx_tx_and_phy_poll_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let mut mock = MockDm9051::new();
    let frame = [0x7Au8; 60];
    mock.enqueue_rx_frame(&frame, 0x00);

    let mut dev = Dm9051::new(mock);
    let mut delay = NoopDelay;
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();
    // Re-enqueue after init (init resets RX pointers).
    let mut mock = dev.free();
    mock.enqueue_rx_frame(&frame, 0x00);
    let mut dev = Dm9051::new(mock);

    let mut rx_buf = [0u8; 128];
    let ((), allocs) = allocations(|| {
        let phy = dev.phy_status().unwrap();
        assert!(phy.link_up);
        dev.send_frame(&frame).unwrap();
        let n = dev.recv_frame(&mut rx_buf).unwrap().unwrap();
        assert_eq!(n, frame.len());
        let snap = dev
            .to_net_link_snapshot("eth0", Some(Ipv4Addr::new(169, 254, 1, 2)), 16)
            .unwrap();
        assert_eq!(snap.speed_mbps, 100);
    });
    assert_eq!(allocs, 0);
}
