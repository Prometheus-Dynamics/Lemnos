use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor, McuDeviceRegistry};
use lemnos_contract_net_link::{Ipv4Addr, LinkState, LinkTransport, MacAddr};
use lemnos_core::Status;
use lemnos_driver_ksz8851::{
    CIDER_ID, FCS_LEN, InitConfig, Ksz8851, LinkSpeed, MAX_TX_FRAME_LEN, MIN_FRAME_LEN, bits,
    dword_align, encode_reg16_cmd, opcode, reg,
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

struct RxQueueEntry {
    status: u16,
    raw_len: usize,
    stream: [u8; 256],
    stream_len: usize,
    read_pos: usize,
}

impl RxQueueEntry {
    const fn empty() -> Self {
        Self {
            status: 0,
            raw_len: 0,
            stream: [0u8; 256],
            stream_len: 0,
            read_pos: 0,
        }
    }
}

struct MockKsz8851 {
    regs: [u16; 128], // indexed by addr >> 1
    mbsr_latched_low: bool,
    rx_entries: [RxQueueEntry; 4],
    rx_head: usize,
    rx_count: usize,
    tx_buf: [u8; 2048],
    tx_len: usize,
    last_tx_frame: [u8; 2048],
    last_tx_frame_len: usize,
    tx_count: usize,
    released_error_frames: usize,
    fail_next: Option<ErrorKind>,
}

impl MockKsz8851 {
    fn new() -> Self {
        let mut s = Self {
            regs: [0u16; 128],
            mbsr_latched_low: false,
            rx_entries: [
                RxQueueEntry::empty(),
                RxQueueEntry::empty(),
                RxQueueEntry::empty(),
                RxQueueEntry::empty(),
            ],
            rx_head: 0,
            rx_count: 0,
            tx_buf: [0u8; 2048],
            tx_len: 0,
            last_tx_frame: [0u8; 2048],
            last_tx_frame_len: 0,
            tx_count: 0,
            released_error_frames: 0,
            fail_next: None,
        };
        s.regs[(reg::CIDER >> 1) as usize] = CIDER_ID | 0x0002; // rev 1
        s.regs[(reg::TXMIR >> 1) as usize] = 0x1800; // 6 KiB free
        s.regs[(reg::P1MBSR >> 1) as usize] = bits::P1MBSR_LINK_STATUS | bits::P1MBSR_AN_COMPLETE;
        s.regs[(reg::P1SR >> 1) as usize] =
            bits::P1SR_LINK_GOOD | bits::P1SR_AN_DONE | bits::P1SR_OP_SPEED | bits::P1SR_OP_DUPLEX;
        s
    }

    fn enqueue_rx_frame(&mut self, frame: &[u8], status: u16) {
        assert!(self.rx_count < self.rx_entries.len());
        let slot = (self.rx_head + self.rx_count) % self.rx_entries.len();
        let raw_len = frame.len() + FCS_LEN;
        let aligned_len = dword_align(raw_len);
        let entry = &mut self.rx_entries[slot];
        entry.status = status;
        entry.raw_len = raw_len;
        entry.read_pos = 0;
        // 4 dummy bytes + 4-byte header + payload + 4-byte FCS + DWORD pad
        entry.stream[0..4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        entry.stream[4..6].copy_from_slice(&status.to_le_bytes());
        entry.stream[6..8].copy_from_slice(&(raw_len as u16).to_le_bytes());
        entry.stream[8..8 + frame.len()].copy_from_slice(frame);
        entry.stream[8 + frame.len()..8 + raw_len].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        for b in &mut entry.stream[8 + raw_len..8 + aligned_len] {
            *b = 0;
        }
        entry.stream_len = 8 + aligned_len;
        self.rx_count += 1;
        self.refresh_rx_regs();
    }

    fn pop_rx_entry(&mut self) {
        if self.rx_count > 0 {
            self.rx_head = (self.rx_head + 1) % self.rx_entries.len();
            self.rx_count -= 1;
        }
        self.refresh_rx_regs();
    }

    fn refresh_rx_regs(&mut self) {
        let low = self.regs[(reg::RXFCTR >> 1) as usize] & 0x00FF;
        self.regs[(reg::RXFCTR >> 1) as usize] = ((self.rx_count as u16) << 8) | low;
        if self.rx_count > 0 {
            let e = &self.rx_entries[self.rx_head];
            self.regs[(reg::RXFHSR >> 1) as usize] = e.status;
            self.regs[(reg::RXFHBCR >> 1) as usize] = (e.raw_len as u16) & bits::RXFHBCR_MASK;
        } else {
            self.regs[(reg::RXFHSR >> 1) as usize] = 0;
            self.regs[(reg::RXFHBCR >> 1) as usize] = 0;
        }
    }

    fn decode_reg_addr(cmd_hi: u8, cmd_lo: u8) -> u8 {
        let word = u16::from_be_bytes([cmd_hi, cmd_lo]);
        let be = (word >> 10) & 0x0F;
        let dword = ((word >> 2) & 0xFC) as u8;
        if be == 0x0C { dword + 2 } else { dword }
    }

    fn read_reg16(&mut self, addr: u8) -> u16 {
        let idx = (addr >> 1) as usize;
        if addr == reg::P1MBSR && self.mbsr_latched_low {
            self.mbsr_latched_low = false;
            return self.regs[idx] & !bits::P1MBSR_LINK_STATUS;
        }
        self.regs[idx]
    }

    fn write_reg16(&mut self, addr: u8, val: u16) {
        let idx = (addr >> 1) as usize;
        match addr {
            reg::ISR => {
                self.regs[idx] &= !val;
            }
            reg::RXFCTR => {
                // High byte [15:8] is read-only hardware frame count.
                self.regs[idx] = (self.regs[idx] & 0xFF00) | (val & 0x00FF);
            }
            reg::TXQCR => {
                if (val & bits::TXQCR_METFE) != 0 && self.tx_len >= 4 {
                    let frame_len = u16::from_le_bytes([self.tx_buf[2], self.tx_buf[3]]) as usize;
                    let available = (self.tx_len - 4)
                        .min(frame_len)
                        .min(self.last_tx_frame.len());
                    self.last_tx_frame[..available].copy_from_slice(&self.tx_buf[4..4 + available]);
                    self.last_tx_frame_len = available;
                    self.tx_len = 0;
                    self.tx_count += 1;
                }
                self.regs[idx] = val & !bits::TXQCR_METFE;
            }
            reg::RXQCR => {
                let prev_sda = (self.regs[idx] & bits::RXQCR_SDA) != 0;
                let now_sda = (val & bits::RXQCR_SDA) != 0;
                if (val & bits::RXQCR_RRXEF) != 0 {
                    self.released_error_frames += 1;
                    self.pop_rx_entry();
                } else if prev_sda && !now_sda && self.rx_count > 0 {
                    // Auto-dequeue frame when SDA clears after full read.
                    if self.rx_entries[self.rx_head].read_pos > 0 {
                        self.pop_rx_entry();
                    }
                }
                self.regs[idx] = val & !bits::RXQCR_RRXEF;
            }
            _ => {
                self.regs[idx] = val;
            }
        }
    }
}

impl ErrorType for MockKsz8851 {
    type Error = ErrorKind;
}

impl SpiDevice for MockKsz8851 {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        let mut mode: Option<u8> = None;
        let mut reg_addr: u8 = 0;
        let mut reg_write_buf = [0u8; 2];
        let mut reg_write_idx = 0usize;

        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    let mut idx = 0;
                    if mode.is_none() && !bytes.is_empty() {
                        let op_bits = bytes[0] & 0xC0;
                        mode = Some(op_bits);
                        match op_bits {
                            0x00 | 0x40 => {
                                assert!(bytes.len() >= 2);
                                reg_addr = Self::decode_reg_addr(bytes[0], bytes[1]);
                                idx = 2;
                            }
                            0x80 | 0xC0 => {
                                idx = 1;
                            }
                            _ => unreachable!(),
                        }
                    }
                    match mode {
                        Some(0x40) => {
                            for &b in &bytes[idx..] {
                                if reg_write_idx < 2 {
                                    reg_write_buf[reg_write_idx] = b;
                                    reg_write_idx += 1;
                                }
                            }
                            if reg_write_idx == 2 {
                                let val = u16::from_le_bytes(reg_write_buf);
                                self.write_reg16(reg_addr, val);
                                reg_write_idx = 0;
                            }
                        }
                        Some(0xC0) => {
                            for &b in &bytes[idx..] {
                                if self.tx_len < self.tx_buf.len() {
                                    self.tx_buf[self.tx_len] = b;
                                    self.tx_len += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Operation::Read(buf) => match mode {
                    Some(0x00) => {
                        assert_eq!(buf.len(), 2);
                        let val = self.read_reg16(reg_addr);
                        buf.copy_from_slice(&val.to_le_bytes());
                    }
                    Some(0x80) => {
                        for slot in buf.iter_mut() {
                            if self.rx_count > 0 {
                                let e = &mut self.rx_entries[self.rx_head];
                                if e.read_pos < e.stream_len {
                                    *slot = e.stream[e.read_pos];
                                    e.read_pos += 1;
                                } else {
                                    *slot = 0;
                                }
                            } else {
                                *slot = 0;
                            }
                        }
                    }
                    _ => {}
                },
                Operation::Transfer(_, _)
                | Operation::TransferInPlace(_)
                | Operation::DelayNs(_) => {}
            }
        }
        Ok(())
    }
}

#[test]
fn probes_cider_inits_mac_phy_and_exports_snapshot() {
    // Verify SPI command encoding matches KSZ8851SNL Table 3-1.
    assert_eq!(encode_reg16_cmd(opcode::REG_READ, reg::CIDER), [0x0F, 0x00]);
    assert_eq!(encode_reg16_cmd(opcode::REG_WRITE, reg::MARL), [0x4C, 0x40]);
    assert_eq!(encode_reg16_cmd(opcode::REG_WRITE, reg::MARM), [0x70, 0x40]);

    let mut mock = MockKsz8851::new();
    mock.regs[(reg::CIDER >> 1) as usize] = 0xFFFF;
    let mut bad = Ksz8851::new(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.regs[(reg::CIDER >> 1) as usize] = CIDER_ID | 0x0002;
    mock.mbsr_latched_low = true;

    let mac = MacAddr::new([0x02, 0x88, 0x51, 0xAA, 0xBB, 0xCC]);
    let mut dev = Ksz8851::new(mock);
    let mut delay = NoopDelay;
    let id = dev.init(&InitConfig::new(mac), &mut delay).unwrap();
    assert!(id.is_ksz8851());
    assert_eq!(id.revision, 1);
    assert_eq!(dev.mac(), mac);
    assert_eq!(dev.read_mac().unwrap(), mac);

    // Double-read P1MBSR clears latched-low link bit and decodes 100M full-duplex.
    let st = dev.phy_status().unwrap();
    assert!(st.link_up);
    assert!(st.an_complete);
    assert_eq!(st.speed, Some(LinkSpeed::Mbps100));
    assert!(st.full_duplex);
    assert!(dev.is_link_up().unwrap());

    // Test 10M half-duplex decode via P1SR.
    dev.write_reg16(reg::P1SR, bits::P1SR_LINK_GOOD | bits::P1SR_AN_DONE)
        .unwrap();
    let st10 = dev.phy_status().unwrap();
    assert_eq!(st10.speed, Some(LinkSpeed::Mbps10));
    assert!(!st10.full_duplex);

    // Restore 100M full-duplex and export NetLinkSnapshot + registry sync.
    dev.write_reg16(
        reg::P1SR,
        bits::P1SR_LINK_GOOD | bits::P1SR_AN_DONE | bits::P1SR_OP_SPEED | bits::P1SR_OP_DUPLEX,
    )
    .unwrap();
    let ip = Ipv4Addr::new(10, 42, 7, 1);
    let snap = dev.to_net_link_snapshot("eth0", Some(ip), 24).unwrap();
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, Some(mac.octets()));
    assert_eq!(snap.ipv4, Some(ip));
    assert_eq!(snap.prefix_len, 24);

    let mut reg_map: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg_map
        .register(DeviceDescriptor::new(
            "eth0",
            DeviceClass::NetworkPhy,
            "ksz8851",
        ))
        .unwrap();
    snap.sync_to_registry(&mut reg_map).unwrap();

    // Link down sets speed 0 and LinkState::Down.
    dev.write_reg16(reg::P1SR, 0x0000).unwrap();
    let down = dev.to_net_link_snapshot("eth0", None, 0).unwrap();
    assert_eq!(down.state, LinkState::Down);
    assert_eq!(down.speed_mbps, 0);
    assert!(!down.full_duplex);
}

#[test]
fn qmu_rx_tx_fifo_framing_and_error_recovery() {
    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let mut dev = Ksz8851::new(MockKsz8851::new());
    let mut delay = NoopDelay;
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();

    let mut rx_buf = [0u8; 256];
    assert_eq!(dev.recv_frame(&mut rx_buf), Ok(None));

    // TX length validation.
    assert_eq!(
        dev.send_frame(&[0u8; MIN_FRAME_LEN - 1]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.send_frame(&[0u8; MAX_TX_FRAME_LEN + 1]),
        Err(Status::INVALID_ARGUMENT)
    );

    // TX with non-DWORD-aligned length (43 bytes -> padded to 44 bytes).
    let tx_frame = [0xABu8; 43];
    dev.send_frame(&tx_frame).unwrap();
    assert_eq!(dev.counters().tx_frames, 1);
    assert_eq!(dev.counters().tx_bytes, 43);

    // TX when TXMIR lacks free space returns BUSY.
    let mut mock = dev.free();
    assert_eq!(mock.tx_count, 1);
    assert_eq!(mock.last_tx_frame_len, 43);
    assert_eq!(&mock.last_tx_frame[..43], &tx_frame);
    mock.regs[(reg::TXMIR >> 1) as usize] = 16;
    let mut dev = Ksz8851::new(mock);
    assert_eq!(dev.send_frame(&tx_frame), Err(Status::BUSY));
    assert_eq!(dev.counters().tx_errors, 1);

    // Enqueue 3 RX frames: CRC error, oversized for small buf, then valid odd-length frame.
    let mut mock = dev.free();
    mock.regs[(reg::TXMIR >> 1) as usize] = 0x1800;
    let bad_frame = [0x11u8; 24];
    let big_frame = [0x22u8; 80];
    let good_frame = [0x33u8; 45];
    mock.enqueue_rx_frame(&bad_frame, bits::RXFHSR_RXFV | bits::RXFHSR_RXCE);
    mock.enqueue_rx_frame(&big_frame, bits::RXFHSR_RXFV);
    mock.enqueue_rx_frame(&good_frame, bits::RXFHSR_RXFV);

    let mut dev = Ksz8851::new(mock);
    assert_eq!(dev.rx_frame_count().unwrap(), 3);
    assert_eq!(dev.recv_frame(&mut rx_buf), Err(Status::IO));
    let mut small = [0u8; 32];
    assert_eq!(dev.recv_frame(&mut small), Err(Status::BUFFER_TOO_SMALL));
    let n = dev.recv_frame(&mut rx_buf).unwrap().unwrap();
    assert_eq!(n, good_frame.len());
    assert_eq!(&rx_buf[..n], &good_frame);
    assert_eq!(dev.recv_frame(&mut rx_buf), Ok(None));
    assert_eq!(dev.counters().rx_frames, 1);
    assert_eq!(dev.counters().rx_errors, 2);

    let mut mock = dev.free();
    assert_eq!(mock.released_error_frames, 2);
    mock.fail_next = Some(ErrorKind::Timeout);
    let mut dev = Ksz8851::new(mock);
    assert_eq!(dev.rx_frame_count(), Err(Status::IO));
}

#[test]
fn steady_state_rx_tx_and_phy_poll_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0x88, 0x51, 0x00, 0x00, 0x01]);
    let mut mock = MockKsz8851::new();
    let frame = [0x5Cu8; 62];
    mock.enqueue_rx_frame(&frame, bits::RXFHSR_RXFV);

    let mut dev = Ksz8851::new(mock);
    let mut delay = NoopDelay;
    dev.init(&InitConfig::new(mac), &mut delay).unwrap();
    let mut rx_buf = [0u8; 128];

    let ((), allocs) = allocations(|| {
        let phy = dev.phy_status().unwrap();
        assert!(phy.link_up);
        dev.send_frame(&frame).unwrap();
        let n = dev.recv_frame(&mut rx_buf).unwrap().unwrap();
        assert_eq!(n, frame.len());
        let snap = dev
            .to_net_link_snapshot("eth0", Some(Ipv4Addr::new(169, 254, 8, 8)), 16)
            .unwrap();
        assert_eq!(snap.speed_mbps, 100);
    });
    assert_eq!(allocs, 0);
}
