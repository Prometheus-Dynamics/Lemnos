//! The driver against a model of the DWC2 core: the registers it reads and writes behave as the
//! databook says for the parts the driver uses, and the test plays the host.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lemnos_core::HostClock;
use lemnos_driver_dwc2_device::reg::*;
use lemnos_driver_dwc2_device::{Config, Dwc2, Phy, VbusSense};
use lemnos_hal::blocks::{ControlSetup, UsbFunction, UsbFunctionEvent, UsbSpeed};
use lemnos_hal::mock::MockDelay;
use lemnos_hal::{ErrorKind, Registers};
use lemnos_mcu::usb::{Endpoint, Function, FunctionPort, TransferKind};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A clock that moves on a millisecond every time it is read, so every wait ends.
struct Ticking(AtomicU64);

impl HostClock for Ticking {
    fn now_ns(&self) -> u64 {
        self.0.fetch_add(1_000_000, Ordering::Relaxed)
    }
}

static CLOCK: Ticking = Ticking(AtomicU64::new(0));

#[derive(Default)]
struct Core {
    values: HashMap<usize, u32>,
    /// Receive FIFO entries: the status word, then the data words.
    rx: VecDeque<(u32, Vec<u32>)>,
    /// Data words of the entry being read.
    reading: VecDeque<u32>,
    /// Bytes pushed into each transmit FIFO since the test last took them.
    tx: HashMap<usize, Vec<u8>>,
    /// Free words each transmit FIFO reports.
    tx_room: u32,
    /// OUT packets the host has for each endpoint, sent while the endpoint is armed: until
    /// then the core answers NAK.
    /// Each packet is its length and its data words, made when the host sends it.
    waiting: HashMap<usize, VecDeque<(usize, Vec<u32>)>>,
}

fn words(data: &[u8]) -> Vec<u32> {
    data.chunks(4)
        .map(|c| {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(w)
        })
        .collect()
}

fn entry_word(number: u32, status: u32, len: usize) -> u32 {
    number | ((len as u32) << GRXSTS_BYTECNT_SHIFT) | (status << 17)
}

impl Core {
    /// Moves the host's next packet for OUT endpoint `ep` into the receive FIFO if the endpoint
    /// is armed; the transfer is then done and the endpoint disarmed.
    fn deliver(&mut self, ep: usize) {
        let armed = self.values.get(&doepctl(ep)).copied().unwrap_or(0) & DXEPCTL_EPENA != 0;
        if !armed {
            return;
        }
        let Some((len, data)) = self.waiting.get_mut(&ep).and_then(VecDeque::pop_front) else {
            return;
        };
        let n = ep as u32;
        self.rx
            .push_back((entry_word(n, PKTSTS_OUT_DATA, len), data));
        self.rx
            .push_back((entry_word(n, PKTSTS_OUT_DONE, 0), Vec::new()));
        let ctl = self.values.get(&doepctl(ep)).copied().unwrap_or(0);
        self.values.insert(doepctl(ep), ctl & !DXEPCTL_EPENA);
    }
}

#[derive(Clone, Default)]
struct Model(Rc<RefCell<Core>>);

impl Model {
    fn new() -> Self {
        let model = Self::default();
        {
            let mut core = model.0.borrow_mut();
            core.values.insert(GSNPSID, 0x4f54_430a);
            // Six endpoints besides endpoint 0.
            core.values.insert(GHWCFG2, 6 << GHWCFG2_NUM_DEV_EP_SHIFT);
            // 1024 words of FIFO; 19-bit transfer and 10-bit packet counters.
            core.values.insert(GHWCFG3, (1024 << 16) | (6 << 4) | 8);
            // Dedicated FIFOs, four IN endpoints besides endpoint 0.
            core.values.insert(
                GHWCFG4,
                GHWCFG4_DED_FIFO_EN | (4 << GHWCFG4_NUM_IN_EPS_SHIFT),
            );
            core.tx_room = 128;
        }
        model
    }

    fn value(&self, offset: usize) -> u32 {
        self.0.borrow().values.get(&offset).copied().unwrap_or(0)
    }

