//! Generic, board-agnostic WIZnet W5500 hardwired TCP/IP & 10/100 Mbps SPI Ethernet MAC+PHY
//! controller driver over [`lemnos_hal::spi::SpiDevice`] and
//! [`lemnos_hal::asynch::spi::SpiDevice`].
//!
//! Status: `untested on board`.
//!
//! The driver speaks W5500 Variable Data Length Mode (VDM) 3-byte SPI frames
//! (`[addr_hi, addr_lo, control] + data`) with zero heap allocations, zero floating-point
//! arithmetic, and `#![forbid(unsafe_code)]`. Chip-select ownership belongs to the [`SpiDevice`]
//! implementation; hardware reset and interrupt GPIO pins belong to the board crate.
//!
//! Register addresses (`MR`, `GAR`, `SUBR`, `SHAR`, `SIPR`, `PHYCFGR`, `VERSIONR = 0x04`, and
//! per-socket `Sn_MR`, `Sn_CR`, `Sn_IR`, `Sn_SR`, `Sn_PORT`, `Sn_DIPR`, `Sn_DPORT`,
//! `Sn_RXBUF_SIZE`, `Sn_TXBUF_SIZE`, `Sn_TX_FSR`, `Sn_TX_WR`, `Sn_RX_RSR`, `Sn_RX_RD`), block
//! select bits (`BSB`), double-read pointer stabilization (`Sn_TX_FSR`/`Sn_RX_RSR`), and MACRAW /
//! UDP ring-buffer framing follow the WIZnet W5500 datasheet v1.0.9.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::spi::{Error as SpiError, Operation, SpiDevice};

pub use lemnos_contract_net_link::{
    Ipv4Addr, Ipv4Config, LinkState, LinkTransport, MacAddr, NetLinkSnapshot,
};
pub use lemnos_core::{Result, Status};

/// Expected `VERSIONR` (`0x0039`) chip identifier for WIZnet W5500 (`0x04`).
pub const CHIP_VERSION: u8 = 0x04;

/// Number of hardware sockets on W5500 (`0..=7`).
pub const SOCKET_COUNT: u8 = 8;

/// Hardware reset pulse and post-reset settle times (milliseconds, W5500 datasheet).
const HARD_RESET_LOW_MS: u32 = 2;
const HARD_RESET_POST_MS: u32 = 50;

/// Software reset poll step and maximum wait (200 ms max).
const SOFT_RESET_POLL_MS: u32 = 2;
const SOFT_RESET_MAX_POLLS: u32 = 100;

/// Maximum polls waiting for `Sn_CR` self-clear.
const CMD_MAX_POLLS: u32 = 1_000;

/// Maximum retries for stabilizing double-read `Sn_TX_FSR` / `Sn_RX_RSR` counters.
const SIZE_READ_MAX_RETRIES: u32 = 8;

/// SPI control-byte write bit (`RWB = 1`).
const CTRL_WRITE: u8 = 0x04;
/// Common register block select bits (`BSB = 0x00`).
const BSB_COMMON: u8 = 0x00;

/// W5500 Common Register Block (`BSB = 0x00`) 16-bit offsets.
pub mod reg {
    /// Mode Register (`0x0000`).
    pub const MR: u16 = 0x0000;
    /// Gateway IPv4 Address (`0x0001..=0x0004`, 4 bytes).
    pub const GAR: u16 = 0x0001;
    /// Subnet Mask (`0x0005..=0x0008`, 4 bytes).
    pub const SUBR: u16 = 0x0005;
    /// Source Hardware MAC Address (`0x0009..=0x000E`, 6 bytes).
    pub const SHAR: u16 = 0x0009;
    /// Source IPv4 Address (`0x000F..=0x0012`, 4 bytes).
    pub const SIPR: u16 = 0x000F;
    /// PHY Configuration and Status Register (`0x002E`).
    pub const PHYCFGR: u16 = 0x002E;
    /// Chip Version Register (`0x0039`, always `0x04`).
    pub const VERSIONR: u16 = 0x0039;
}

/// Bit definitions for Common Mode Register `MR` (`0x0000`).
pub mod mr {
    /// Bit 7: Software Reset (`1` triggers reset; self-clears to `0`).
    pub const RST: u8 = 1 << 7;
    /// Bit 5: Wake-on-LAN.
    pub const WOL: u8 = 1 << 5;
    /// Bit 4: Ping Block (`1` disables hardware ICMP echo reply).
    pub const PB: u8 = 1 << 4;
    /// Bit 1: Force ARP before every packet transmission.
    pub const FARP: u8 = 1 << 1;
}

/// Bit definitions for `PHYCFGR` (`0x002E`).
pub mod phycfgr {
    /// Bit 7: PHY Reset (`0` = reset, `1` = normal operation).
    pub const RST: u8 = 1 << 7;
    /// Bit 6: Operation Mode Configuration select (`1` = `OPMDC`, `0` = HW pins).
    pub const OPMD: u8 = 1 << 6;
    /// Bits `[5:3]`: `OPMDC` = `111` (all-capable auto-negotiation).
    pub const OPMDC_ALL_AUTONEG: u8 = 0x38;
    /// Bits `[5:3]`: `OPMDC` = `110` (power-down).
    pub const OPMDC_POWER_DOWN: u8 = 0x30;
    /// Bit 2 (RO): Duplex status (`1` = full duplex, `0` = half duplex).
    pub const DPX_FULL: u8 = 1 << 2;
    /// Bit 1 (RO): Speed status (`1` = 100 Mbps, `0` = 10 Mbps).
    pub const SPD_100M: u8 = 1 << 1;
    /// Bit 0 (RO): Link status (`1` = link up, `0` = link down).
    pub const LNK_UP: u8 = 1 << 0;
}

