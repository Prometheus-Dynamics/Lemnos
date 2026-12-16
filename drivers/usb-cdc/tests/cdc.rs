//! The composite device against the hal's USB function double: the test plays the host.

use lemnos_contract_net_link::{
    DHCPV4_MAGIC_COOKIE, EthernetFrames, Ipv4Addr, Ipv4Config, LinkState, LinkTransport, MacAddr,
    NetLink, ResponderAction, UdpFrameParams, UsbNcmAutoLink, build_eth_ipv4_udp,
    parse_eth_ipv4_udp,
};
use lemnos_core::Status;
use lemnos_driver_usb_cdc::descriptors::{self, Identity};
use lemnos_driver_usb_cdc::ntb::{self, Datagrams, Malformed};
use lemnos_driver_usb_cdc::{
    ACM_IN, ACM_OUT, Cdc, Config, LineCoding, MAX_DESCRIPTORS, NCM_IN, NCM_NOTIFY, NCM_OUT,
};
use lemnos_hal::blocks::{ControlSetup, UsbFunctionEvent};
use lemnos_hal::mock::{ControlAnswer, MockUsbFunction};
use lemnos_hal::usb_descriptors::{UsbDescriptors, endpoints};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const HOST_MAC: [u8; 6] = [0x02, 0x42, 0x0a, 0x2a, 0x07, 0x02];
const DEVICE_MAC: [u8; 6] = [0x02, 0x42, 0x0a, 0x2a, 0x07, 0x01];

fn identity() -> Identity {
    Identity {
        vendor_id: 0x1209,
        product_id: 0x0001,
        release: 0x0100,
        manufacturer: "Lemnos",
        product: "Test node",
        serial: "0001",
        host_mac: HOST_MAC,
        max_power_ma: 500,
    }
}

fn config(high_speed: bool) -> Config {
    Config {
        identity: identity(),
        high_speed,
        link_id: "usb0",
        device_mac: DEVICE_MAC,
    }
}

fn setup(request_type: u8, request: u8, value: u16, index: u16) -> ControlSetup {
    ControlSetup {
        request_type,
        request,
        value,
        index,
    }
}

/// A started device the host has configured, at full or high speed.
fn configured(high_speed: bool) -> (MockUsbFunction, Cdc<MockUsbFunction>) {
    let host = MockUsbFunction::new();
    let mut cdc: Cdc<MockUsbFunction> = Cdc::new(host.clone(), config(high_speed));
    cdc.start().unwrap();
    host.event(UsbFunctionEvent::Configured);
    cdc.poll().unwrap();
    assert!(cdc.configured());
    (host, cdc)
}

/// The same with the network link's data interface selected.
fn linked(high_speed: bool) -> (MockUsbFunction, Cdc<MockUsbFunction>) {
    let (host, mut cdc) = configured(high_speed);
    host.request(setup(0x01, 11, 1, 3), 0, &[]);
    cdc.poll().unwrap();
    assert!(cdc.link_up());
    (host, cdc)
}

fn answer(host: &MockUsbFunction, request: u8) -> ControlAnswer {
    host.answers()
        .into_iter()
        .rev()
        .find(|(s, _)| s.request == request)
        .map(|(_, a)| a)
        .expect("answered")
}

fn received(host: &MockUsbFunction, endpoint: u8) -> Vec<Vec<u8>> {
    host.host_received()
        .into_iter()
        .filter(|(e, _)| *e == endpoint)
        .map(|(_, data)| data)
        .collect()
}