    fn set(&self, offset: usize, value: u32) {
        self.0.borrow_mut().values.insert(offset, value);
    }

    fn raise(&self, bits: u32) {
        let now = self.value(GINTSTS);
        self.set(GINTSTS, now | bits);
    }

    /// A bus reset that settles at `speed`.
    fn host_reset(&self, speed: UsbSpeed) {
        let code = match speed {
            UsbSpeed::High => 0,
            _ => 3,
        };
        self.set(DSTS, code << DSTS_ENUMSPD_SHIFT);
        self.raise(GINTSTS_USBRST | GINTSTS_ENUMDONE);
    }

    fn entry(&self, number: u32, status: u32, data: &[u8]) {
        let word = entry_word(number, status, data.len());
        self.0.borrow_mut().rx.push_back((word, words(data)));
    }

    fn host_setup(&self, request_type: u8, request: u8, value: u16, index: u16, length: u16) {
        let mut bytes = vec![request_type, request];
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes.extend_from_slice(&index.to_le_bytes());
        bytes.extend_from_slice(&length.to_le_bytes());
        self.entry(0, PKTSTS_SETUP_DATA, &bytes);
        self.entry(0, PKTSTS_SETUP_DONE, &[]);
    }

    /// The host sends `data` to OUT endpoint `number`: at once on endpoint 0, which takes
    /// what follows a setup, and on another once the endpoint is armed.
    fn host_out(&self, number: u32, data: &[u8]) {
        if number == 0 {
            self.entry(number, PKTSTS_OUT_DATA, data);
            self.entry(number, PKTSTS_OUT_DONE, &[]);
            return;
        }
        let mut core = self.0.borrow_mut();
        core.waiting
            .entry(number as usize)
            .or_default()
            .push_back((data.len(), words(data)));
        core.deliver(number as usize);
    }

    /// The host takes what IN endpoint `ep` has queued: its transfer is done.
    fn host_takes(&self, ep: usize) -> Vec<u8> {
        let ctl = self.value(diepctl(ep));
        self.set(diepctl(ep), ctl & !DXEPCTL_EPENA);
        self.0.borrow_mut().tx.remove(&ep).unwrap_or_default()
    }

    /// The same, keeping the room the bytes took, so the model allocates nothing.
    fn complete(&self, ep: usize) {
        let ctl = self.value(diepctl(ep));
        self.set(diepctl(ep), ctl & !DXEPCTL_EPENA);
        if let Some(bytes) = self.0.borrow_mut().tx.get_mut(&ep) {
            bytes.clear();
        }
    }

    fn queued(&self, ep: usize) -> Vec<u8> {
        self.0.borrow().tx.get(&ep).cloned().unwrap_or_default()
    }
}

impl Registers for Model {
    type Error = ErrorKind;

    fn size(&self) -> usize {
        0x6000
    }

    fn read32(&mut self, offset: usize) -> Result<u32, ErrorKind> {
        let mut core = self.0.borrow_mut();
        Ok(match offset {
            GRSTCTL => {
                let v = core.values.get(&offset).copied().unwrap_or(0);
                // A 4.30a core: the reset stays asserted with CSFTRST_DONE until cleared.
                let soft = if v & GRSTCTL_CSFTRST != 0 {
                    GRSTCTL_CSFTRST | GRSTCTL_CSFTRST_DONE
                } else {
                    0
                };
                GRSTCTL_AHBIDLE | soft
            }
            GINTSTS => {
                let v = core.values.get(&offset).copied().unwrap_or(0);
                let host =
                    core.values.get(&GUSBCFG).copied().unwrap_or(0) & GUSBCFG_FORCEHOSTMODE != 0;
                let rx = if core.rx.is_empty() {
                    0
                } else {
                    GINTSTS_RXFLVL
                };
                (v & !GINTSTS_RXFLVL) | rx | u32::from(host)
            }
            GRXSTSP => {
                let (status, words) = core.rx.pop_front().expect("receive FIFO empty");
                core.reading = words.into();
                status
            }
            o if o == fifo(0) => core.reading.pop_front().expect("no data word"),
            o if (0x918..0xb00).contains(&o) && (o - 0x918) % 0x20 == 0 => core.tx_room,
            _ => core.values.get(&offset).copied().unwrap_or(0),
        })
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), ErrorKind> {
        let mut core = self.0.borrow_mut();
        match offset {
            GINTSTS => {
                let v = core.values.get(&offset).copied().unwrap_or(0);
                core.values.insert(offset, v & !value);
            }
            GRSTCTL => {
                // Flushes finish at once; CSFTRST_DONE is cleared by writing it.
                let keep = if value & GRSTCTL_CSFTRST_DONE != 0 {
                    0
                } else {
                    value & GRSTCTL_CSFTRST
                };
                core.values.insert(offset, keep);
            }
            o if (0x1000..0x6000).contains(&o) => {
                let ep = (o - 0x1000) / 0x1000;
                core.tx
                    .entry(ep)
                    .or_default()
                    .extend_from_slice(&value.to_le_bytes());
            }
            o if (0xb00..0xd00).contains(&o) && (o - 0xb00) % 0x20 == 0 => {
                core.values.insert(offset, value);
                core.deliver((o - 0xb00) / 0x20);
            }
            _ => {
                core.values.insert(offset, value);
            }
        }
        Ok(())
    }
}

