use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_contract_net_link::{
    DEFAULT_HOSTNAME_PREFIX, DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE, DHCPV4_MIN_REPLY_LEN,
    Dhcpv4MessageType, Dhcpv4OfferConfig, Dhcpv4ReplyInfo, Ipv4Addr, Ipv4Config, LinkState,
    LinkTransport, MacAddr, NetLink, NetLinkSnapshot, Result, Status, UsbNcmIdentity,
    handle_dhcpv4_request,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

struct MockLink {
    snapshot: NetLinkSnapshot,
}

impl MockLink {
    const fn new(id: &'static str, transport: LinkTransport) -> Self {
        Self {
            snapshot: NetLinkSnapshot::new(id, transport),
        }
    }
}

impl NetLink for MockLink {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        Ok(self.snapshot)
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        let valid = config.validate()?;
        self.snapshot.config = valid;
        if let Ipv4Config::Static {
            addr,
            prefix_len,
            gateway,
            ..
        } = valid
        {
            self.snapshot.ipv4 = Some(addr);
            self.snapshot.prefix_len = prefix_len;
            self.snapshot.gateway = gateway;
        }
        Ok(())
    }
}

#[test]
fn steady_state_net_link_operations_allocate_nothing() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut link = MockLink::new("eth0", LinkTransport::EthernetRmii);

    let (res, allocs) = allocations(|| -> Result<()> {
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )?;

        let mask = Ipv4Addr::netmask_from_prefix(24)?;
        if mask != Ipv4Addr::new(255, 255, 255, 0) {
            return Err(Status::INVALID_ARGUMENT);
        }

        link.set_ipv4_config(Ipv4Config::Static {
            addr: Ipv4Addr::new(192, 168, 50, 10),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 50, 1)),
        })?;

        link.snapshot.state = LinkState::Negotiating;
        link.snapshot.sync_to_registry(&mut reg)?;

        link.snapshot.state = LinkState::Up;
        link.snapshot.mac = Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        link.snapshot.speed_mbps = 100;
        link.snapshot.full_duplex = true;
        link.snapshot.counters.record_tx(1514);
        link.snapshot.counters.record_rx(64);
        link.snapshot.counters.record_tx_error();
        link.snapshot.counters.record_rx_error();

        let snap = link.link_snapshot()?;
        snap.sync_to_registry(&mut reg)?;
        Ok(())
    });

    res.unwrap();
    assert_eq!(
        allocs, 0,
        "net-link steady-state paths must allocate nothing"
    );

    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(2));
}

#[test]
fn steady_state_usb_ncm_identity_allocates_nothing() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut mac_buf = [0u8; 17];
    let mut host_buf = [0u8; 32];

    let (res, allocs) = allocations(|| -> Result<(usize, usize)> {
        reg.register(
            DeviceDescriptor::new("usb0", DeviceClass::NetworkPhy, "usb-ncm").with_bus_label("usb"),
        )?;

        let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
        let mac_len = MacAddr::format_hex(id.device_mac, &mut mac_buf).len();
        let host_len = id
            .format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut host_buf)?
            .len();

        let snap = id.to_snapshot("usb0", LinkState::Up);
        snap.sync_to_registry(&mut reg)?;
        Ok((mac_len, host_len))
    });

    let (mac_len, host_len) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "USB CDC-NCM identity steady-state paths must allocate nothing"
    );

    assert_eq!(
        core::str::from_utf8(&mac_buf[..mac_len]).unwrap(),
        "12:22:33:0a:bc:de"
    );
    assert_eq!(
        core::str::from_utf8(&host_buf[..host_len]).unwrap(),
        "node-0abcde"
    );

    let entry = reg.get("usb0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(0));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(0));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));
}

#[test]
fn steady_state_dhcpv4_responder_allocates_nothing() {
    let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
    let s = id.device_ip.octets();
    let h = id.host_ip.octets();

    let mut discover_req = [0u8; DHCPV4_MIN_REPLY_LEN];
    discover_req[0] = 1;
    discover_req[1] = 1;
    discover_req[2] = 6;
    discover_req[4..8].copy_from_slice(&0xAABB_CCDDu32.to_be_bytes());
    discover_req[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    discover_req[28..34].copy_from_slice(&id.host_mac.octets());
    discover_req[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let discover_opts = [53u8, 1, 1, 255];
    let discover_len = DHCPV4_HEADER_LEN + discover_opts.len();
    discover_req[DHCPV4_HEADER_LEN..discover_len].copy_from_slice(&discover_opts);

    let mut request_req = [0u8; DHCPV4_MIN_REPLY_LEN];
    request_req[0] = 1;
    request_req[1] = 1;
    request_req[2] = 6;
    request_req[4..8].copy_from_slice(&0xAABB_CCDEu32.to_be_bytes());
    request_req[10..12].copy_from_slice(&0x0000u16.to_be_bytes());
    request_req[28..34].copy_from_slice(&id.host_mac.octets());
    request_req[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let request_opts = [
        53u8, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
    ];
    let request_len = DHCPV4_HEADER_LEN + request_opts.len();
    request_req[DHCPV4_HEADER_LEN..request_len].copy_from_slice(&request_opts);

    let mut offer_buf = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut ack_buf = [0u8; DHCPV4_MIN_REPLY_LEN];

    let (res, allocs) = allocations(|| -> Result<(Dhcpv4ReplyInfo, Dhcpv4ReplyInfo)> {
        let cfg = Dhcpv4OfferConfig::from_usb_ncm(&id);
        let offer = handle_dhcpv4_request(&cfg, &discover_req[..discover_len], &mut offer_buf)?;
        let ack = handle_dhcpv4_request(&cfg, &request_req[..request_len], &mut ack_buf)?;
        Ok((offer, ack))
    });

    let (offer, ack) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "DHCPv4 responder steady-state paths must allocate nothing"
    );

    assert_eq!(offer.request_type, Dhcpv4MessageType::Discover);
    assert_eq!(offer.reply_type, Dhcpv4MessageType::Offer);
    assert_eq!(offer.xid, 0xAABB_CCDD);
    assert_eq!(offer.client_mac, id.host_mac);
    assert!(offer.broadcast);
    assert_eq!(offer.reply_len, DHCPV4_MIN_REPLY_LEN);
    assert_eq!(offer_buf[16..20], h);
    assert_eq!(offer_buf[20..24], s);
    assert_eq!(offer_buf[240..243], [53, 1, 2]);

    assert_eq!(ack.request_type, Dhcpv4MessageType::Request);
    assert_eq!(ack.reply_type, Dhcpv4MessageType::Ack);
    assert_eq!(ack.xid, 0xAABB_CCDE);
    assert_eq!(ack.client_mac, id.host_mac);
    assert!(!ack.broadcast);
    assert_eq!(ack.reply_len, DHCPV4_MIN_REPLY_LEN);
    assert_eq!(ack_buf[16..20], h);
    assert_eq!(ack_buf[20..24], s);
    assert_eq!(ack_buf[240..243], [53, 1, 5]);
}
