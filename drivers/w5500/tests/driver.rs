use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_w5500::{
    CHIP_VERSION, Ipv4Addr, LinkState, LinkTransport, MacAddr, MacrawConfig, NetworkConfig,
    PhyStatus, Socket, Status, UdpDatagramInfo, W5500, mr, phycfgr, reg, sn_cr, sn_mr, sn_sr,
    sock_reg,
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

/// Stateful in-memory W5500 SPI emulator (fixed-size arrays -> zero heap allocs on steady-state!).
struct FakeW5500Spi {
    common: [u8; 64],
    sock_regs: [[u8; 64]; 8],
    tx_buf: [[u8; 2048]; 8],
    rx_buf: [[u8; 2048]; 8],
    reset_polls_remaining: u8,
    stuck_reset: bool,
    fail_next: Option<ErrorKind>,
    last_tx_len: [usize; 8],
}

impl FakeW5500Spi {
    fn new() -> Self {
        let mut s = Self {
            common: [0; 64],
            sock_regs: [[0; 64]; 8],
            tx_buf: [[0; 2048]; 8],
            rx_buf: [[0; 2048]; 8],
            reset_polls_remaining: 2,
            stuck_reset: false,
            fail_next: None,
            last_tx_len: [0; 8],
        };
        s.common[reg::VERSIONR as usize] = CHIP_VERSION;
        s.common[reg::PHYCFGR as usize] = phycfgr::RST
            | phycfgr::OPMD
            | phycfgr::OPMDC_ALL_AUTONEG
            | phycfgr::DPX_FULL
            | phycfgr::SPD_100M
            | phycfgr::LNK_UP;
        for n in 0..8 {
            s.set_sock_u16(n, sock_reg::TX_FSR, 2048);
            s.sock_regs[n][sock_reg::RXBUF_SIZE as usize] = 2;
            s.sock_regs[n][sock_reg::TXBUF_SIZE as usize] = 2;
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
        self.write_rx_ring(0, wr, &hdr);
        self.write_rx_ring(0, wr.wrapping_add(2), frame);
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
        self.write_rx_ring(sock, wr, &hdr);
        self.write_rx_ring(sock, wr.wrapping_add(8), payload);
        self.set_sock_u16(sock, sock_reg::RX_WR, wr.wrapping_add(total));
        let rsr = self
            .get_sock_u16(sock, sock_reg::RX_RSR)
            .wrapping_add(total);
        self.set_sock_u16(sock, sock_reg::RX_RSR, rsr);
    }

    fn write_rx_ring(&mut self, sock: usize, ptr: u16, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let idx = (ptr.wrapping_add(i as u16) as usize) % self.rx_buf[sock].len();
            self.rx_buf[sock][idx] = b;
        }
    }

    fn read_rx_ring(&self, sock: usize, ptr: u16, out: &mut [u8]) {
        for (i, slot) in out.iter_mut().enumerate() {
            let idx = (ptr.wrapping_add(i as u16) as usize) % self.rx_buf[sock].len();
            *slot = self.rx_buf[sock][idx];
        }
    }

    fn write_tx_ring(&mut self, sock: usize, ptr: u16, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let idx = (ptr.wrapping_add(i as u16) as usize) % self.tx_buf[sock].len();
            self.tx_buf[sock][idx] = b;
        }
    }

    fn handle_socket_cmd(&mut self, n: usize, cmd: u8) {
        match cmd {
            sn_cr::OPEN => {
                let proto = self.sock_regs[n][sock_reg::MR as usize] & 0x0F;
                self.sock_regs[n][sock_reg::SR as usize] = match proto {
                    sn_mr::PROTO_UDP => sn_sr::UDP,
                    sn_mr::PROTO_MACRAW if n == 0 => sn_sr::MACRAW,
                    _ => sn_sr::CLOSED,
                };
            }
            sn_cr::CLOSE => {
                self.sock_regs[n][sock_reg::SR as usize] = sn_sr::CLOSED;
            }
            sn_cr::SEND => {
                let rd = self.get_sock_u16(n, sock_reg::TX_RD);
                let wr = self.get_sock_u16(n, sock_reg::TX_WR);
                self.last_tx_len[n] = wr.wrapping_sub(rd) as usize;
                self.set_sock_u16(n, sock_reg::TX_RD, wr);
            }
            sn_cr::RECV => {
                let rd = self.get_sock_u16(n, sock_reg::RX_RD);
                let wr = self.get_sock_u16(n, sock_reg::RX_WR);
                self.set_sock_u16(n, sock_reg::RX_RSR, wr.wrapping_sub(rd));
            }
            _ => {}
        }
        // Hardware clears Sn_CR once command is accepted.
        self.sock_regs[n][sock_reg::CR as usize] = 0;
    }
}