#[test]
fn the_descriptor_set_passes_the_hal_check_at_both_speeds() {
    for high in [false, true] {
        let mut out = [0u8; MAX_DESCRIPTORS];
        let len = descriptors::write(&identity(), high, &mut out).unwrap();
        let set = UsbDescriptors::parse(&out[..len]).unwrap();
        assert_eq!(set.high_speed().is_some(), high);
        assert_eq!(set.configuration().interfaces, 4);
        let at_speed = if high {
            set.high_speed().unwrap()
        } else {
            set.full_speed()
        };
        let addresses: Vec<(u8, u16)> = endpoints(at_speed)
            .map(|e| (e.address, e.max_packet))
            .collect();
        let bulk = if high { 512 } else { 64 };
        assert_eq!(
            addresses,
            [
                (0x81, 16),
                (0x02, bulk),
                (0x82, bulk),
                (0x83, 16),
                (0x04, bulk),
                (0x84, bulk)
            ]
        );
        // The MAC string the NCM function names is string 4.
        let mac: String = char::decode_utf16(set.text(4).unwrap())
            .map(Result::unwrap)
            .collect();
        assert_eq!(mac, "02420A2A0702");
        assert_eq!(
            set.identity().class,
            0xef,
            "a composite device of associations"
        );
    }
    let mut small = [0u8; 64];
    assert_eq!(
        descriptors::write(&identity(), true, &mut small),
        Err(Status::INVALID_ARGUMENT)
    );
    let mut long = identity();
    long.product = "";
    let mut out = [0u8; MAX_DESCRIPTORS];
    assert_eq!(
        descriptors::write(&long, false, &mut out),
        Err(Status::INVALID_ARGUMENT)
    );
}

#[test]
fn the_serial_port_takes_line_coding_and_dtr_and_moves_bytes() {
    let (host, mut cdc) = configured(false);
    assert!(!cdc.serial_open());
    assert_eq!(cdc.line_coding(), LineCoding::DEFAULT);
    let coding = [0x00, 0x10, 0x0e, 0x00, 0, 0, 8]; // 921600 8N1
    host.request(setup(0x21, 0x20, 0, 0), 7, &coding);
    host.request(setup(0x21, 0x22, 3, 0), 0, &[]);
    host.request(setup(0xa1, 0x21, 0, 0), 7, &[]);
    cdc.poll().unwrap();
    assert_eq!(cdc.line_coding().baud, 921_600);
    assert!(cdc.serial_open());
    assert!(cdc.serial_rts());
    assert_eq!(answer(&host, 0x21), ControlAnswer::In(coding.to_vec()));

    assert_eq!(cdc.serial_write(b"hello"), Ok(5));
    assert_eq!(received(&host, ACM_IN), [b"hello".to_vec()]);
    host.host_sends(ACM_OUT, b"ping");
    let mut into = [0u8; 64];
    assert_eq!(cdc.serial_read(&mut into), Ok(4));
    assert_eq!(&into[..4], b"ping");
    assert_eq!(cdc.serial_read(&mut into), Ok(0));

    // A write that fills whole packets is ended with a zero-length packet at the next poll.
    assert_eq!(cdc.serial_write(&[0x55; 64]), Ok(64));
    cdc.poll().unwrap();
    let sent = received(&host, ACM_IN);
    assert_eq!(sent.last().unwrap(), &Vec::<u8>::new());

    host.event(UsbFunctionEvent::Deconfigured);
    cdc.poll().unwrap();
    assert!(!cdc.serial_open());
    assert_eq!(cdc.serial_write(b"x"), Err(Status::NO_DEVICE));
}

