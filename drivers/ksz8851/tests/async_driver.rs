#![cfg(feature = "async")]

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use lemnos_contract_net_link::{Ipv4Addr, LinkState, LinkTransport, MacAddr};
use lemnos_driver_ksz8851::{
    CIDER_ID, FCS_LEN, InitConfig, Ksz8851, LinkSpeed, bits, dword_align, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::delay::DelayNs as AsyncDelayNs;
use lemnos_hal::asynch::spi::SpiDevice as AsyncSpiDevice;
use lemnos_hal::spi::{ErrorType, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(val) = Pin::as_mut(&mut fut).poll(&mut cx) {
            return val;
        }
    }
}

struct AsyncNoopDelay;
impl AsyncDelayNs for AsyncNoopDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

struct AsyncMockKsz8851 {
    regs: [u16; 128],
    rx_stream: [u8; 256],
    rx_stream_len: usize,
    rx_read_pos: usize,
    rx_count: usize,
    tx_buf: [u8; 2048],
    tx_len: usize,
    last_tx_frame_len: usize,
}

impl AsyncMockKsz8851 {
    fn new() -> Self {
        let mut s = Self {
            regs: [0u16; 128],
            rx_stream: [0u8; 256],
            rx_stream_len: 0,
            rx_read_pos: 0,
            rx_count: 0,
            tx_buf: [0u8; 2048],
            tx_len: 0,
            last_tx_frame_len: 0,
        };
        s.regs[(reg::CIDER >> 1) as usize] = CIDER_ID | 0x0004; // rev 2
        s.regs[(reg::TXMIR >> 1) as usize] = 0x1800;
        s.regs[(reg::P1MBSR >> 1) as usize] = bits::P1MBSR_LINK_STATUS | bits::P1MBSR_AN_COMPLETE;
        s.regs[(reg::P1SR >> 1) as usize] =
            bits::P1SR_LINK_GOOD | bits::P1SR_AN_DONE | bits::P1SR_OP_SPEED | bits::P1SR_OP_DUPLEX;
        s
    }

    fn set_rx_frame(&mut self, frame: &[u8]) {
        let raw_len = frame.len() + FCS_LEN;
        let aligned_len = dword_align(raw_len);
        self.rx_stream[0..4].copy_from_slice(&[0; 4]);
        self.rx_stream[4..6].copy_from_slice(&bits::RXFHSR_RXFV.to_le_bytes());
        self.rx_stream[6..8].copy_from_slice(&(raw_len as u16).to_le_bytes());
        self.rx_stream[8..8 + frame.len()].copy_from_slice(frame);
        self.rx_stream[8 + frame.len()..8 + aligned_len].fill(0);
        self.rx_stream_len = 8 + aligned_len;
        self.rx_read_pos = 0;
        self.rx_count = 1;
        self.regs[(reg::RXFCTR >> 1) as usize] = 0x0101;
        self.regs[(reg::RXFHSR >> 1) as usize] = bits::RXFHSR_RXFV;
        self.regs[(reg::RXFHBCR >> 1) as usize] = raw_len as u16;
    }

    fn decode_reg_addr(cmd_hi: u8, cmd_lo: u8) -> u8 {
        let word = u16::from_be_bytes([cmd_hi, cmd_lo]);
        let be = (word >> 10) & 0x0F;
        let dword = ((word >> 2) & 0xFC) as u8;
        if be == 0x0C { dword + 2 } else { dword }
    }

    fn write_reg16(&mut self, addr: u8, val: u16) {
        let idx = (addr >> 1) as usize;
        match addr {
            reg::ISR => self.regs[idx] &= !val,
            reg::RXFCTR => {
                self.regs[idx] = (self.regs[idx] & 0xFF00) | (val & 0x00FF);
            }
            reg::TXQCR => {
                if (val & bits::TXQCR_METFE) != 0 && self.tx_len >= 4 {
                    self.last_tx_frame_len =
                        u16::from_le_bytes([self.tx_buf[2], self.tx_buf[3]]) as usize;
                    self.tx_len = 0;
                }
                self.regs[idx] = val & !bits::TXQCR_METFE;
            }
            reg::RXQCR => {
                let prev_sda = (self.regs[idx] & bits::RXQCR_SDA) != 0;
                let now_sda = (val & bits::RXQCR_SDA) != 0;
                if prev_sda && !now_sda && self.rx_count > 0 && self.rx_read_pos > 0 {
                    self.rx_count = 0;
                    self.regs[(reg::RXFCTR >> 1) as usize] &= 0x00FF;
                }
                self.regs[idx] = val & !bits::RXQCR_RRXEF;
            }
            _ => self.regs[idx] = val,
        }
    }
}

