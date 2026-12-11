//! A board file's `[[each]]` entry: one device for each resource that fits its pattern, made
//! when the host starts and as hardware comes, with an id that stays with the resource. A board
//! entry keeps what it names, by any name, and an entry's `except` keeps what it names.

mod test_options;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use lemnos_core::{Config, ErrorKind, Health, Lifecycle, Result, Status, UsbDeviceHandle, driver};
use lemnos_hal::usb_match::UsbCodes;
use lemnos_host::board::parse;
use lemnos_host::{DeviceState, Host, entry};
use lemnos_sim::{SimBoard, SimClock};

/// A configuration with a video control and a video streaming interface.
const VIDEO: [u8; 27] = [
    9, 2, 27, 0, 2, 1, 0, 0x80, 50, // configuration
    9, 4, 0, 0, 0, 0x0e, 1, 0, 0, // video control
    9, 4, 1, 0, 0, 0x0e, 2, 0, 0, // video streaming
];
/// A configuration with one mass-storage interface.
const DISK: [u8; 18] = [
    9, 2, 18, 0, 1, 1, 0, 0x80, 50, // configuration
    9, 4, 0, 0, 0, 0x08, 6, 0x50, 0, // mass storage
];

const fn ids(vendor: u16, product: u16) -> UsbCodes {
    UsbCodes {
        vendor,
        product,
        class: 0xef,
        subclass: 2,
        protocol: 1,
    }
}

const GONE: &str = "the camera is gone";

/// Takes a USB device and looks at it on every tick.
#[driver("cam", provides = [])]
pub struct Cam {
    #[needs]
    usb: UsbDeviceHandle,
    gone: bool,
}

impl Lifecycle for Cam {
    type Needs = CamNeeds;
    const TICKS: bool = true;

    fn start(needs: CamNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            usb: needs.usb,
            gone: false,
        })
    }

    fn health(&self) -> Health {
        if self.gone {
            Health::Gone(GONE)
        } else {
            Health::Ok
        }
    }

    fn tick(&mut self, _now_ns: u64) -> Option<u64> {
        let mut header = [0u8; 9];
        self.gone = self.usb.config_descriptor(0, &mut header) == Err(ErrorKind::Unavailable);
        None
    }
}

const CAMERAS: &str = r#"
[[each]]
id = "camera"
driver = "cam"
match = "usb:class:0e"
need = "usb"
[each.streams.frames]
buffers = 2
buffer_bytes = 64
"#;

struct Rig {
    host: Host,
    clock: SimClock,
    board: SimBoard,
}

impl Rig {
    /// A host on `board` with `text` as its board file's devices and entries.
    fn start(board: SimBoard, text: &str) -> Self {
        let text =
            format!("format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n{text}");
        let clock = board.clock();
        clock.advance(Duration::from_secs(100));
        let host = Host::start(
            &parse(&text).unwrap(),
            &[entry::<Cam>(), entry::<Fussy>()],
            Box::new(board.clone()),
            Arc::new(clock.clone()),
            test_options::options(),
        )
        .unwrap();
        Self { host, clock, board }
    }

    /// Every device, by id, with its state.
    fn devices(&self) -> Vec<(String, DeviceState)> {
        self.host
            .devices()
            .into_iter()
            .map(|device| (device.id, device.state))
            .collect()
    }

    fn ids(&self) -> Vec<String> {
        self.devices().into_iter().map(|(id, _)| id).collect()
    }

    fn running(&self, id: &str) -> bool {
        self.host.device(id).map(|device| device.state) == Some(DeviceState::Running)
    }

    /// Hands the host what the board has said since last time, and lets it act once the gap a
    /// hint keeps has passed.
    fn deliver(&self) {
        self.board.hints().drain(|hint| self.host.hint(hint));
        self.clock.advance(test_options::options().hint_gap);
        self.host.tick();
    }
}

fn two_cameras_and_a_disk() -> SimBoard {
    let board = SimBoard::new();
    board.add_usb_device_as("usb:1-2", ids(0x1a2b, 1), &VIDEO);
    board.add_usb_device_as("usb:1-1", ids(0x1a2b, 1), &VIDEO);
    board.add_usb_device_as(
        "usb:1-3",
        UsbCodes {
            vendor: 0x0001,
            product: 0x0002,
            class: 0,
            subclass: 0,
            protocol: 0,
        },
        &DISK,
    );
    board
}

