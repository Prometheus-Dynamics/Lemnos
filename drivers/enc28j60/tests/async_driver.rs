#![cfg(feature = "async")]

use lemnos_driver_enc28j60::{
    Enc28j60, InitConfig, Ipv4Addr, LinkState, MacAddr, RX_BUF_END, RX_BUF_START, Status, bits,
    opcode, phy_bits, phy_reg, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::spi::SpiDevice as AsyncSpiDevice;
use lemnos_hal::mock::{MockDelay, block_on};
use lemnos_hal::spi::{ErrorType as SpiErrorType, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct AsyncFakeEnc28j60Spi {
    banks: [[u8; 32]; 4],
    common: [u8; 5],
    phy: [u16; 32],
    sram: [u8; 8192],
    rx_write_cursor: u16,
    fail_next: Option<ErrorKind>,
}

impl AsyncFakeEnc28j60Spi {
    fn new() -> Self {
        let mut s = Self {
            banks: [[0; 32]; 4],
            common: [0; 5],
            phy: [0; 32],
            sram: [0; 8192],
            rx_write_cursor: RX_BUF_START,
            fail_next: None,
        };
        s.common[reg::ESTAT.addr as usize - 0x1B] = bits::ESTAT_CLKRDY;
        s.banks[3][reg::EREVID.addr as usize] = 0x06;
        s.phy[phy_reg::PHSTAT1 as usize] = phy_bits::PHSTAT1_LLSTAT;
        s.phy[phy_reg::PHSTAT2 as usize] = phy_bits::PHSTAT2_LSTAT | phy_bits::PHSTAT2_DPXSTAT;
        s
    }

    fn current_bank(&self) -> usize {
        (self.common[reg::ECON1.addr as usize - 0x1B] & bits::ECON1_BSEL_MASK) as usize
    }

    fn enqueue_rx_frame(&mut self, frame: &[u8]) {
        let rx_len = (frame.len() + 4) as u16;
        let total = 6 + rx_len as usize;
        let rx_ring_size = (RX_BUF_END as usize) + 1;
        let next_ptr = ((self.rx_write_cursor as usize + total) % rx_ring_size) as u16;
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
        for &b in hdr.iter().chain(frame.iter()).chain([0, 0, 0, 0].iter()) {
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

impl SpiErrorType for AsyncFakeEnc28j60Spi {
    type Error = ErrorKind;
}

impl AsyncSpiDevice for AsyncFakeEnc28j60Spi {
    async fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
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
            let mut ptr = u16::from_le_bytes([self.banks[0][0x00], self.banks[0][0x01]]);
            for slot in out.iter_mut() {
                *slot = self.sram[ptr as usize % self.sram.len()];
                ptr = ((ptr as usize + 1) % rx_ring_size) as u16;
            }
            let [lo, hi] = ptr.to_le_bytes();
            self.banks[0][0x00] = lo;
            self.banks[0][0x01] = hi;
            return Ok(());
        }
        if op == opcode::WBM {
            let mut ptr = u16::from_le_bytes([self.banks[0][0x02], self.banks[0][0x03]]);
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
            let [lo, hi] = ptr.to_le_bytes();
            self.banks[0][0x02] = lo;
            self.banks[0][0x03] = hi;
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
                    out[0] = 0xAA;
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
fn async_init_rx_tx_and_snapshot_match_sync() {
    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let mut dev = Enc28j60::new(AsyncFakeEnc28j60Spi::new());
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(
            dev.init_async(&InitConfig::new(mac), &mut delay).await,
            Ok(0x06)
        );
        assert_eq!(dev.read_mac_address_async().await, Ok(mac));

        let snap = dev
            .to_net_link_snapshot_async("eth0", Some(Ipv4Addr::new(10, 42, 4, 1)), 24)
            .await
            .unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 10);
        assert!(snap.full_duplex);

        let frame = [0x99u8; 36];
        dev.spi_mut().enqueue_rx_frame(&frame);
        let mut rx = [0u8; 64];
        assert_eq!(dev.recv_frame_async(&mut rx).await, Ok(Some(36)));
        assert_eq!(&rx[..36], &frame);
        dev.send_frame_async(&rx[..36]).await.unwrap();

        dev.spi_mut().fail_next = Some(ErrorKind::Timeout);
        assert_eq!(dev.read_phy_status_async().await, Err(Status::IO));
    });
}

#[test]
fn async_steady_state_operations_allocate_nothing() {
    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let mut dev = Enc28j60::new(AsyncFakeEnc28j60Spi::new());
    let mut delay = MockDelay::new();
    block_on(async {
        dev.init_async(&InitConfig::new(mac), &mut delay)
            .await
            .unwrap();
    });
    let tx = [0x77u8; 42];
    let mut rx = [0u8; 64];
    dev.spi_mut().enqueue_rx_frame(&tx);

    let ((), allocs) = allocations(|| {
        block_on(async {
            let snap = dev
                .to_net_link_snapshot_async("eth0", None, 0)
                .await
                .unwrap();
            assert_eq!(snap.state, LinkState::Up);
            assert_eq!(dev.recv_frame_async(&mut rx).await, Ok(Some(42)));
            dev.send_frame_async(&tx).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