/// A device, a configuration with one interface and two bulk endpoints at both speeds, and a
/// string table.
fn descriptors() -> Vec<u8> {
    let mut out = vec![
        18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 0, 0, 1,
    ];
    for packet in [64u16, 512] {
        let [lo, hi] = packet.to_le_bytes();
        out.extend_from_slice(&[9, 2, 32, 0, 1, 1, 0, 0x80, 50]);
        out.extend_from_slice(&[9, 4, 0, 0, 2, 0xff, 0, 0, 0]);
        out.extend_from_slice(&[7, 5, 0x81, 2, lo, hi, 0]);
        out.extend_from_slice(&[7, 5, 0x01, 2, lo, hi, 0]);
    }
    out.extend_from_slice(&[4, 3, 0x09, 0x04]);
    out
}

type Port = Dwc2<Model>;

fn port(model: &Model, config: Config) -> Port {
    let mut port = Dwc2::new(model.clone(), config);
    port.init(&mut MockDelay::new()).unwrap();
    port
}

/// An enabled function at `speed`, after the host's reset.
fn enumerated(speed: UsbSpeed) -> (Model, Function<Port, 256>) {
    let model = Model::new();
    let mut function = Function::new(port(&model, Config::high_speed()), &CLOCK);
    function.enable(&descriptors()).unwrap();
    model.host_reset(speed);
    assert_eq!(
        function.next_event(),
        Ok(None),
        "a reset before any configuration"
    );
    (model, function)
}

/// The same, configured by the host.
fn configured(speed: UsbSpeed) -> (Model, Function<Port, 256>) {
    let (model, mut function) = enumerated(speed);
    model.host_setup(0x00, 9, 1, 0, 0);
    assert_eq!(
        function.next_event(),
        Ok(Some(UsbFunctionEvent::Configured))
    );
    model.host_takes(0);
    (model, function)
}

/// Runs the function's event loop until the host has taken every packet of the IN data stage
/// on endpoint 0, and returns the bytes.
fn control_reply(model: &Model, function: &mut Function<Port, 256>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for _ in 0..64 {
        assert_eq!(function.next_event(), Ok(None));
        if model.value(diepctl(0)) & DXEPCTL_EPENA == 0 {
            break;
        }
        let packet = model.host_takes(0);
        let size = (model.value(dieptsiz(0)) & 0x7f) as usize;
        bytes.extend_from_slice(&packet[..size]);
    }
    bytes
}