impl SpiErrorType for FakeW5500Spi {
    type Error = ErrorKind;
}

impl SpiDevice for FakeW5500Spi {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        if operations.len() != 2 {
            return Err(ErrorKind::InvalidInput);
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
                            if off == reg::MR as usize && (b & mr::RST) != 0 {
                                self.reset_polls_remaining = 2;
                            }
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
                                        self.handle_socket_cmd(sock, b);
                                    }
                                }
                            }
                        }
                        2 => self.write_tx_ring(sock, addr, data),
                        _ => return Err(ErrorKind::InvalidInput),
                    }
                }
                Ok(())
            }
            (Operation::Read(buf), false) => {
                if bsb == 0 {
                    for (i, slot) in buf.iter_mut().enumerate() {
                        let off = addr as usize + i;
                        if off == reg::MR as usize
                            && (self.common[off] & mr::RST) != 0
                            && !self.stuck_reset
                        {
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
                        3 => self.read_rx_ring(sock, addr, buf),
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
fn probes_version_resets_and_configures_network_and_snapshot() {
    let mut bad_spi = FakeW5500Spi::new();
    bad_spi.common[reg::VERSIONR as usize] = 0xFF;
    let mut bad = W5500::new(bad_spi);
    let mut delay = MockDelay::new();
    let net_cfg = NetworkConfig {
        mac: MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]),
        ip: Ipv4Addr::new(10, 42, 7, 1),
        subnet: Ipv4Addr::new(255, 255, 255, 0),
        gateway: Ipv4Addr::new(10, 42, 7, 254),
    };
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    assert_eq!(bad.init(&net_cfg, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);

    let mut rst = TestPin::default();
    W5500::<FakeW5500Spi>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 52_000_000);

    let mut dev = W5500::new(FakeW5500Spi::new());
    let mut init_delay = MockDelay::new();
    assert_eq!(dev.init(&net_cfg, &mut init_delay), Ok(CHIP_VERSION));
    assert_eq!(init_delay.total_ns, 6_000_000);
    assert_eq!(dev.read_network_config(), Ok(net_cfg));

    let phy = dev.read_phy_status().unwrap();
    assert!(phy.link_up);
    assert_eq!(phy.speed_mbps, 100);
    assert!(phy.full_duplex);

    let snap = dev.to_net_link_snapshot("eth0").unwrap();
    assert_eq!(snap.id, "eth0");
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, Some(net_cfg.mac.octets()));
    assert_eq!(snap.ipv4, Some(net_cfg.ip));
    assert_eq!(snap.prefix_len, 24);

    let mut reg_map: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg_map
        .register(DeviceDescriptor::new(
            "eth0",
            DeviceClass::NetworkPhy,
            "w5500",
        ))
        .unwrap();
    snap.sync_to_registry(&mut reg_map).unwrap();
    let entry = reg_map.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

    // Stuck MR.RST times out cleanly.
    let mut stuck_spi = FakeW5500Spi::new();
    stuck_spi.stuck_reset = true;
    let mut stuck = W5500::new(stuck_spi);
    let mut to_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut to_delay), Err(Status::TIMED_OUT));
    assert_eq!(to_delay.total_ns, 200_000_000);

    // Link-down PHYCFGR decoding.
    let down = PhyStatus::decode(phycfgr::RST | phycfgr::SPD_100M | phycfgr::DPX_FULL);
    assert!(!down.link_up);
    assert_eq!(down.speed_mbps, 0);
    assert!(!down.full_duplex);
}

