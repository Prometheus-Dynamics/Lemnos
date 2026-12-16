#![cfg(feature = "async")]

use lemnos_driver_w5500::{
    CHIP_VERSION, Ipv4Addr, LinkState, MacAddr, MacrawConfig, NetworkConfig, Socket, Status,
    UdpDatagramInfo, W5500, mr, phycfgr, reg, sn_cr, sn_mr, sn_sr, sock_reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::spi::SpiDevice as AsyncSpiDevice;
use lemnos_hal::mock::{MockDelay, block_on};
use lemnos_hal::spi::{ErrorType as SpiErrorType, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct AsyncFakeW5500Spi {
    common: [u8; 64],
    sock_regs: [[u8; 64]; 8],
    tx_buf: [[u8; 2048]; 8],
    rx_buf: [[u8; 2048]; 8],
    reset_polls_remaining: u8,
    fail_next: Option<ErrorKind>,
}

impl AsyncFakeW5500Spi {
    fn new() -> Self {
        let mut s = Self {
            common: [0; 64],
            sock_regs: [[0; 64]; 8],
            tx_buf: [[0; 2048]; 8],
            rx_buf: [[0; 2048]; 8],
            reset_polls_remaining: 1,
            fail_next: None,
        };
        s.common[reg::VERSIONR as usize] = CHIP_VERSION;
        s.common[reg::PHYCFGR as usize] =
            phycfgr::RST | phycfgr::DPX_FULL | phycfgr::SPD_100M | phycfgr::LNK_UP;
        for n in 0..8 {
            s.set_sock_u16(n, sock_reg::TX_FSR, 2048);
        }
        s
    }

    fn set_sock_u16(&mut self, n: usize, off: u16, v: u16) {
        let b = v.to_be_bytes();
        self.sock_regs[n][off as usize] = b[0];
        self.sock_regs[n][off as usize + 1] = b[1];
    }

    fn get_sock_u16(&self, n: usize, off: u16) -> u16 {
        u16::from_be_bytes([
            self.sock_regs[n][off as usize],
            self.sock_regs[n][off as usize + 1],
        ])
    }

    fn enqueue_macraw_rx(&mut self, frame: &[u8]) {
        let total = (frame.len() + 2) as u16;
        let wr = self.get_sock_u16(0, sock_reg::RX_WR);
        let hdr = total.to_be_bytes();
        for (i, &b) in hdr.iter().chain(frame.iter()).enumerate() {
            let idx = (wr.wrapping_add(i as u16) as usize) % self.rx_buf[0].len();
            self.rx_buf[0][idx] = b;
        }
        self.set_sock_u16(0, sock_reg::RX_WR, wr.wrapping_add(total));
        let rsr = self.get_sock_u16(0, sock_reg::RX_RSR).wrapping_add(total);
        self.set_sock_u16(0, sock_reg::RX_RSR, rsr);
    }

    fn enqueue_udp_rx(&mut self, sock: usize, src_ip: Ipv4Addr, src_port: u16, payload: &[u8]) {
        let total = (payload.len() + 8) as u16;
        let wr = self.get_sock_u16(sock, sock_reg::RX_WR);
        let mut hdr = [0u8; 8];
        hdr[0..4].copy_from_slice(&src_ip.octets());
        hdr[4..6].copy_from_slice(&src_port.to_be_bytes());
        hdr[6..8].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        for (i, &b) in hdr.iter().chain(payload.iter()).enumerate() {
            let idx = (wr.wrapping_add(i as u16) as usize) % self.rx_buf[sock].len();
            self.rx_buf[sock][idx] = b;
        }
        self.set_sock_u16(sock, sock_reg::RX_WR, wr.wrapping_add(total));
        let rsr = self
            .get_sock_u16(sock, sock_reg::RX_RSR)
            .wrapping_add(total);
        self.set_sock_u16(sock, sock_reg::RX_RSR, rsr);
    }

    fn exec_cmd(&mut self, n: usize, cmd: u8) {
        match cmd {
            sn_cr::OPEN => {
                let proto = self.sock_regs[n][sock_reg::MR as usize] & 0x0F;
                self.sock_regs[n][sock_reg::SR as usize] = match proto {
                    sn_mr::PROTO_UDP => sn_sr::UDP,
                    sn_mr::PROTO_MACRAW if n == 0 => sn_sr::MACRAW,
                    _ => sn_sr::CLOSED,
                };
            }
            sn_cr::CLOSE => self.sock_regs[n][sock_reg::SR as usize] = sn_sr::CLOSED,
            sn_cr::SEND => {
                let wr = self.get_sock_u16(n, sock_reg::TX_WR);
                self.set_sock_u16(n, sock_reg::TX_RD, wr);
            }
            sn_cr::RECV => {
                let rd = self.get_sock_u16(n, sock_reg::RX_RD);
                let wr = self.get_sock_u16(n, sock_reg::RX_WR);
                self.set_sock_u16(n, sock_reg::RX_RSR, wr.wrapping_sub(rd));
            }
            _ => {}
        }
        self.sock_regs[n][sock_reg::CR as usize] = 0;
    }
}

impl SpiErrorType for AsyncFakeW5500Spi {
    type Error = ErrorKind;
}

impl AsyncSpiDevice for AsyncFakeW5500Spi {
    async fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        let hdr = match &operations[0] {
            Operation::Write(b) if b.len() == 3 => [b[0], b[1], b[2]],
            _ => return Err(ErrorKind::InvalidInput),
        };
        let addr = u16::from_be_bytes([hdr[0], hdr[1]]);
        let bsb = hdr[2] >> 3;
        let is_write = (hdr[2] & 0x04) != 0;

        match (&mut operations[1], is_write) {
            (Operation::Write(data), true) => {
                if bsb == 0 {
                    for (i, &b) in data.iter().enumerate() {
                        let off = addr as usize + i;
                        if off < self.common.len() {
                            self.common[off] = b;
                        }
                    }
                } else {
                    let sock = (bsb >> 2) as usize;
                    match bsb & 0x03 {
                        1 => {
                            for (i, &b) in data.iter().enumerate() {
                                let off = addr as usize + i;
                                if off < self.sock_regs[sock].len() {
                                    self.sock_regs[sock][off] = b;
                                    if off == sock_reg::CR as usize && b != 0 {
                                        self.exec_cmd(sock, b);
                                    }
                                }
                            }
                        }
                        2 => {
                            for (i, &b) in data.iter().enumerate() {
                                let idx = (addr.wrapping_add(i as u16) as usize)
                                    % self.tx_buf[sock].len();
                                self.tx_buf[sock][idx] = b;
                            }
                        }
                        _ => return Err(ErrorKind::InvalidInput),
                    }
                }
                Ok(())
            }
            (Operation::Read(buf), false) => {
                if bsb == 0 {
                    for (i, slot) in buf.iter_mut().enumerate() {
                        let off = addr as usize + i;
                        if off == reg::MR as usize && (self.common[off] & mr::RST) != 0 {
                            if self.reset_polls_remaining == 0 {
                                self.common[off] &= !mr::RST;
                            } else {
                                self.reset_polls_remaining -= 1;
                            }
                        }
                        *slot = self.common.get(off).copied().unwrap_or(0);
                    }
                } else {
                    let sock = (bsb >> 2) as usize;
                    match bsb & 0x03 {
                        1 => {
                            for (i, slot) in buf.iter_mut().enumerate() {
                                *slot = self.sock_regs[sock]
                                    .get(addr as usize + i)
                                    .copied()
                                    .unwrap_or(0);
                            }
                        }
                        3 => {
                            for (i, slot) in buf.iter_mut().enumerate() {
                                let idx = (addr.wrapping_add(i as u16) as usize)
                                    % self.rx_buf[sock].len();
                                *slot = self.rx_buf[sock][idx];
                            }
                        }
                        _ => return Err(ErrorKind::InvalidInput),
                    }
                }
                Ok(())
            }
            _ => Err(ErrorKind::InvalidInput),
        }
    }
}

#[test]
fn async_init_macraw_udp_and_snapshot_match_sync() {
    let mut dev = W5500::new(AsyncFakeW5500Spi::new());
    let mut delay = MockDelay::new();
    let cfg = NetworkConfig {
        mac: MacAddr::new([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]),
        ip: Ipv4Addr::new(10, 42, 3, 1),
        subnet: Ipv4Addr::new(255, 255, 255, 0),
        gateway: Ipv4Addr::new(10, 42, 3, 254),
    };

    block_on(async {
        assert_eq!(dev.init_async(&cfg, &mut delay).await, Ok(CHIP_VERSION));
        assert_eq!(dev.read_network_config_async().await, Ok(cfg));

        let snap = dev.to_net_link_snapshot_async("eth0").await.unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);

        dev.open_macraw_async(MacrawConfig::default())
            .await
            .unwrap();
        dev.spi_mut().enqueue_macraw_rx(&[0xAB; 24]);
        let mut rx = [0u8; 64];
        assert_eq!(dev.macraw_recv_async(&mut rx).await, Ok(Some(24)));
        dev.macraw_send_async(&rx[..24]).await.unwrap();

        dev.open_udp_async(Socket::S2, 5353).await.unwrap();
        dev.spi_mut()
            .enqueue_udp_rx(2, Ipv4Addr::new(10, 42, 3, 2), 5353, b"mdns");
        let info = dev
            .udp_recv_async(Socket::S2, &mut rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            info,
            UdpDatagramInfo {
                src_ip: Ipv4Addr::new(10, 42, 3, 2),
                src_port: 5353,
                len: 4,
            }
        );
        dev.udp_send_async(Socket::S2, info.src_ip, info.src_port, b"ok")
            .await
            .unwrap();
        dev.close_socket_async(Socket::S2).await.unwrap();

        dev.spi_mut().fail_next = Some(ErrorKind::Timeout);
        assert_eq!(dev.read_phy_status_async().await, Err(Status::IO));
    });
    assert_eq!(delay.total_ns, 4_000_000);
}

#[test]
fn async_steady_state_operations_allocate_nothing() {
    let mut dev = W5500::new(AsyncFakeW5500Spi::new());
    block_on(async {
        dev.open_macraw_async(MacrawConfig::default())
            .await
            .unwrap();
    });
    let tx = [0x33u8; 42];
    let mut rx = [0u8; 64];
    dev.spi_mut().enqueue_macraw_rx(&tx);

    let ((), allocs) = allocations(|| {
        block_on(async {
            let snap = dev.to_net_link_snapshot_async("eth0").await.unwrap();
            assert_eq!(snap.state, LinkState::Up);
            assert_eq!(dev.macraw_recv_async(&mut rx).await, Ok(Some(42)));
            dev.macraw_send_async(&tx).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