#[test]
fn init_refuses_a_window_that_is_no_dwc2_core_or_shares_its_fifo() {
    let model = Model::new();
    model.set(GSNPSID, 0x1234_5678);
    let mut port: Port = Dwc2::new(model.clone(), Config::full_speed());
    assert_eq!(port.init(&mut MockDelay::new()), Err(ErrorKind::NotFound));
    assert_eq!(port.info(), None);
    model.set(GSNPSID, 0x4f54_400a);
    model.set(GHWCFG4, 4 << GHWCFG4_NUM_IN_EPS_SHIFT);
    assert_eq!(
        port.init(&mut MockDelay::new()),
        Err(ErrorKind::Unsupported)
    );

    let fs_high = Config {
        phy: Phy::FullSpeed,
        high_speed: true,
        vbus: VbusSense::Forced,
    };
    let mut port: Port = Dwc2::new(Model::new(), fs_high);
    assert_eq!(
        port.init(&mut MockDelay::new()),
        Err(ErrorKind::InvalidInput)
    );
    assert_eq!(
        port.configure(Endpoint {
            address: 0x81,
            kind: TransferKind::Bulk,
            max_packet: 64,
            interval: 0,
            high_speed: None,
        }),
        Err(ErrorKind::Unavailable),
        "nothing before init"
    );
}

#[test]
fn init_resets_the_core_into_device_mode_disconnected() {
    let model = Model::new();
    let info = port(&model, Config::high_speed()).info().unwrap();
    assert_eq!(
        (info.endpoints, info.in_fifos, info.fifo_words),
        (6, 4, 1024)
    );
    let usbcfg = model.value(GUSBCFG);
    assert_ne!(usbcfg & GUSBCFG_FORCEDEVMODE, 0);
    assert_eq!(usbcfg & GUSBCFG_FORCEHOSTMODE, 0);
    assert_ne!(usbcfg & GUSBCFG_PHYIF16, 0, "16-bit UTMI+");
    assert_eq!(usbcfg & GUSBCFG_PHYSEL, 0);
    assert_eq!(
        (usbcfg & GUSBCFG_USBTRDTIM_MASK) >> GUSBCFG_USBTRDTIM_SHIFT,
        5
    );
    assert_eq!(model.value(DCFG) & 3, DCFG_DEVSPD_HS);
    assert_ne!(
        model.value(DCTL) & DCTL_SFTDISCON,
        0,
        "off the bus until connect"
    );
    assert_eq!(
        model.value(GOTGCTL) & (GOTGCTL_BVALOEN | GOTGCTL_BVALOVAL),
        GOTGCTL_BVALOEN | GOTGCTL_BVALOVAL
    );
    assert_eq!(
        model.value(GRSTCTL) & GRSTCTL_CSFTRST,
        0,
        "the reset was released"
    );
    assert_eq!(model.value(GAHBCFG), 0, "polled, no DMA");

    let model = Model::new();
    port(&model, Config::full_speed().with_vbus(VbusSense::Sensed));
    assert_ne!(
        model.value(GUSBCFG) & GUSBCFG_PHYSEL,
        0,
        "the full-speed transceiver"
    );
    assert_eq!(model.value(DCFG) & 3, DCFG_DEVSPD_FS48);
    assert_eq!(model.value(GOTGCTL), 0, "VBUS sensed: no override");
}

#[test]
fn connect_splits_the_fifo_and_joins_the_bus() {
    let model = Model::new();
    let mut function = Function::<Port, 256>::new(port(&model, Config::high_speed()), &CLOCK);
    function.enable(&descriptors()).unwrap();
    assert_eq!(model.value(DCTL) & DCTL_SFTDISCON, 0);
    let rx = model.value(GRXFSIZ);
    // One OUT endpoint of 512 bytes: 13 + 129 + 2 + 1 words.
    assert_eq!(rx, 145);
    assert_eq!(model.value(GNPTXFSIZ), (16 << 16) | rx);
    // The bulk IN endpoint gets two packets of room.
    assert_eq!(model.value(dptxfsiz(1)), (256 << 16) | (rx + 16));
    function.disable().unwrap();
    assert_ne!(model.value(DCTL) & DCTL_SFTDISCON, 0);
}