#[test]
fn macraw_and_udp_ring_buffers_and_error_handling() {
    let mut dev = W5500::new(FakeW5500Spi::new());
    assert_eq!(
        dev.set_socket_buffer_sizes(Socket::S0, 3, 2),
        Err(Status::INVALID_ARGUMENT)
    );
    dev.set_socket_buffer_sizes(Socket::S0, 16, 16).unwrap();

    // Open MACRAW on Socket 0 and send/receive raw Ethernet frames with ring wraparound.
    dev.open_macraw(MacrawConfig {
        mac_filter: true,
        block_broadcast: false,
        block_multicast: false,
        block_ipv6: true,
    })
    .unwrap();
    assert_eq!(dev.macraw_recv(&mut [0u8; 64]), Ok(None));

    // Position RX pointer near end of 2048-byte ring to verify wrapping!
    dev.spi_mut().set_sock_u16(0, sock_reg::RX_RD, 2040);
    dev.spi_mut().set_sock_u16(0, sock_reg::RX_WR, 2040);
    let rx_frame = [0xAAu8; 32];
    dev.spi_mut().enqueue_macraw_rx(&rx_frame);

    // Undersized buffer fails closed without advancing S0_RX_RD.
    assert_eq!(
        dev.macraw_recv(&mut [0u8; 16]),
        Err(Status::BUFFER_TOO_SMALL)
    );
    let mut rx_out = [0u8; 64];
    assert_eq!(dev.macraw_recv(&mut rx_out), Ok(Some(32)));
    assert_eq!(&rx_out[..32], &rx_frame);
    assert_eq!(dev.macraw_recv(&mut rx_out), Ok(None));

    // MACRAW TX
    assert_eq!(dev.macraw_send(&[]), Err(Status::INVALID_ARGUMENT));
    let tx_frame = [0x55u8; 42];
    dev.macraw_send(&tx_frame).unwrap();
    assert_eq!(dev.spi().last_tx_len[0], 42);

    // Hardware UDP on Socket 1
    assert_eq!(dev.open_udp(Socket::S1, 0), Err(Status::INVALID_ARGUMENT));
    dev.open_udp(Socket::S1, 5800).unwrap();
    dev.spi_mut()
        .enqueue_udp_rx(1, Ipv4Addr::new(10, 42, 7, 2), 41234, b"ping-udp");
    let mut udp_out = [0u8; 32];
    let info = dev.udp_recv(Socket::S1, &mut udp_out).unwrap().unwrap();
    assert_eq!(
        info,
        UdpDatagramInfo {
            src_ip: Ipv4Addr::new(10, 42, 7, 2),
            src_port: 41234,
            len: 8,
        }
    );
    assert_eq!(&udp_out[..8], b"ping-udp");

    dev.udp_send(Socket::S1, Ipv4Addr::new(10, 42, 7, 2), 41234, b"pong")
        .unwrap();
    assert_eq!(dev.spi().last_tx_len[1], 4);

    dev.close_socket(Socket::S1).unwrap();
    assert_eq!(dev.spi().sock_regs[1][sock_reg::SR as usize], sn_sr::CLOSED);

    // SPI bus error propagation (embedded-hal spi::ErrorKind::Other -> Status::IO)
    dev.spi_mut().fail_next = Some(ErrorKind::Timeout);
    assert_eq!(dev.read_phy_status(), Err(Status::IO));
}

#[test]
fn steady_state_macraw_udp_and_phy_poll_allocate_nothing() {
    let mut dev = W5500::new(FakeW5500Spi::new());
    let net_cfg = NetworkConfig {
        mac: MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]),
        ip: Ipv4Addr::new(10, 42, 9, 1),
        subnet: Ipv4Addr::new(255, 255, 255, 0),
        gateway: Ipv4Addr::new(10, 42, 9, 254),
    };
    dev.set_network_config(&net_cfg).unwrap();
    dev.open_macraw(MacrawConfig::default()).unwrap();
    dev.open_udp(Socket::S1, 5800).unwrap();

    let tx = [0x11u8; 42];
    let mut rx = [0u8; 64];
    dev.spi_mut().enqueue_macraw_rx(&tx);
    dev.spi_mut()
        .enqueue_udp_rx(1, Ipv4Addr::new(10, 42, 9, 2), 9000, b"hello");

    let ((), allocs) = allocations(|| {
        let snap = dev.to_net_link_snapshot("eth0").unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(dev.macraw_recv(&mut rx), Ok(Some(42)));
        dev.macraw_send(&tx).unwrap();
        let u = dev.udp_recv(Socket::S1, &mut rx).unwrap().unwrap();
        assert_eq!(u.len, 5);
        dev.udp_send(Socket::S1, u.src_ip, u.src_port, b"world")
            .unwrap();
    });
    assert_eq!(allocs, 0);
}