#[test]
fn each_camera_plugged_in_at_start_binds_with_no_entry_of_its_own() {
    let rig = Rig::start(two_cameras_and_a_disk(), CAMERAS);
    assert_eq!(rig.ids(), ["camera@usb:1-1", "camera@usb:1-2"]);
    assert!(rig.running("camera@usb:1-1"));
    assert!(rig.running("camera@usb:1-2"));
    assert!(rig.board.is_claimed("usb:1-1"));
    assert!(!rig.board.is_claimed("usb:1-3"), "the disk is no camera");
    // Each has the streams the entry gives it.
    for device in rig.host.devices() {
        let stats = rig.host.stream_stats(device.index, "frames").unwrap();
        assert!(!stats.attached);
    }
    // Nothing more is made by looking again.
    rig.clock.advance(Duration::from_secs(60));
    rig.host.tick();
    assert_eq!(rig.ids().len(), 2);
}

#[test]
fn a_camera_plugged_in_later_binds_at_the_hint_or_at_the_next_look_without_one() {
    let rig = Rig::start(SimBoard::new(), CAMERAS);
    assert!(rig.ids().is_empty());
    assert_eq!(
        rig.host.next_retry_ns(),
        Some(rig.clock.now_ns() + test_options::options().retry_cap.as_nanos() as u64),
        "an entry is looked at again a retry cap later"
    );

    rig.board
        .add_usb_device_as("usb:2-1", ids(0x1a2b, 1), &VIDEO);
    rig.deliver();
    assert_eq!(rig.ids(), ["camera@usb:2-1"]);
    assert!(rig.running("camera@usb:2-1"));

    // A hint that is lost costs only the wait.
    rig.board
        .add_usb_device_as("usb:2-2", ids(0x1a2b, 1), &VIDEO);
    assert_eq!(rig.board.hints().lose(), 1);
    rig.host.tick();
    assert_eq!(rig.ids().len(), 1);
    rig.clock.advance(test_options::options().retry_cap);
    rig.host.tick();
    assert_eq!(rig.ids(), ["camera@usb:2-1", "camera@usb:2-2"]);
    assert!(rig.running("camera@usb:2-2"));
}

#[test]
fn a_camera_that_comes_back_to_its_port_gets_its_id_and_index_back() {
    let rig = Rig::start(two_cameras_and_a_disk(), CAMERAS);
    let index = rig.host.device("camera@usb:1-2").unwrap().index;
    let first = rig.board.faults("usb:1-2").unwrap();
    first.outage(
        Duration::from_nanos(rig.clock.now_ns()),
        None,
        ErrorKind::Unavailable,
    );
    rig.board.remove("usb:1-2");
    rig.deliver();
    assert!(matches!(
        rig.host.device("camera@usb:1-2").unwrap().state,
        DeviceState::Backoff { .. }
    ));
    assert_eq!(rig.ids().len(), 2, "a device that left stays listed");

    rig.board
        .add_usb_device_as("usb:1-2", ids(0x1a2b, 1), &VIDEO);
    rig.clock.advance(Duration::from_secs(1));
    rig.deliver();
    let back = rig.host.device("camera@usb:1-2").unwrap();
    assert_eq!(back.index, index);
    assert_eq!(back.state, DeviceState::Running);
    assert_eq!(rig.ids().len(), 2);
}

#[test]
fn a_board_entry_keeps_the_device_it_names_by_any_name() {
    let text = format!(
        "{CAMERAS}\n\
         [[devices]]\nid = \"front\"\ndriver = \"cam\"\nuses = {{ usb = \"usb:1a2b:0007\" }}\n\
         [[devices]]\nid = \"back\"\ndriver = \"cam\"\nbus = \"usb:1-2\"\ndisabled = true\n"
    );
    let board = two_cameras_and_a_disk();
    board.add_usb_device_as("usb:1-4", ids(0x1a2b, 7), &VIDEO);
    let rig = Rig::start(board, &text);
    // `front` has the camera it names by vendor and product, and `back`, switched off, keeps
    // the one on its port from every entry: that is how a board forbids one.
    assert_eq!(rig.ids(), ["front", "back", "camera@usb:1-1"]);
    assert!(rig.running("front"));
    assert!(rig.board.is_claimed("usb:1-4"));
    assert!(!rig.board.is_claimed("usb:1-2"));
}