#[test]
fn the_network_link_answers_the_hosts_ncm_requests() {
    let (host, mut cdc) = configured(true);
    host.request(setup(0xa1, 0x80, 0, 2), 28, &[]);
    cdc.poll().unwrap();
    let ControlAnswer::In(parameters) = answer(&host, 0x80) else {
        panic!("a data stage");
    };
    assert_eq!(parameters.len(), 28);
    assert_eq!(&parameters[0..4], &[28, 0, 1, 0], "28 bytes, NTB16 only");
    assert_eq!(
        u32::from_le_bytes(parameters[4..8].try_into().unwrap()),
        2048
    );
    assert_eq!(
        u32::from_le_bytes(parameters[16..20].try_into().unwrap()),
        2048
    );

    // The host lowers the largest block it takes.
    host.request(setup(0x21, 0x86, 0, 2), 4, &512u32.to_le_bytes());
    host.request(setup(0xa1, 0x85, 0, 2), 4, &[]);
    host.request(setup(0x21, 0x84, 1, 2), 0, &[]); // NTB32: refused
    host.request(setup(0x21, 0x43, 0x0c, 2), 0, &[]); // packet filter
    host.request(setup(0x81, 10, 0, 3), 1, &[]);
    cdc.poll().unwrap();
    assert_eq!(
        answer(&host, 0x85),
        ControlAnswer::In(512u32.to_le_bytes().to_vec())
    );
    assert_eq!(answer(&host, 0x84), ControlAnswer::Stalled);
    assert_eq!(answer(&host, 0x43), ControlAnswer::Out);
    assert_eq!(answer(&host, 10), ControlAnswer::In(vec![0]));

    // Selecting the data interface brings the link up and tells the host its speed, then that
    // it is connected.
    host.request(setup(0x01, 11, 1, 3), 0, &[]);
    cdc.poll().unwrap();
    assert!(cdc.link_up());
    assert!(!host.is_halted(NCM_IN));
    let notes = received(&host, NCM_NOTIFY);
    assert_eq!(notes.len(), 2);
    assert_eq!(&notes[0][..8], &[0xa1, 0x2a, 0, 0, 2, 0, 8, 0]);
    assert_eq!(
        u32::from_le_bytes(notes[0][8..12].try_into().unwrap()),
        480_000_000
    );
    assert_eq!(notes[1], [0xa1, 0x00, 1, 0, 2, 0, 0, 0]);
    // SET_INTERFACE starts the link over: the lowered block size is forgotten.
    let frame = [0x11u8; 1000];
    assert_eq!(cdc.send_frame(&frame), Ok(()));

    let snapshot = cdc.link_snapshot().unwrap();
    assert_eq!(snapshot.transport, LinkTransport::UsbCdcNcm);
    assert_eq!(snapshot.state, LinkState::Up);
    assert_eq!(snapshot.speed_mbps, 480);
    assert_eq!(snapshot.mac, Some(DEVICE_MAC));
    assert_eq!(snapshot.counters.tx_frames, 1);

    host.request(setup(0x01, 11, 0, 3), 0, &[]);
    cdc.poll().unwrap();
    assert!(!cdc.link_up());
    assert_eq!(
        received(&host, NCM_NOTIFY).last().unwrap(),
        &[0xa1, 0, 0, 0, 2, 0, 0, 0]
    );
    assert_eq!(cdc.send_frame(&frame), Err(Status::NO_DEVICE));
    assert_eq!(cdc.link_snapshot().unwrap().state, LinkState::Down);
}