#[test]
fn the_host_enumerates_at_high_speed_and_gets_the_high_speed_configuration() {
    let (model, mut function) = enumerated(UsbSpeed::High);
    assert_eq!(
        model.value(diepctl(0)) & 3,
        0,
        "64-byte packets on endpoint 0"
    );
    assert_ne!(
        model.value(doepctl(0)) & DXEPCTL_EPENA,
        0,
        "ready for a setup"
    );

    model.host_setup(0x80, 6, 0x0100, 0, 64);
    assert_eq!(control_reply(&model, &mut function), descriptors()[..18]);

    // SET_ADDRESS: the address goes in at once, with a zero-length status stage.
    model.host_setup(0x00, 5, 0x2a, 0, 0);
    assert_eq!(function.next_event(), Ok(None));
    assert_eq!(
        (model.value(DCFG) & DCFG_DEVADDR_MASK) >> DCFG_DEVADDR_SHIFT,
        0x2a
    );
    assert_eq!(model.value(dieptsiz(0)) & 0x7f, 0);
    assert_eq!(model.host_takes(0), Vec::<u8>::new());

    model.host_setup(0x80, 6, 0x0200, 0, 255);
    let configuration = control_reply(&model, &mut function);
    assert_eq!(configuration, descriptors()[50..82]);

    model.host_setup(0x80, 6, 0x0600, 0, 10);
    assert_eq!(
        control_reply(&model, &mut function),
        [10, 6, 0x00, 0x02, 0, 0, 0, 64, 1, 0]
    );
}

#[test]
fn a_long_reply_goes_in_packets_and_ends_short() {
    let (model, mut function) = enumerated(UsbSpeed::High);
    // The configuration is 32 bytes: one packet, shorter than asked.
    model.host_setup(0x80, 6, 0x0200, 0, 32);
    assert_eq!(control_reply(&model, &mut function).len(), 32);
    // A request for exactly 64 bytes of a 64-byte reply ends without a zero-length packet; one
    // for more ends with one. A vendor reply of 64 bytes shows both.
    let reply = [0x5au8; 64];
    for (length, packets) in [(64u16, 1), (100, 2)] {
        model.host_setup(0xc0, 1, 0, 0, length);
        let Ok(Some(UsbFunctionEvent::Setup { .. })) = function.next_event() else {
            panic!("the vendor request comes up");
        };
        function.control_in(&reply, Duration::ZERO).unwrap();
        let mut seen = 0;
        let mut bytes = Vec::new();
        while model.value(diepctl(0)) & DXEPCTL_EPENA != 0 {
            let packet = model.host_takes(0);
            bytes.extend_from_slice(&packet[..(model.value(dieptsiz(0)) & 0x7f) as usize]);
            seen += 1;
            assert_eq!(function.next_event(), Ok(None));
        }
        assert_eq!(bytes, reply);
        assert_eq!(seen, packets, "wLength {length}");
    }
}

#[test]
fn set_configuration_puts_the_endpoints_in_use_at_the_speed_in_force() {
    let (model, mut function) = configured(UsbSpeed::High);
    let ctl = model.value(diepctl(1));
    assert_ne!(ctl & DXEPCTL_USBACTEP, 0);
    assert_eq!(ctl & 0x7ff, 512);
    assert_eq!((ctl >> DXEPCTL_EPTYPE_SHIFT) & 3, 2, "bulk");
    assert_eq!((ctl >> DXEPCTL_TXFNUM_SHIFT) & 0xf, 1);
    let out = model.value(doepctl(1));
    assert_ne!(
        out & DXEPCTL_EPENA,
        0,
        "the OUT endpoint is ready for a packet"
    );
    assert_eq!(model.value(doeptsiz(1)), (1 << DXEPTSIZ_PKTCNT_SHIFT) | 512);

    model.host_setup(0x80, 8, 0, 0, 1);
    assert_eq!(control_reply(&model, &mut function), [1]);

    model.host_setup(0x00, 9, 0, 0, 0);
    assert_eq!(
        function.next_event(),
        Ok(Some(UsbFunctionEvent::Deconfigured))
    );
    assert_eq!(model.value(diepctl(1)) & DXEPCTL_USBACTEP, 0);

    let (model, _function) = configured(UsbSpeed::Full);
    assert_eq!(
        model.value(diepctl(1)) & 0x7ff,
        64,
        "full speed: 64-byte packets"
    );
}