#[test]
fn an_entry_takes_nothing_its_except_reaches_and_nothing_an_earlier_entry_took() {
    let text = r#"
[[each]]
id = "camera"
driver = "cam"
match = "usb:class:0e"
need = "usb"
except = ["usb:1-1"]

[[each]]
id = "anything"
driver = "cam"
match = "usb:1a2b:0001"
"#;
    let rig = Rig::start(two_cameras_and_a_disk(), text);
    assert_eq!(rig.ids(), ["camera@usb:1-2", "anything@usb:1-1"]);
    assert!(rig.running("anything@usb:1-1"));
    // Without a `need`, the resource is the device's bus.
    assert!(rig.board.is_claimed("usb:1-1"));
}

#[test]
fn an_entry_for_a_driver_there_is_not_leaves_its_devices_retrying_with_the_reason() {
    let text = "[[each]]\nid = \"x\"\ndriver = \"none\"\nmatch = \"usb:class:0e\"\n";
    let rig = Rig::start(two_cameras_and_a_disk(), text);
    let devices = rig.devices();
    assert_eq!(devices.len(), 2);
    for (_, state) in devices {
        let DeviceState::Backoff { reason, .. } = state else {
            panic!("{state:?}");
        };
        assert!(reason.contains("none"), "{reason}");
    }
}

/// A device that loads its firmware and resets says it is something else on the same port: a boot
/// ROM's codes, then the running device's. One entry is for each.
fn boot_rom() -> UsbCodes {
    UsbCodes {
        vendor: 0x1a6e,
        product: 0x089a,
        class: 0,
        subclass: 0,
        protocol: 0,
    }
}

fn running_device() -> UsbCodes {
    UsbCodes {
        vendor: 0x18d1,
        product: 0x9302,
        class: 0,
        subclass: 0,
        protocol: 0,
    }
}

/// The two entries, `first` before the other in the file.
fn loader_and_device(first: &str) -> String {
    let boot =
        "[[each]]\nid = \"boot\"\ndriver = \"cam\"\nmatch = \"usb:1a6e:089a\"\nneed = \"usb\"\n";
    let run =
        "[[each]]\nid = \"run\"\ndriver = \"cam\"\nmatch = \"usb:18d1:9302\"\nneed = \"usb\"\n";
    if first == "boot" {
        format!("{boot}\n{run}")
    } else {
        format!("{run}\n{boot}")
    }
}

/// What resets on its port: it leaves, and comes back as `codes`. The driver that held it is not
/// told, as a loader whose work is done is not.
fn resets_as(rig: &Rig, codes: UsbCodes) {
    rig.board.remove("usb:1-1");
    rig.board.add_usb_device_as("usb:1-1", codes, &DISK);
    rig.clock.advance(Duration::from_secs(1));
    rig.deliver();
}

fn waiting_reason(rig: &Rig, id: &str) -> String {
    match rig.host.device(id).unwrap().state {
        DeviceState::Backoff { reason, .. } => reason,
        state => panic!("{id}: {state:?}"),
    }
}

#[test]
fn a_device_that_resets_as_another_on_its_port_moves_to_the_entry_it_fits_and_back() {
    for first in ["boot", "run"] {
        let board = SimBoard::new();
        board.add_usb_device_as("usb:1-1", boot_rom(), &DISK);
        let rig = Rig::start(board, &loader_and_device(first));
        assert_eq!(rig.ids(), ["boot@usb:1-1"], "{first} first");
        assert!(rig.running("boot@usb:1-1"));
        let boot_index = rig.host.device("boot@usb:1-1").unwrap().index;

        // The firmware is loaded and the device resets as the running device: the loader is let
        // go and waits, and the running device's entry makes its device on the same port.
        resets_as(&rig, running_device());
        assert!(
            rig.running("run@usb:1-1"),
            "{first} first: {:?}",
            rig.devices()
        );
        assert_eq!(
            waiting_reason(&rig, "boot@usb:1-1"),
            "nothing at usb:1-1 fits usb:1a6e:089a"
        );
        assert!(rig.board.is_claimed("usb:1-1"));

        // A power cut brings the boot ROM back: the loader's device binds again, with its index,
        // and the running device waits.
        resets_as(&rig, boot_rom());
        let boot = rig.host.device("boot@usb:1-1").unwrap();
        assert_eq!(boot.state, DeviceState::Running, "{first} first");
        assert_eq!(boot.index, boot_index);
        assert_eq!(
            waiting_reason(&rig, "run@usb:1-1"),
            "nothing at usb:1-1 fits usb:18d1:9302"
        );
        assert_eq!(rig.ids().len(), 2, "each device stays listed");

        // And once more, with no hint: the look a retry cap later finds it.
        rig.board.remove("usb:1-1");
        rig.board
            .add_usb_device_as("usb:1-1", running_device(), &DISK);
        assert!(rig.board.hints().lose() > 0);
        rig.clock.advance(test_options::options().retry_cap);
        rig.host.tick();
        rig.clock.advance(test_options::options().retry_cap);
        rig.host.tick();
        assert!(
            rig.running("run@usb:1-1"),
            "{first} first: {:?}",
            rig.devices()
        );
        assert!(!rig.running("boot@usb:1-1"));
    }
}