#[test]
fn a_frame_too_large_for_the_hosts_block_size_is_refused() {
    let (host, mut cdc) = linked(false);
    host.request(setup(0x21, 0x86, 0, 2), 4, &512u32.to_le_bytes());
    cdc.poll().unwrap();
    assert_eq!(cdc.send_frame(&[0u8; 600]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cdc.send_frame(&[0u8; 400]), Ok(()));
    assert_eq!(cdc.send_frame(&[0u8; 13]), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn a_block_from_the_host_gives_each_datagram_and_bad_ones_are_counted() {
    let (host, mut cdc) = linked(true);
    // Two datagrams in one block, the second table chained from the first.
    let a: Vec<u8> = (0..60).collect();
    let b: Vec<u8> = (100..200).collect();
    let mut block = vec![0u8; 12];
    block.extend_from_slice(&ntb::NDP16_SIGNATURE.to_le_bytes());
    block.extend_from_slice(&16u16.to_le_bytes());
    block.extend_from_slice(&28u16.to_le_bytes()); // next table at 28
    block.extend_from_slice(&44u16.to_le_bytes());
    block.extend_from_slice(&(a.len() as u16).to_le_bytes());
    block.extend_from_slice(&[0, 0, 0, 0]);
    block.extend_from_slice(&ntb::NDP16_SIGNATURE.to_le_bytes());
    block.extend_from_slice(&16u16.to_le_bytes());
    block.extend_from_slice(&0u16.to_le_bytes());
    block.extend_from_slice(&(44 + a.len() as u16).to_le_bytes());
    block.extend_from_slice(&(b.len() as u16).to_le_bytes());
    block.extend_from_slice(&[0, 0, 0, 0]);
    block.extend_from_slice(&a);
    block.extend_from_slice(&b);
    let len = block.len() as u16;
    block[0..4].copy_from_slice(&ntb::NTH16_SIGNATURE.to_le_bytes());
    block[4..6].copy_from_slice(&12u16.to_le_bytes());
    block[8..10].copy_from_slice(&len.to_le_bytes());
    block[10..12].copy_from_slice(&12u16.to_le_bytes());
    // The host sends it in two pieces, as two packets of one transfer.
    host.host_sends(NCM_OUT, &block[..64]);
    host.host_sends(NCM_OUT, &block[64..]);

    let mut out = [0u8; 1514];
    assert_eq!(cdc.receive_frame(&mut out), Ok(Some(60)));
    assert_eq!(&out[..60], &a[..]);
    assert_eq!(cdc.receive_frame(&mut out), Ok(Some(100)));
    assert_eq!(&out[..100], &b[..]);
    assert_eq!(cdc.receive_frame(&mut out), Ok(None));

    // A datagram reaching past the block, then a block with the wrong signature: both dropped
    // and counted, and the link goes on.
    let mut bad = block.clone();
    bad[20..22].copy_from_slice(&5000u16.to_le_bytes()); // the first datagram at 5000
    host.host_sends(NCM_OUT, &bad);
    let mut wrong = block.clone();
    wrong[0] = b'X';
    host.host_sends(NCM_OUT, &wrong);
    host.host_sends(NCM_OUT, &block);
    assert_eq!(cdc.receive_frame(&mut out), Ok(Some(60)));
    let errors = cdc.link_snapshot().unwrap().counters.rx_errors;
    assert_eq!(errors, 2);
}

#[test]
fn the_ntb_walk_refuses_what_lies_outside_the_block() {
    let frame = [0xabu8; 100];
    let mut block = [0u8; 256];
    let len = ntb::write(&frame, 7, &mut block).unwrap();
    assert_ne!(len % 64, 0);
    let mut walk = Datagrams::new(&block[..len]);
    assert_eq!(walk.next(&block[..len]), Some((ntb::DATAGRAM_OFFSET, 100)));
    assert_eq!(walk.next(&block[..len]), None);
    assert_eq!(walk.malformed(), None);

    // Exactly 64 bytes would need a zero-length packet: a byte of padding is added instead.
    let len = ntb::write(&[0u8; 36], 0, &mut block).unwrap();
    assert_eq!(len, 65);

    let mut looped = block;
    let len = ntb::write(&frame, 7, &mut looped).unwrap();
    looped[18..20].copy_from_slice(&12u16.to_le_bytes()); // the table names itself as next
    let mut walk = Datagrams::new(&looped[..len]);
    while walk.next(&looped[..len]).is_some() {}
    assert_eq!(walk.malformed(), Some(Malformed::Bounds));

    let mut short = block;
    let len = ntb::write(&frame, 7, &mut short).unwrap();
    short[10..12].copy_from_slice(&(len as u16).to_le_bytes()); // table past the end
    let mut walk = Datagrams::new(&short[..len]);
    assert_eq!(walk.next(&short[..len]), None);
    assert_eq!(walk.malformed(), Some(Malformed::Bounds));

    assert_eq!(ntb::block_len(&block[..4]), Ok(None));
    assert_eq!(ntb::block_len(&[0u8; 12]), Err(Malformed::Signature));
}

#[test]
fn framing_allocates_nothing() {
    let frame = [0x42u8; 1500];
    let mut block = [0u8; 2048];
    let ((), count) = allocations(|| {
        for sequence in 0..16 {
            let len = ntb::write(&frame, sequence, &mut block).unwrap();
            let mut walk = Datagrams::new(&block[..len]);
            while walk.next(&block[..len]).is_some() {}
        }
    });
    assert_eq!(count, 0);
}

/// A DHCPDISCOVER from the host's MAC, as an Ethernet frame.
fn discover(xid: u32) -> Vec<u8> {
    let mut bootp = vec![0u8; 300];
    bootp[0] = 1; // BOOTREQUEST
    bootp[1] = 1;
    bootp[2] = 6;
    bootp[4..8].copy_from_slice(&xid.to_be_bytes());
    bootp[10] = 0x80; // broadcast
    bootp[28..34].copy_from_slice(&HOST_MAC);
    bootp[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    bootp[240..243].copy_from_slice(&[53, 1, 1]); // DHCPDISCOVER
    bootp[243] = 255;
    let params = UdpFrameParams {
        src_mac: MacAddr(HOST_MAC),
        dst_mac: MacAddr([0xff; 6]),
        src_ip: Ipv4Addr::new(0, 0, 0, 0),
        dst_ip: Ipv4Addr::new(255, 255, 255, 255),
        src_port: 68,
        dst_port: 67,
        ttl: 64,
        identification: 1,
    };
    let mut frame = vec![0u8; 400];
    let len = build_eth_ipv4_udp(&params, &bootp, &mut frame).unwrap();
    frame.truncate(len);
    frame
}

#[test]
fn a_host_that_plugs_in_is_offered_an_address_over_the_link() {
    let (host, mut cdc) = linked(true);
    let mut auto = UsbNcmAutoLink::from_efuse_mac([0x10, 0x22, 0x33, 0x0a, 0xbc, 0xde]);
    let identity = auto.identity();
    auto.set_link_up_at(cdc.link_up(), 0);

    let mut block = [0u8; 2048];
    let len = ntb::write(&discover(0x1234_5678), 0, &mut block).unwrap();
    host.host_sends(NCM_OUT, &block[..len]);

    let mut frame = [0u8; 1514];
    let mut reply = [0u8; 1514];
    let n = cdc
        .receive_frame(&mut frame)
        .unwrap()
        .expect("the discover");
    let ResponderAction::Reply(reply_len) =
        auto.handle_ethernet_frame(&frame[..n], 0, 0, &mut reply)
    else {
        panic!("an offer");
    };
    cdc.send_frame(&reply[..reply_len]).unwrap();

    let sent = received(&host, NCM_IN);
    let block = sent.last().unwrap();
    let mut walk = Datagrams::new(block);
    let (offset, len) = walk.next(block).unwrap();
    let parsed = parse_eth_ipv4_udp(&block[offset..offset + len]).unwrap();
    assert_eq!(parsed.udp.dst_port, 68);
    let yiaddr = Ipv4Addr(parsed.payload[16..20].try_into().unwrap());
    assert_eq!(yiaddr, identity.host_ip, "the host is offered its address");
    assert_eq!(&parsed.payload[28..34], &HOST_MAC);
    assert!(
        !parsed.payload[240..].windows(2).any(|w| w == [3, 4]),
        "no router option: the host keeps its default route"
    );

    cdc.set_ipv4_config(Ipv4Config::Static {
        addr: identity.device_ip,
        prefix_len: identity.prefix_len,
        gateway: None,
        dns: None,
    })
    .unwrap();
    let snapshot = cdc.link_snapshot().unwrap();
    assert_eq!(snapshot.ipv4, Some(identity.device_ip));
    assert_eq!(snapshot.counters.rx_frames, 1);
    assert_eq!(snapshot.counters.tx_frames, 1);
}