/// W5500 Socket `n` Register Block 16-bit offsets.
pub mod sock_reg {
    /// Socket `n` Mode Register (`0x0000`).
    pub const MR: u16 = 0x0000;
    /// Socket `n` Command Register (`0x0001`).
    pub const CR: u16 = 0x0001;
    /// Socket `n` Interrupt Register (`0x0002`).
    pub const IR: u16 = 0x0002;
    /// Socket `n` Status Register (`0x0003`).
    pub const SR: u16 = 0x0003;
    /// Socket `n` Source Port (`0x0004..=0x0005`, big-endian `u16`).
    pub const PORT: u16 = 0x0004;
    /// Socket `n` Destination IPv4 Address (`0x000C..=0x000F`, 4 bytes).
    pub const DIPR: u16 = 0x000C;
    /// Socket `n` Destination Port (`0x0010..=0x0011`, big-endian `u16`).
    pub const DPORT: u16 = 0x0010;
    /// Socket `n` RX Buffer Size in KiB (`0x001E`: `0, 1, 2, 4, 8, 16`).
    pub const RXBUF_SIZE: u16 = 0x001E;
    /// Socket `n` TX Buffer Size in KiB (`0x001F`: `0, 1, 2, 4, 8, 16`).
    pub const TXBUF_SIZE: u16 = 0x001F;
    /// Socket `n` TX Free Size (`0x0020..=0x0021`, big-endian `u16`).
    pub const TX_FSR: u16 = 0x0020;
    /// Socket `n` TX Read Pointer (`0x0022..=0x0023`, big-endian `u16`).
    pub const TX_RD: u16 = 0x0022;
    /// Socket `n` TX Write Pointer (`0x0024..=0x0025`, big-endian `u16`).
    pub const TX_WR: u16 = 0x0024;
    /// Socket `n` RX Received Size (`0x0026..=0x0027`, big-endian `u16`).
    pub const RX_RSR: u16 = 0x0026;
    /// Socket `n` RX Read Pointer (`0x0028..=0x0029`, big-endian `u16`).
    pub const RX_RD: u16 = 0x0028;
    /// Socket `n` RX Write Pointer (`0x002A..=0x002B`, big-endian `u16`).
    pub const RX_WR: u16 = 0x002A;
}

/// Bit and protocol definitions for `Sn_MR` (`0x0000`).
pub mod sn_mr {
    /// Closed protocol mode (`0x00`).
    pub const PROTO_CLOSED: u8 = 0x00;
    /// TCP protocol mode (`0x01`).
    pub const PROTO_TCP: u8 = 0x01;
    /// UDP protocol mode (`0x02`).
    pub const PROTO_UDP: u8 = 0x02;
    /// MACRAW protocol mode (`0x04`, Socket 0 only).
    pub const PROTO_MACRAW: u8 = 0x04;
    /// Bit 7: MAC Filter Enable (MACRAW) / Multicast enable (UDP).
    pub const MFEN: u8 = 1 << 7;
    /// Bit 6: Broadcast Blocking.
    pub const BCASTB: u8 = 1 << 6;
    /// Bit 5: Multicast Blocking (MACRAW).
    pub const MMB: u8 = 1 << 5;
    /// Bit 4: IPv6 Blocking (MACRAW).
    pub const MIP6B: u8 = 1 << 4;
}

/// Command codes for `Sn_CR` (`0x0001`).
pub mod sn_cr {
    /// Open socket.
    pub const OPEN: u8 = 0x01;
    /// Close socket.
    pub const CLOSE: u8 = 0x10;
    /// Transmit data queued up to `Sn_TX_WR`.
    pub const SEND: u8 = 0x20;
    /// Transmit UDP data using `Sn_DHAR` without ARP.
    pub const SEND_MAC: u8 = 0x21;
    /// Acknowledge received data consumed up to `Sn_RX_RD`.
    pub const RECV: u8 = 0x40;
}

/// Interrupt flags for `Sn_IR` (`0x0002`).
pub mod sn_ir {
    /// Transmit completed (`SEND_OK`).
    pub const SEND_OK: u8 = 1 << 4;
    /// ARP/TCP timeout (`TIMEOUT`).
    pub const TIMEOUT: u8 = 1 << 3;
    /// Data received (`RECV`).
    pub const RECV: u8 = 1 << 2;
}

/// Status codes for `Sn_SR` (`0x0003`).
pub mod sn_sr {
    /// Socket closed (`0x00`).
    pub const CLOSED: u8 = 0x00;
    /// Socket open in UDP mode (`0x22`).
    pub const UDP: u8 = 0x22;
    /// Socket 0 open in MACRAW mode (`0x42`).
    pub const MACRAW: u8 = 0x42;
}

/// Hardware socket index (`0..=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Socket {
    /// Socket 0 (the only socket supporting `MACRAW` mode).
    S0 = 0,
    /// Socket 1.
    S1 = 1,
    /// Socket 2.
    S2 = 2,
    /// Socket 3.
    S3 = 3,
    /// Socket 4.
    S4 = 4,
    /// Socket 5.
    S5 = 5,
    /// Socket 6.
    S6 = 6,
    /// Socket 7.
    S7 = 7,
}

impl Socket {
    /// Converts a raw socket index (`0..=7`) into a [`Socket`].
    pub const fn from_u8(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::S0),
            1 => Some(Self::S1),
            2 => Some(Self::S2),
            3 => Some(Self::S3),
            4 => Some(Self::S4),
            5 => Some(Self::S5),
            6 => Some(Self::S6),
            7 => Some(Self::S7),
            _ => None,
        }
    }

    const fn reg_bsb(self) -> u8 {
        ((self as u8) << 2) | 0x01
    }

    const fn tx_bsb(self) -> u8 {
        ((self as u8) << 2) | 0x02
    }

    const fn rx_bsb(self) -> u8 {
        ((self as u8) << 2) | 0x03
    }
}

