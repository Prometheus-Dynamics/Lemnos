#![cfg(feature = "async")]

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use lemnos_contract_net_link::{Ipv4Addr, LinkState, LinkTransport, MacAddr};
use lemnos_driver_dm9051::{
    Dm9051, FCS_LEN, InitConfig, LinkSpeed, PRODUCT_ID, RX_READY_BYTE, VENDOR_ID, bits, opcode,
    phy_reg, reg,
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

struct AsyncMockDm9051 {
    regs: [u8; 128],
    phy: [u16; 32],
    rx_fifo: [u8; 4096],
    rx_head: usize,
    rx_tail: usize,
    mrcmdx_prefetched: bool,
    tx_buf: [u8; 2048],
    tx_write_pos: usize,
    last_tx: [u8; 2048],
    last_tx_len: usize,
}

impl AsyncMockDm9051 {
    fn new() -> Self {
        let mut s = Self {
            regs: [0u8; 128],
            phy: [0u16; 32],
            rx_fifo: [0u8; 4096],
            rx_head: 0,
            rx_tail: 0,
            mrcmdx_prefetched: false,
            tx_buf: [0u8; 2048],
            tx_write_pos: 0,
            last_tx: [0u8; 2048],
            last_tx_len: 0,
        };
        let [vid_lo, vid_hi] = VENDOR_ID.to_le_bytes();
        let [pid_lo, pid_hi] = PRODUCT_ID.to_le_bytes();
        s.regs[reg::VIDL as usize] = vid_lo;
        s.regs[reg::VIDH as usize] = vid_hi;
        s.regs[reg::PIDL as usize] = pid_lo;
        s.regs[reg::PIDH as usize] = pid_hi;
        s.regs[reg::CHIPR as usize] = 0x19;
        s.phy[phy_reg::BMSR as usize] = bits::BMSR_LINK_STATUS | bits::BMSR_AN_COMPLETE;
        s.phy[phy_reg::DSCSR as usize] = bits::DSCSR_100M_FDX;
        s
    }

    fn enqueue_rx_frame(&mut self, frame: &[u8]) {
        let raw_len = (frame.len() + FCS_LEN) as u16;
        let [lo, hi] = raw_len.to_le_bytes();
        let hdr = [RX_READY_BYTE, 0x00, lo, hi];
        for &b in hdr.iter().chain(frame.iter()).chain([0, 0, 0, 0].iter()) {
            self.rx_fifo[self.rx_tail] = b;
            self.rx_tail = (self.rx_tail + 1) % self.rx_fifo.len();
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
                return 0x55;
            }
            self.mrcmdx_prefetched = false;
            return self.peek_rx_byte();
        }
        self.mrcmdx_prefetched = false;
        self.regs[addr as usize]
    }

    fn write_reg(&mut self, addr: u8, val: u8) {
        self.mrcmdx_prefetched = false;
        match addr {
            reg::NCR => {
                self.regs[addr as usize] = val & !bits::NCR_RST;
            }
            reg::MPCR => {
                if (val & bits::MPCR_RSTRX) != 0 {
                    self.rx_head = 0;
                    self.rx_tail = 0;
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
                        let [lo, hi] = self.phy[phy_idx].to_le_bytes();
                        self.regs[reg::EPDRL as usize] = lo;
                        self.regs[reg::EPDRH as usize] = hi;
                    } else if (val & bits::EPCR_ERPRW) != 0 {
                        self.phy[phy_idx] = u16::from_le_bytes([
                            self.regs[reg::EPDRL as usize],
                            self.regs[reg::EPDRH as usize],
                        ]);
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
                }
                self.regs[addr as usize] = val & !bits::TCR_TXREQ;
            }
            reg::ISR => {
                self.regs[addr as usize] &= !val;
            }
            _ => {
                self.regs[addr as usize] = val;
            }
        }
    }
}

impl ErrorType for AsyncMockDm9051 {
    type Error = ErrorKind;
}

impl AsyncSpiDevice for AsyncMockDm9051 {
    async fn transaction(
        &mut self,
        operations: &mut [Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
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
fn async_init_rx_tx_and_snapshot_match_sync() {
    let mac = MacAddr::new([0x02, 0x90, 0x51, 0x01, 0x02, 0x03]);
    let mut dev = Dm9051::new(AsyncMockDm9051::new());
    let mut delay = AsyncNoopDelay;

    block_on(async {
        let id = dev
            .init_async(&InitConfig::new(mac), &mut delay)
            .await
            .unwrap();
        assert!(id.is_dm9051());
        assert_eq!(id.chip_rev, 0x19);
        assert_eq!(dev.read_mac_async().await.unwrap(), mac);

        let phy = dev.phy_status_async().await.unwrap();
        assert!(phy.link_up);
        assert_eq!(phy.speed, Some(LinkSpeed::Mbps100));
        assert!(phy.full_duplex);

        let frame = [0x42u8; 48];
        dev.send_frame_async(&frame).await.unwrap();
        let snap = dev
            .to_net_link_snapshot_async("eth0", Some(Ipv4Addr::new(10, 42, 0, 5)), 24)
            .await
            .unwrap();
        assert_eq!(snap.transport, LinkTransport::EthernetRmii);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert_eq!(snap.counters.tx_frames, 1);
    });

    let mut mock = dev.free();
    assert_eq!(mock.last_tx_len, 48);
    let rx_payload = [0x99u8; 50];
    mock.enqueue_rx_frame(&rx_payload);
    let mut dev = Dm9051::new(mock);
    let mut rx_buf = [0u8; 128];
    block_on(async {
        let n = dev.recv_frame_async(&mut rx_buf).await.unwrap().unwrap();
        assert_eq!(n, rx_payload.len());
        assert_eq!(&rx_buf[..n], &rx_payload);
    });
}

#[test]
fn async_steady_state_operations_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0x90, 0x51, 0x04, 0x05, 0x06]);
    let mut dev = Dm9051::new(AsyncMockDm9051::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        dev.init_async(&InitConfig::new(mac), &mut delay)
            .await
            .unwrap();
    });

    let frame = [0x5Au8; 64];
    let mut mock = dev.free();
    mock.enqueue_rx_frame(&frame);
    let mut dev = Dm9051::new(mock);
    let mut rx_buf = [0u8; 128];

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.is_link_up_async().await.unwrap());
            dev.send_frame_async(&frame).await.unwrap();
            let n = dev.recv_frame_async(&mut rx_buf).await.unwrap().unwrap();
            assert_eq!(n, frame.len());
            let snap = dev
                .to_net_link_snapshot_async("eth0", Some(Ipv4Addr::new(169, 254, 9, 9)), 16)
                .await
                .unwrap();
            assert_eq!(snap.speed_mbps, 100);
        });
    });
    assert_eq!(allocs, 0);
}