fn health(rig: &Rig, id: &str) -> Health {
    rig.host.device(id).unwrap().health
}

/// A device that has become another is not at fault: the one waiting for it to turn back reads ok,
/// and fails only when the hardware is gone altogether.
#[test]
fn a_device_that_became_another_is_not_at_fault() {
    const FAILED: Health = Health::Failed("retrying");
    let board = SimBoard::new();
    board.add_usb_device_as("usb:1-1", boot_rom(), &DISK);
    let rig = Rig::start(board, &loader_and_device("boot"));

    resets_as(&rig, running_device());
    assert_eq!(health(&rig, "run@usb:1-1"), Health::Ok);
    assert_eq!(health(&rig, "boot@usb:1-1"), Health::Ok);

    resets_as(&rig, boot_rom());
    assert_eq!(health(&rig, "boot@usb:1-1"), Health::Ok);
    assert_eq!(health(&rig, "run@usb:1-1"), Health::Ok);

    // Unplugged: neither is there, and no other device has taken its place.
    rig.board.remove("usb:1-1");
    for _ in 0..3 {
        rig.clock.advance(test_options::options().retry_cap);
        rig.deliver();
    }
    assert_eq!(health(&rig, "boot@usb:1-1"), FAILED);
    assert_eq!(health(&rig, "run@usb:1-1"), FAILED);
}

/// How many starts of [`Fussy`] are refused, as a device node not yet open to the daemon is.
static REFUSALS_LEFT: AtomicU32 = AtomicU32::new(0);

/// A USB driver whose start is refused while [`REFUSALS_LEFT`] is above 0. Only one test uses it.
#[driver("fussy", provides = [])]
pub struct Fussy {
    #[needs]
    #[allow(dead_code, reason = "held so the device stays claimed while it runs")]
    usb: UsbDeviceHandle,
}

impl Lifecycle for Fussy {
    type Needs = FussyNeeds;

    fn start(needs: FussyNeeds, _: &Config<'_>) -> Result<Self> {
        let left = REFUSALS_LEFT.load(Ordering::SeqCst);
        if left > 0 {
            REFUSALS_LEFT.store(left - 1, Ordering::SeqCst);
            return Err(Status::ACCESS);
        }
        Ok(Self { usb: needs.usb })
    }
}

#[test]
fn a_bind_refused_when_fitting_hardware_is_back_waits_as_a_first_try() {
    let board = SimBoard::new();
    board.add_usb_device_as("usb:1-1", boot_rom(), &DISK);
    let entries =
        "[[each]]\nid = \"boot\"\ndriver = \"fussy\"\nmatch = \"usb:1a6e:089a\"\nneed = \"usb\"\n";
    let rig = Rig::start(board, entries);
    assert!(rig.running("boot@usb:1-1"));

    // The device runs as something else for a long while: the loader's device waits through
    // retry after retry, each one finding nothing that fits.
    resets_as(&rig, running_device());
    for _ in 0..8 {
        rig.clock.advance(test_options::options().retry_cap);
        rig.host.tick();
    }
    assert_eq!(
        waiting_reason(&rig, "boot@usb:1-1"),
        "nothing at usb:1-1 fits usb:1a6e:089a"
    );

    // The boot ROM is back, and its first bind is refused: the next try is the first step of the
    // backoff away, not the cap.
    REFUSALS_LEFT.store(1, Ordering::SeqCst);
    resets_as(&rig, boot_rom());
    let now = rig.clock.now_ns();
    let DeviceState::Backoff {
        attempts,
        next_retry_ns,
        ..
    } = rig.host.device("boot@usb:1-1").unwrap().state
    else {
        panic!("{:?}", rig.devices());
    };
    assert_eq!(attempts, 1);
    assert!(
        next_retry_ns - now <= test_options::options().retry_first.as_nanos() as u64,
        "waits {} ns",
        next_retry_ns - now
    );
    rig.clock.advance(test_options::options().retry_first);
    rig.host.tick();
    assert!(rig.running("boot@usb:1-1"), "{:?}", rig.devices());
}