/// Decoded W5500 `PHYCFGR` (`0x002E`) link, speed, and duplex state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyStatus {
    /// Raw 8-bit `PHYCFGR` value.
    pub raw: u8,
    /// `true` when `PHYCFGR.LNK` (`bit 0`) is high.
    pub link_up: bool,
    /// Link speed in megabits per second (`100` or `10`, `0` when down).
    pub speed_mbps: u16,
    /// `true` when full duplex (`PHYCFGR.DPX`, `bit 2`).
    pub full_duplex: bool,
}

impl PhyStatus {
    /// Decodes a raw `PHYCFGR` (`0x002E`) byte.
    pub const fn decode(raw: u8) -> Self {
        let link_up = (raw & phycfgr::LNK_UP) != 0;
        let speed_mbps = if !link_up {
            0
        } else if (raw & phycfgr::SPD_100M) != 0 {
            100
        } else {
            10
        };
        let full_duplex = link_up && (raw & phycfgr::DPX_FULL) != 0;
        Self {
            raw,
            link_up,
            speed_mbps,
            full_duplex,
        }
    }

    /// Exports this PHY status as a [`NetLinkSnapshot`].
    pub const fn to_snapshot(
        self,
        id: &'static str,
        mac: Option<MacAddr>,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> NetLinkSnapshot {
        let mut snap = NetLinkSnapshot::new(id, LinkTransport::EthernetRmii);
        snap.state = if self.link_up {
            LinkState::Up
        } else {
            LinkState::Down
        };
        snap.mac = match mac {
            Some(m) => Some(m.octets()),
            None => None,
        };
        snap.speed_mbps = self.speed_mbps;
        snap.full_duplex = self.full_duplex;
        snap.ipv4 = ipv4;
        snap.prefix_len = prefix_len;
        snap
    }
}

/// Static network address tuple programmed into W5500 `SHAR`, `SIPR`, `SUBR`, and `GAR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetworkConfig {
    /// Source hardware MAC address (`SHAR`).
    pub mac: MacAddr,
    /// Source IPv4 address (`SIPR`).
    pub ip: Ipv4Addr,
    /// IPv4 subnet mask (`SUBR`).
    pub subnet: Ipv4Addr,
    /// Default gateway IPv4 address (`GAR`).
    pub gateway: Ipv4Addr,
}

/// Socket 0 MACRAW mode filter flags (`S0_MR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MacrawConfig {
    /// Enable hardware MAC address filtering (`MFEN`, bit 7).
    pub mac_filter: bool,
    /// Block broadcast Ethernet frames (`BCASTB`, bit 6).
    pub block_broadcast: bool,
    /// Block multicast Ethernet frames (`MMB`, bit 5).
    pub block_multicast: bool,
    /// Block IPv6 frames (`MIP6B`, bit 4).
    pub block_ipv6: bool,
}

impl MacrawConfig {
    /// Encodes `S0_MR` with `PROTO_MACRAW` (`0x04`) and filter bits.
    pub const fn to_mr(self) -> u8 {
        let mut mr = sn_mr::PROTO_MACRAW;
        if self.mac_filter {
            mr |= sn_mr::MFEN;
        }
        if self.block_broadcast {
            mr |= sn_mr::BCASTB;
        }
        if self.block_multicast {
            mr |= sn_mr::MMB;
        }
        if self.block_ipv6 {
            mr |= sn_mr::MIP6B;
        }
        mr
    }
}

/// Metadata returned when receiving a datagram from a W5500 UDP socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UdpDatagramInfo {
    /// Remote peer IPv4 address from the 8-byte W5500 UDP RX header.
    pub src_ip: Ipv4Addr,
    /// Remote peer UDP source port.
    pub src_port: u16,
    /// Payload length in bytes written into the caller buffer.
    pub len: usize,
}

/// Generic WIZnet W5500 SPI Ethernet MAC+PHY controller driver over any [`SpiDevice`].
#[derive(Debug)]
pub struct W5500<S> {
    spi: S,
    cached_mac: Option<MacAddr>,
    cached_ip: Option<Ipv4Addr>,
    cached_prefix_len: u8,
}

impl<S> W5500<S> {
    /// Creates a new W5500 driver over `spi` without touching hardware yet.
    pub const fn new(spi: S) -> Self {
        Self {
            spi,
            cached_mac: None,
            cached_ip: None,
            cached_prefix_len: 0,
        }
    }

    /// Borrows the underlying SPI device.
    pub fn spi(&self) -> &S {
        &self.spi
    }

    /// Mutably borrows the underlying SPI device.
    pub fn spi_mut(&mut self) -> &mut S {
        &mut self.spi
    }

    /// Consumes the driver and returns the underlying SPI device.
    pub fn release(self) -> S {
        self.spi
    }

    /// Pulses the active-low W5500 `RSTn` pin (`low 2 ms -> high 50 ms`).
    pub fn hard_reset<RST: OutputPin, D: DelayNs>(rst: &mut RST, delay: &mut D) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS);
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_POST_MS);
        Ok(())
    }

    /// Async twin of [`hard_reset`](Self::hard_reset).
    #[cfg(feature = "async")]
    pub async fn hard_reset_async<RST: OutputPin, D: lemnos_hal::asynch::delay::DelayNs>(
        rst: &mut RST,
        delay: &mut D,
    ) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS).await;
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_POST_MS).await;
        Ok(())
    }
}