#[test]
fn bulk_out_packets_wait_for_the_function_and_the_endpoint_is_armed_again() {
    let (model, mut function) = configured(UsbSpeed::High);
    let mut data = [0u8; 512];
    assert_eq!(
        function.read(0x01, &mut data, Duration::ZERO),
        Err(ErrorKind::Timeout)
    );
    let packet: Vec<u8> = (0..100).collect();
    model.host_out(1, &packet);
    // Endpoint 0's traffic is not held up by the packet waiting on endpoint 1.
    model.host_setup(0x80, 8, 0, 0, 1);
    assert_eq!(control_reply(&model, &mut function), [1]);
    assert_eq!(
        model.value(doepctl(1)) & DXEPCTL_EPENA,
        0,
        "the packet ended the transfer"
    );
    assert_eq!(function.read(0x01, &mut data, Duration::ZERO), Ok(100));
    assert_eq!(&data[..100], &packet[..]);
    assert_ne!(model.value(doepctl(1)) & DXEPCTL_EPENA, 0, "armed again");
}

#[test]
fn bulk_in_writes_take_what_the_fifo_holds_in_whole_packets() {
    let (model, mut function) = configured(UsbSpeed::High);
    let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    // 128 free words is 512 bytes: one packet now.
    assert_eq!(function.write(0x81, &data, Duration::ZERO), Ok(512));
    assert_eq!(model.value(dieptsiz(1)), (1 << DXEPTSIZ_PKTCNT_SHIFT) | 512);
    assert_eq!(model.queued(1), data[..512]);
    assert_eq!(
        function.write(0x81, &data[512..], Duration::ZERO),
        Err(ErrorKind::Timeout),
        "the endpoint is busy until the host takes the packet"
    );
    model.host_takes(1);
    assert_eq!(function.write(0x81, &data[512..], Duration::ZERO), Ok(488));
    assert_eq!(model.value(dieptsiz(1)), (1 << DXEPTSIZ_PKTCNT_SHIFT) | 488);
    let taken = model.host_takes(1);
    assert_eq!(&taken[..488], &data[512..]);
    assert_eq!(function.write(0x81, &[], Duration::ZERO), Ok(0));
    assert_eq!(
        model.value(dieptsiz(1)),
        1 << DXEPTSIZ_PKTCNT_SHIFT,
        "zero-length packet"
    );
}

#[test]
fn class_request_data_that_comes_before_the_function_looks_is_kept() {
    let (model, mut function) = configured(UsbSpeed::Full);
    let coding = [0x00, 0xc2, 0x01, 0x00, 0, 0, 8];
    model.host_setup(0x21, 0x20, 0, 0, 7);
    model.host_out(0, &coding);
    let event = function.next_event().unwrap();
    assert_eq!(
        event,
        Some(UsbFunctionEvent::Setup {
            setup: ControlSetup {
                request_type: 0x21,
                request: 0x20,
                value: 0,
                index: 0,
            },
            length: 7,
        })
    );
    let mut got = [0u8; 7];
    assert_eq!(function.control_out(&mut got, Duration::ZERO), Ok(7));
    assert_eq!(got, coding);
    assert_ne!(
        model.value(diepctl(0)) & DXEPCTL_EPENA,
        0,
        "the status stage"
    );
    assert_eq!(model.value(dieptsiz(0)) & 0x7f, 0);
}

#[test]
fn a_request_nobody_answers_is_stalled() {
    let (model, mut function) = configured(UsbSpeed::Full);
    model.host_setup(0xc1, 9, 0, 0, 4);
    assert!(matches!(
        function.next_event(),
        Ok(Some(UsbFunctionEvent::Setup { .. }))
    ));
    assert_eq!(function.next_event(), Ok(None));
    assert_ne!(model.value(diepctl(0)) & DXEPCTL_STALL, 0);
    assert_ne!(model.value(doepctl(0)) & DXEPCTL_STALL, 0);
}