impl ErrorType for AsyncMockKsz8851 {
    type Error = ErrorKind;
}

impl AsyncSpiDevice for AsyncMockKsz8851 {
    async fn transaction(
        &mut self,
        operations: &mut [Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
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
                                reg_addr = Self::decode_reg_addr(bytes[0], bytes[1]);
                                idx = 2;
                            }
                            0x80 | 0xC0 => idx = 1,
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
                                self.write_reg16(reg_addr, u16::from_le_bytes(reg_write_buf));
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
                        let val = self.regs[(reg_addr >> 1) as usize];
                        buf.copy_from_slice(&val.to_le_bytes());
                    }
                    Some(0x80) => {
                        for slot in buf.iter_mut() {
                            if self.rx_read_pos < self.rx_stream_len {
                                *slot = self.rx_stream[self.rx_read_pos];
                                self.rx_read_pos += 1;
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
fn async_init_rx_tx_and_snapshot_match_sync() {
    let mac = MacAddr::new([0x02, 0x88, 0x51, 0x10, 0x20, 0x30]);
    let mut mock = AsyncMockKsz8851::new();
    let rx_payload = [0x66u8; 50];
    mock.set_rx_frame(&rx_payload);
    let mut dev = Ksz8851::new(mock);
    let mut delay = AsyncNoopDelay;
    let mut rx_buf = [0u8; 128];

    block_on(async {
        let id = dev
            .init_async(&InitConfig::new(mac), &mut delay)
            .await
            .unwrap();
        assert!(id.is_ksz8851());
        assert_eq!(id.revision, 2);
        assert_eq!(dev.read_mac_async().await.unwrap(), mac);

        let phy = dev.phy_status_async().await.unwrap();
        assert!(phy.link_up);
        assert_eq!(phy.speed, Some(LinkSpeed::Mbps100));
        assert!(phy.full_duplex);

        let tx_frame = [0x77u8; 46];
        dev.send_frame_async(&tx_frame).await.unwrap();
        let n = dev.recv_frame_async(&mut rx_buf).await.unwrap().unwrap();
        assert_eq!(n, rx_payload.len());
        assert_eq!(&rx_buf[..n], &rx_payload);

        let snap = dev
            .to_net_link_snapshot_async("eth0", Some(Ipv4Addr::new(10, 42, 0, 9)), 24)
            .await
            .unwrap();
        assert_eq!(snap.transport, LinkTransport::EthernetRmii);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert_eq!(snap.counters.tx_frames, 1);
        assert_eq!(snap.counters.rx_frames, 1);
    });

    let mock = dev.free();
    assert_eq!(mock.last_tx_frame_len, 46);
}

#[test]
fn async_steady_state_operations_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0x88, 0x51, 0x40, 0x50, 0x60]);
    let mut mock = AsyncMockKsz8851::new();
    let frame = [0x5Au8; 64];
    mock.set_rx_frame(&frame);
    let mut dev = Ksz8851::new(mock);
    let mut delay = AsyncNoopDelay;
    block_on(async {
        dev.init_async(&InitConfig::new(mac), &mut delay)
            .await
            .unwrap();
    });
    let mut rx_buf = [0u8; 128];

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.is_link_up_async().await.unwrap());
            dev.send_frame_async(&frame).await.unwrap();
            let n = dev.recv_frame_async(&mut rx_buf).await.unwrap().unwrap();
            assert_eq!(n, frame.len());
            let snap = dev
                .to_net_link_snapshot_async("eth0", Some(Ipv4Addr::new(169, 254, 10, 10)), 16)
                .await
                .unwrap();
            assert_eq!(snap.speed_mbps, 100);
        });
    });
    assert_eq!(allocs, 0);
}