impl<S: SpiDevice> W5500<S> {
    /// Reads `VERSIONR` (`0x0039`).
    pub fn chip_version(&mut self) -> Result<u8> {
        self.read_u8(BSB_COMMON, reg::VERSIONR)
    }

    /// Non-destructively verifies [`CHIP_VERSION`] (`0x04`), returning `NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u8> {
        let ver = self.chip_version()?;
        if ver != CHIP_VERSION {
            return Err(Status::NO_DEVICE);
        }
        Ok(ver)
    }

    /// Issues a software reset (`MR.RST = 1`) and polls until `MR.RST` self-clears.
    ///
    /// Returns `TIMED_OUT` if `MR.RST` remains high after 200 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_u8(BSB_COMMON, reg::MR, mr::RST)?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS);
            if self.read_u8(BSB_COMMON, reg::MR)? & mr::RST == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Probes the chip, runs [`soft_reset`](Self::soft_reset), and programs `SHAR`/`SIPR`/`SUBR`/
    /// `GAR` from `config`.
    pub fn init<D: DelayNs>(&mut self, config: &NetworkConfig, delay: &mut D) -> Result<u8> {
        let ver = self.probe()?;
        self.soft_reset(delay)?;
        self.set_network_config(config)?;
        Ok(ver)
    }

    /// Programs `SHAR`, `SIPR`, `SUBR`, and `GAR` in the Common Register Block.
    pub fn set_network_config(&mut self, config: &NetworkConfig) -> Result<()> {
        self.write_block(BSB_COMMON, reg::GAR, &config.gateway.octets())?;
        self.write_block(BSB_COMMON, reg::SUBR, &config.subnet.octets())?;
        self.write_block(BSB_COMMON, reg::SHAR, &config.mac.octets())?;
        self.write_block(BSB_COMMON, reg::SIPR, &config.ip.octets())?;
        self.cached_mac = Some(config.mac);
        self.cached_ip = Some(config.ip);
        self.cached_prefix_len = mask_to_prefix_len(config.subnet);
        Ok(())
    }

    /// Reads back `SHAR`, `SIPR`, `SUBR`, and `GAR` from the Common Register Block.
    pub fn read_network_config(&mut self) -> Result<NetworkConfig> {
        let mut gar = [0u8; 4];
        let mut subr = [0u8; 4];
        let mut shar = [0u8; 6];
        let mut sipr = [0u8; 4];
        self.read_block(BSB_COMMON, reg::GAR, &mut gar)?;
        self.read_block(BSB_COMMON, reg::SUBR, &mut subr)?;
        self.read_block(BSB_COMMON, reg::SHAR, &mut shar)?;
        self.read_block(BSB_COMMON, reg::SIPR, &mut sipr)?;
        Ok(NetworkConfig {
            mac: MacAddr::new(shar),
            ip: Ipv4Addr(sipr),
            subnet: Ipv4Addr(subr),
            gateway: Ipv4Addr(gar),
        })
    }

    /// Reads and decodes `PHYCFGR` (`0x002E`).
    pub fn read_phy_status(&mut self) -> Result<PhyStatus> {
        let raw = self.read_u8(BSB_COMMON, reg::PHYCFGR)?;
        Ok(PhyStatus::decode(raw))
    }

    /// Polls `PHYCFGR` and exports a [`NetLinkSnapshot`].
    pub fn to_net_link_snapshot(&mut self, id: &'static str) -> Result<NetLinkSnapshot> {
        let phy = self.read_phy_status()?;
        Ok(phy.to_snapshot(id, self.cached_mac, self.cached_ip, self.cached_prefix_len))
    }

    /// Configures RX and TX buffer sizes in KiB for `socket` (`0, 1, 2, 4, 8, or 16`).
    pub fn set_socket_buffer_sizes(
        &mut self,
        socket: Socket,
        rx_kib: u8,
        tx_kib: u8,
    ) -> Result<()> {
        if !is_valid_buf_kib(rx_kib) || !is_valid_buf_kib(tx_kib) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bsb = socket.reg_bsb();
        self.write_u8(bsb, sock_reg::RXBUF_SIZE, rx_kib)?;
        self.write_u8(bsb, sock_reg::TXBUF_SIZE, tx_kib)
    }

    /// Opens Socket 0 in `MACRAW` mode for raw Layer-2 Ethernet II frame TX/RX.
    pub fn open_macraw(&mut self, config: MacrawConfig) -> Result<()> {
        let bsb = Socket::S0.reg_bsb();
        self.write_u8(bsb, sock_reg::MR, config.to_mr())?;
        self.exec_socket_cmd(Socket::S0, sn_cr::OPEN)?;
        let sr = self.read_u8(bsb, sock_reg::SR)?;
        if sr != sn_sr::MACRAW {
            return Err(Status::FAILED_PRECONDITION);
        }
        Ok(())
    }

    /// Opens `socket` in hardware UDP mode bound to `local_port`.
    pub fn open_udp(&mut self, socket: Socket, local_port: u16) -> Result<()> {
        if local_port == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bsb = socket.reg_bsb();
        self.write_u8(bsb, sock_reg::MR, sn_mr::PROTO_UDP)?;
        self.write_u16(bsb, sock_reg::PORT, local_port)?;
        self.exec_socket_cmd(socket, sn_cr::OPEN)?;
        let sr = self.read_u8(bsb, sock_reg::SR)?;
        if sr != sn_sr::UDP {
            return Err(Status::FAILED_PRECONDITION);
        }
        Ok(())
    }

    /// Closes `socket` (`Sn_CR = CLOSE`).
    pub fn close_socket(&mut self, socket: Socket) -> Result<()> {
        self.exec_socket_cmd(socket, sn_cr::CLOSE)
    }

    /// Stabilized double-read of `Sn_TX_FSR` (free TX ring-buffer bytes).
    pub fn socket_tx_free_size(&mut self, socket: Socket) -> Result<u16> {
        self.read_u16_stable(socket.reg_bsb(), sock_reg::TX_FSR)
    }

    /// Stabilized double-read of `Sn_RX_RSR` (received RX ring-buffer bytes).
    pub fn socket_rx_received_size(&mut self, socket: Socket) -> Result<u16> {
        self.read_u16_stable(socket.reg_bsb(), sock_reg::RX_RSR)
    }

    /// Transmits one raw Ethernet II frame via Socket 0 `MACRAW` TX ring buffer.
    ///
    /// Returns `INVALID_ARGUMENT` if `frame` is empty or exceeds `u16::MAX`, or `BUSY` if TX
    /// buffer free space is smaller than `frame.len()`.
    pub fn macraw_send(&mut self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() > u16::MAX as usize {
            return Err(Status::INVALID_ARGUMENT);
        }
        let free = self.socket_tx_free_size(Socket::S0)? as usize;
        if free < frame.len() {
            return Err(Status::BUSY);
        }
        let reg_bsb = Socket::S0.reg_bsb();
        let tx_wr = self.read_u16(reg_bsb, sock_reg::TX_WR)?;
        self.write_block(Socket::S0.tx_bsb(), tx_wr, frame)?;
        let next_wr = tx_wr.wrapping_add(frame.len() as u16);
        self.write_u16(reg_bsb, sock_reg::TX_WR, next_wr)?;
        self.exec_socket_cmd(Socket::S0, sn_cr::SEND)
    }

    /// Receives one raw Ethernet II frame from Socket 0 `MACRAW` RX ring buffer into `out`.
    ///
    /// Returns `Ok(None)` when no frame is queued, `Ok(Some(len))` when a frame of `len` bytes
    /// was read into `out[..len]`, `Err(Status::BUFFER_TOO_SMALL)` if `out` cannot hold the
    /// frame (leaving `S0_RX_RD` untouched), or `Err(Status::IO)` if the 2-byte W5500 header is
    /// corrupt.
    pub fn macraw_recv(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        let rx_rsr = self.socket_rx_received_size(Socket::S0)? as usize;
        if rx_rsr < 2 {
            return Ok(None);
        }
        let reg_bsb = Socket::S0.reg_bsb();
        let rx_rd = self.read_u16(reg_bsb, sock_reg::RX_RD)?;
        let mut hdr = [0u8; 2];
        self.read_block(Socket::S0.rx_bsb(), rx_rd, &mut hdr)?;
        let pkt_len = u16::from_be_bytes(hdr) as usize;
        if pkt_len < 2 || pkt_len > rx_rsr {
            return Err(Status::IO);
        }
        let frame_len = pkt_len - 2;
        if out.len() < frame_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if frame_len > 0 {
            self.read_block(
                Socket::S0.rx_bsb(),
                rx_rd.wrapping_add(2),
                &mut out[..frame_len],
            )?;
        }
        let next_rd = rx_rd.wrapping_add(pkt_len as u16);
        self.write_u16(reg_bsb, sock_reg::RX_RD, next_rd)?;
        self.exec_socket_cmd(Socket::S0, sn_cr::RECV)?;
        Ok(Some(frame_len))
    }

    /// Transmits one UDP datagram on `socket` to `(dst_ip, dst_port)`.
    pub fn udp_send(
        &mut self,
        socket: Socket,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> Result<()> {
        if dst_port == 0 || payload.len() > u16::MAX as usize {
            return Err(Status::INVALID_ARGUMENT);
        }
        let free = self.socket_tx_free_size(socket)? as usize;
        if free < payload.len() {
            return Err(Status::BUSY);
        }
        let reg_bsb = socket.reg_bsb();
        self.write_block(reg_bsb, sock_reg::DIPR, &dst_ip.octets())?;
        self.write_u16(reg_bsb, sock_reg::DPORT, dst_port)?;
        let tx_wr = self.read_u16(reg_bsb, sock_reg::TX_WR)?;
        if !payload.is_empty() {
            self.write_block(socket.tx_bsb(), tx_wr, payload)?;
            let next_wr = tx_wr.wrapping_add(payload.len() as u16);
            self.write_u16(reg_bsb, sock_reg::TX_WR, next_wr)?;
        }
        self.exec_socket_cmd(socket, sn_cr::SEND)
    }

    /// Receives one UDP datagram from `socket` RX ring buffer into `out`.
    pub fn udp_recv(&mut self, socket: Socket, out: &mut [u8]) -> Result<Option<UdpDatagramInfo>> {
        let rx_rsr = self.socket_rx_received_size(socket)? as usize;
        if rx_rsr < 8 {
            return Ok(None);
        }
        let reg_bsb = socket.reg_bsb();
        let rx_rd = self.read_u16(reg_bsb, sock_reg::RX_RD)?;
        let mut hdr = [0u8; 8];
        self.read_block(socket.rx_bsb(), rx_rd, &mut hdr)?;
        let src_ip = Ipv4Addr::new(hdr[0], hdr[1], hdr[2], hdr[3]);
        let src_port = u16::from_be_bytes([hdr[4], hdr[5]]);
        let data_len = u16::from_be_bytes([hdr[6], hdr[7]]) as usize;
        let total = 8usize.checked_add(data_len).ok_or(Status::IO)?;
        if total > rx_rsr {
            return Err(Status::IO);
        }
        if out.len() < data_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if data_len > 0 {
            self.read_block(socket.rx_bsb(), rx_rd.wrapping_add(8), &mut out[..data_len])?;
        }
        let next_rd = rx_rd.wrapping_add(total as u16);
        self.write_u16(reg_bsb, sock_reg::RX_RD, next_rd)?;
        self.exec_socket_cmd(socket, sn_cr::RECV)?;
        Ok(Some(UdpDatagramInfo {
            src_ip,
            src_port,
            len: data_len,
        }))
    }

    /// Reads one byte from `(bsb, addr)`.
    pub fn read_u8(&mut self, bsb: u8, addr: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.read_block(bsb, addr, &mut buf)?;
        Ok(buf[0])
    }

    /// Writes one byte to `(bsb, addr)`.
    pub fn write_u8(&mut self, bsb: u8, addr: u16, value: u8) -> Result<()> {
        self.write_block(bsb, addr, &[value])
    }

    /// Reads a big-endian `u16` from `(bsb, addr)`.
    pub fn read_u16(&mut self, bsb: u8, addr: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_block(bsb, addr, &mut buf)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Writes a big-endian `u16` to `(bsb, addr)`.
    pub fn write_u16(&mut self, bsb: u8, addr: u16, value: u16) -> Result<()> {
        self.write_block(bsb, addr, &value.to_be_bytes())
    }

    /// Reads a byte slice from W5500 block `bsb` starting at 16-bit offset `addr` (VDM).
    pub fn read_block(&mut self, bsb: u8, addr: u16, out: &mut [u8]) -> Result<()> {
        let hdr = vdm_header(bsb, addr, false);
        let mut ops = [Operation::Write(&hdr), Operation::Read(out)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    /// Writes a byte slice to W5500 block `bsb` starting at 16-bit offset `addr` (VDM).
    pub fn write_block(&mut self, bsb: u8, addr: u16, data: &[u8]) -> Result<()> {
        let hdr = vdm_header(bsb, addr, true);
        let mut ops = [Operation::Write(&hdr), Operation::Write(data)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn exec_socket_cmd(&mut self, socket: Socket, cmd: u8) -> Result<()> {
        let bsb = socket.reg_bsb();
        self.write_u8(bsb, sock_reg::CR, cmd)?;
        for _ in 0..CMD_MAX_POLLS {
            if self.read_u8(bsb, sock_reg::CR)? == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    fn read_u16_stable(&mut self, bsb: u8, addr: u16) -> Result<u16> {
        let mut prev = self.read_u16(bsb, addr)?;
        for _ in 0..SIZE_READ_MAX_RETRIES {
            let cur = self.read_u16(bsb, addr)?;
            if cur == prev {
                return Ok(cur);
            }
            prev = cur;
        }
        Ok(prev)
    }
}

#[cfg(feature = "async")]
impl<S: lemnos_hal::asynch::spi::SpiDevice> W5500<S> {
    /// Async twin of [`chip_version`](Self::chip_version).
    pub async fn chip_version_async(&mut self) -> Result<u8> {
        self.read_u8_async(BSB_COMMON, reg::VERSIONR).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let ver = self.chip_version_async().await?;
        if ver != CHIP_VERSION {
            return Err(Status::NO_DEVICE);
        }
        Ok(ver)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_u8_async(BSB_COMMON, reg::MR, mr::RST).await?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS).await;
            if self.read_u8_async(BSB_COMMON, reg::MR).await? & mr::RST == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &NetworkConfig,
        delay: &mut D,
    ) -> Result<u8> {
        let ver = self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.set_network_config_async(config).await?;
        Ok(ver)
    }

    /// Async twin of [`set_network_config`](Self::set_network_config).
    pub async fn set_network_config_async(&mut self, config: &NetworkConfig) -> Result<()> {
        self.write_block_async(BSB_COMMON, reg::GAR, &config.gateway.octets())
            .await?;
        self.write_block_async(BSB_COMMON, reg::SUBR, &config.subnet.octets())
            .await?;
        self.write_block_async(BSB_COMMON, reg::SHAR, &config.mac.octets())
            .await?;
        self.write_block_async(BSB_COMMON, reg::SIPR, &config.ip.octets())
            .await?;
        self.cached_mac = Some(config.mac);
        self.cached_ip = Some(config.ip);
        self.cached_prefix_len = mask_to_prefix_len(config.subnet);
        Ok(())
    }

    /// Async twin of [`read_network_config`](Self::read_network_config).
    pub async fn read_network_config_async(&mut self) -> Result<NetworkConfig> {
        let mut gar = [0u8; 4];
        let mut subr = [0u8; 4];
        let mut shar = [0u8; 6];
        let mut sipr = [0u8; 4];
        self.read_block_async(BSB_COMMON, reg::GAR, &mut gar)
            .await?;
        self.read_block_async(BSB_COMMON, reg::SUBR, &mut subr)
            .await?;
        self.read_block_async(BSB_COMMON, reg::SHAR, &mut shar)
            .await?;
        self.read_block_async(BSB_COMMON, reg::SIPR, &mut sipr)
            .await?;
        Ok(NetworkConfig {
            mac: MacAddr::new(shar),
            ip: Ipv4Addr(sipr),
            subnet: Ipv4Addr(subr),
            gateway: Ipv4Addr(gar),
        })
    }

    /// Async twin of [`read_phy_status`](Self::read_phy_status).
    pub async fn read_phy_status_async(&mut self) -> Result<PhyStatus> {
        let raw = self.read_u8_async(BSB_COMMON, reg::PHYCFGR).await?;
        Ok(PhyStatus::decode(raw))
    }

    /// Async twin of [`to_net_link_snapshot`](Self::to_net_link_snapshot).
    pub async fn to_net_link_snapshot_async(
        &mut self,
        id: &'static str,
    ) -> Result<NetLinkSnapshot> {
        let phy = self.read_phy_status_async().await?;
        Ok(phy.to_snapshot(id, self.cached_mac, self.cached_ip, self.cached_prefix_len))
    }

    /// Async twin of [`set_socket_buffer_sizes`](Self::set_socket_buffer_sizes).
    pub async fn set_socket_buffer_sizes_async(
        &mut self,
        socket: Socket,
        rx_kib: u8,
        tx_kib: u8,
    ) -> Result<()> {
        if !is_valid_buf_kib(rx_kib) || !is_valid_buf_kib(tx_kib) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bsb = socket.reg_bsb();
        self.write_u8_async(bsb, sock_reg::RXBUF_SIZE, rx_kib)
            .await?;
        self.write_u8_async(bsb, sock_reg::TXBUF_SIZE, tx_kib).await
    }

    /// Async twin of [`open_macraw`](Self::open_macraw).
    pub async fn open_macraw_async(&mut self, config: MacrawConfig) -> Result<()> {
        let bsb = Socket::S0.reg_bsb();
        self.write_u8_async(bsb, sock_reg::MR, config.to_mr())
            .await?;
        self.exec_socket_cmd_async(Socket::S0, sn_cr::OPEN).await?;
        let sr = self.read_u8_async(bsb, sock_reg::SR).await?;
        if sr != sn_sr::MACRAW {
            return Err(Status::FAILED_PRECONDITION);
        }
        Ok(())
    }

    /// Async twin of [`open_udp`](Self::open_udp).
    pub async fn open_udp_async(&mut self, socket: Socket, local_port: u16) -> Result<()> {
        if local_port == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bsb = socket.reg_bsb();
        self.write_u8_async(bsb, sock_reg::MR, sn_mr::PROTO_UDP)
            .await?;
        self.write_u16_async(bsb, sock_reg::PORT, local_port)
            .await?;
        self.exec_socket_cmd_async(socket, sn_cr::OPEN).await?;
        let sr = self.read_u8_async(bsb, sock_reg::SR).await?;
        if sr != sn_sr::UDP {
            return Err(Status::FAILED_PRECONDITION);
        }
        Ok(())
    }

    /// Async twin of [`close_socket`](Self::close_socket).
    pub async fn close_socket_async(&mut self, socket: Socket) -> Result<()> {
        self.exec_socket_cmd_async(socket, sn_cr::CLOSE).await
    }

    /// Async twin of [`socket_tx_free_size`](Self::socket_tx_free_size).
    pub async fn socket_tx_free_size_async(&mut self, socket: Socket) -> Result<u16> {
        self.read_u16_stable_async(socket.reg_bsb(), sock_reg::TX_FSR)
            .await
    }

    /// Async twin of [`socket_rx_received_size`](Self::socket_rx_received_size).
    pub async fn socket_rx_received_size_async(&mut self, socket: Socket) -> Result<u16> {
        self.read_u16_stable_async(socket.reg_bsb(), sock_reg::RX_RSR)
            .await
    }

    /// Async twin of [`macraw_send`](Self::macraw_send).
    pub async fn macraw_send_async(&mut self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() > u16::MAX as usize {
            return Err(Status::INVALID_ARGUMENT);
        }
        let free = self.socket_tx_free_size_async(Socket::S0).await? as usize;
        if free < frame.len() {
            return Err(Status::BUSY);
        }
        let reg_bsb = Socket::S0.reg_bsb();
        let tx_wr = self.read_u16_async(reg_bsb, sock_reg::TX_WR).await?;
        self.write_block_async(Socket::S0.tx_bsb(), tx_wr, frame)
            .await?;
        let next_wr = tx_wr.wrapping_add(frame.len() as u16);
        self.write_u16_async(reg_bsb, sock_reg::TX_WR, next_wr)
            .await?;
        self.exec_socket_cmd_async(Socket::S0, sn_cr::SEND).await
    }

    /// Async twin of [`macraw_recv`](Self::macraw_recv).
    pub async fn macraw_recv_async(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        let rx_rsr = self.socket_rx_received_size_async(Socket::S0).await? as usize;
        if rx_rsr < 2 {
            return Ok(None);
        }
        let reg_bsb = Socket::S0.reg_bsb();
        let rx_rd = self.read_u16_async(reg_bsb, sock_reg::RX_RD).await?;
        let mut hdr = [0u8; 2];
        self.read_block_async(Socket::S0.rx_bsb(), rx_rd, &mut hdr)
            .await?;
        let pkt_len = u16::from_be_bytes(hdr) as usize;
        if pkt_len < 2 || pkt_len > rx_rsr {
            return Err(Status::IO);
        }
        let frame_len = pkt_len - 2;
        if out.len() < frame_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if frame_len > 0 {
            self.read_block_async(
                Socket::S0.rx_bsb(),
                rx_rd.wrapping_add(2),
                &mut out[..frame_len],
            )
            .await?;
        }
        let next_rd = rx_rd.wrapping_add(pkt_len as u16);
        self.write_u16_async(reg_bsb, sock_reg::RX_RD, next_rd)
            .await?;
        self.exec_socket_cmd_async(Socket::S0, sn_cr::RECV).await?;
        Ok(Some(frame_len))
    }

    /// Async twin of [`udp_send`](Self::udp_send).
    pub async fn udp_send_async(
        &mut self,
        socket: Socket,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> Result<()> {
        if dst_port == 0 || payload.len() > u16::MAX as usize {
            return Err(Status::INVALID_ARGUMENT);
        }
        let free = self.socket_tx_free_size_async(socket).await? as usize;
        if free < payload.len() {
            return Err(Status::BUSY);
        }
        let reg_bsb = socket.reg_bsb();
        self.write_block_async(reg_bsb, sock_reg::DIPR, &dst_ip.octets())
            .await?;
        self.write_u16_async(reg_bsb, sock_reg::DPORT, dst_port)
            .await?;
        let tx_wr = self.read_u16_async(reg_bsb, sock_reg::TX_WR).await?;
        if !payload.is_empty() {
            self.write_block_async(socket.tx_bsb(), tx_wr, payload)
                .await?;
            let next_wr = tx_wr.wrapping_add(payload.len() as u16);
            self.write_u16_async(reg_bsb, sock_reg::TX_WR, next_wr)
                .await?;
        }
        self.exec_socket_cmd_async(socket, sn_cr::SEND).await
    }

    /// Async twin of [`udp_recv`](Self::udp_recv).
    pub async fn udp_recv_async(
        &mut self,
        socket: Socket,
        out: &mut [u8],
    ) -> Result<Option<UdpDatagramInfo>> {
        let rx_rsr = self.socket_rx_received_size_async(socket).await? as usize;
        if rx_rsr < 8 {
            return Ok(None);
        }
        let reg_bsb = socket.reg_bsb();
        let rx_rd = self.read_u16_async(reg_bsb, sock_reg::RX_RD).await?;
        let mut hdr = [0u8; 8];
        self.read_block_async(socket.rx_bsb(), rx_rd, &mut hdr)
            .await?;
        let src_ip = Ipv4Addr::new(hdr[0], hdr[1], hdr[2], hdr[3]);
        let src_port = u16::from_be_bytes([hdr[4], hdr[5]]);
        let data_len = u16::from_be_bytes([hdr[6], hdr[7]]) as usize;
        let total = 8usize.checked_add(data_len).ok_or(Status::IO)?;
        if total > rx_rsr {
            return Err(Status::IO);
        }
        if out.len() < data_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if data_len > 0 {
            self.read_block_async(socket.rx_bsb(), rx_rd.wrapping_add(8), &mut out[..data_len])
                .await?;
        }
        let next_rd = rx_rd.wrapping_add(total as u16);
        self.write_u16_async(reg_bsb, sock_reg::RX_RD, next_rd)
            .await?;
        self.exec_socket_cmd_async(socket, sn_cr::RECV).await?;
        Ok(Some(UdpDatagramInfo {
            src_ip,
            src_port,
            len: data_len,
        }))
    }

    /// Async twin of [`read_u8`](Self::read_u8).
    pub async fn read_u8_async(&mut self, bsb: u8, addr: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.read_block_async(bsb, addr, &mut buf).await?;
        Ok(buf[0])
    }

    /// Async twin of [`write_u8`](Self::write_u8).
    pub async fn write_u8_async(&mut self, bsb: u8, addr: u16, value: u8) -> Result<()> {
        self.write_block_async(bsb, addr, &[value]).await
    }

    /// Async twin of [`read_u16`](Self::read_u16).
    pub async fn read_u16_async(&mut self, bsb: u8, addr: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_block_async(bsb, addr, &mut buf).await?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Async twin of [`write_u16`](Self::write_u16).
    pub async fn write_u16_async(&mut self, bsb: u8, addr: u16, value: u16) -> Result<()> {
        self.write_block_async(bsb, addr, &value.to_be_bytes())
            .await
    }

    /// Async twin of [`read_block`](Self::read_block).
    pub async fn read_block_async(&mut self, bsb: u8, addr: u16, out: &mut [u8]) -> Result<()> {
        let hdr = vdm_header(bsb, addr, false);
        let mut ops = [Operation::Write(&hdr), Operation::Read(out)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    /// Async twin of [`write_block`](Self::write_block).
    pub async fn write_block_async(&mut self, bsb: u8, addr: u16, data: &[u8]) -> Result<()> {
        let hdr = vdm_header(bsb, addr, true);
        let mut ops = [Operation::Write(&hdr), Operation::Write(data)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn exec_socket_cmd_async(&mut self, socket: Socket, cmd: u8) -> Result<()> {
        let bsb = socket.reg_bsb();
        self.write_u8_async(bsb, sock_reg::CR, cmd).await?;
        for _ in 0..CMD_MAX_POLLS {
            if self.read_u8_async(bsb, sock_reg::CR).await? == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    async fn read_u16_stable_async(&mut self, bsb: u8, addr: u16) -> Result<u16> {
        let mut prev = self.read_u16_async(bsb, addr).await?;
        for _ in 0..SIZE_READ_MAX_RETRIES {
            let cur = self.read_u16_async(bsb, addr).await?;
            if cur == prev {
                return Ok(cur);
            }
            prev = cur;
        }
        Ok(prev)
    }
}

const fn vdm_header(bsb: u8, addr: u16, write: bool) -> [u8; 3] {
    let [hi, lo] = addr.to_be_bytes();
    let ctrl = (bsb << 3) | if write { CTRL_WRITE } else { 0 };
    [hi, lo, ctrl]
}

const fn is_valid_buf_kib(kib: u8) -> bool {
    matches!(kib, 0 | 1 | 2 | 4 | 8 | 16)
}

const fn mask_to_prefix_len(mask: Ipv4Addr) -> u8 {
    let v = mask.to_u32();
    let ones = v.leading_ones() as u8;
    // Check contiguous mask; if non-contiguous, report 0.
    let expected = if ones == 0 {
        0
    } else {
        u32::MAX << (32 - ones)
    };
    if v == expected { ones } else { 0 }
}

fn spi_status<E: SpiError>(err: E) -> Status {
    status_of(ErrorKind::from_spi(err.kind()))
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