#[test]
fn the_host_halts_and_clears_an_endpoint_and_reads_its_status() {
    let (model, mut function) = configured(UsbSpeed::High);
    model.host_setup(0x02, 3, 0, 0x81, 0);
    assert_eq!(function.next_event(), Ok(None));
    assert_ne!(model.value(diepctl(1)) & DXEPCTL_STALL, 0);
    model.host_takes(0);
    model.host_setup(0x82, 0, 0, 0x81, 2);
    assert_eq!(control_reply(&model, &mut function), [1, 0]);
    model.host_setup(0x02, 1, 0, 0x81, 0);
    assert_eq!(function.next_event(), Ok(None));
    let ctl = model.value(diepctl(1));
    assert_eq!(ctl & DXEPCTL_STALL, 0);
    assert_ne!(ctl & DXEPCTL_SETD0PID, 0, "the data toggle starts over");
    model.host_takes(0);
    model.host_setup(0x82, 0, 0, 0x85, 2);
    assert_eq!(function.next_event(), Ok(None));
    assert_ne!(
        model.value(diepctl(0)) & DXEPCTL_STALL,
        0,
        "no such endpoint"
    );

    function.set_halt(0x01, true).unwrap();
    assert_ne!(model.value(doepctl(1)) & DXEPCTL_STALL, 0);
}

#[test]
fn a_bus_reset_ends_the_configuration() {
    let (model, mut function) = configured(UsbSpeed::High);
    model.host_reset(UsbSpeed::High);
    assert_eq!(
        function.next_event(),
        Ok(Some(UsbFunctionEvent::Deconfigured))
    );
    assert_eq!(model.value(DCFG) & DCFG_DEVADDR_MASK, 0);
    assert_eq!(model.value(diepctl(1)) & DXEPCTL_USBACTEP, 0);
    let mut data = [0u8; 64];
    assert_eq!(
        function.read(0x01, &mut data, Duration::ZERO),
        Err(ErrorKind::Unavailable)
    );
}

#[test]
fn configure_refuses_what_the_core_or_the_driver_cannot_carry() {
    let model = Model::new();
    let mut port: Dwc2<Model, 1> = Dwc2::new(model.clone(), Config::high_speed());
    port.init(&mut MockDelay::new()).unwrap();
    let endpoint = |address, kind, max_packet| Endpoint {
        address,
        kind,
        max_packet,
        interval: 1,
        high_speed: None,
    };
    assert_eq!(
        port.configure(endpoint(0x81, TransferKind::Isochronous, 64)),
        Err(ErrorKind::Unsupported)
    );
    assert_eq!(
        port.configure(endpoint(0x87, TransferKind::Bulk, 64)),
        Err(ErrorKind::Unsupported),
        "the core has six endpoints"
    );
    assert_eq!(
        port.configure(endpoint(0x81, TransferKind::Bulk, 1024)),
        Err(ErrorKind::Unsupported)
    );
    for address in [0x81, 0x82, 0x83, 0x84] {
        port.configure(endpoint(address, TransferKind::Bulk, 64))
            .unwrap();
    }
    assert_eq!(
        port.configure(endpoint(0x85, TransferKind::Interrupt, 8)),
        Err(ErrorKind::Unsupported),
        "four transmit FIFOs"
    );
    port.configure(endpoint(0x01, TransferKind::Bulk, 64))
        .unwrap();
    assert_eq!(
        port.configure(endpoint(0x02, TransferKind::Bulk, 64)),
        Err(ErrorKind::Unsupported),
        "one OUT packet slot"
    );
}

#[test]
fn steady_state_traffic_allocates_nothing() {
    let (model, mut function) = configured(UsbSpeed::High);
    let data = [7u8; 512];
    let mut into = [0u8; 512];
    for _ in 0..9 {
        model.host_out(1, &data);
    }
    {
        let mut core = model.0.borrow_mut();
        core.tx.entry(1).or_default().reserve(16 * 512);
        core.rx.reserve(64);
    }
    let mut round = || {
        assert_eq!(function.write(0x81, &data, Duration::ZERO), Ok(512));
        model.complete(1);
        assert_eq!(function.read(0x01, &mut into, Duration::ZERO), Ok(512));
        assert_eq!(function.next_event(), Ok(None));
    };
    round();
    let ((), count) = allocations(|| (0..8).for_each(|_| round()));
    assert_eq!(count, 0);
}
