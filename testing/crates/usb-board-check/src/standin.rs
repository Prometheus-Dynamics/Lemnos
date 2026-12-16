//! The rehearsal's device, for the stand-in build only. A fixture sysfs tree is written under the
//! given directory, shaped like a webcam with a bulk-and-interrupt vendor interface (see
//! `descr::fixture_descriptors`), and the device is opened through `lemnos-linux-sys`'s recording
//! usbdevfs stand-in (`FakeUsbfs`). Its interface claims, control transfers and streams are the
//! ones the stand-in answers, and it refuses what the kernel refuses: a claim on an interface with
//! a bound driver is `EBUSY`, and a device that has left is `ENODEV` (`Unavailable`).

use std::cell::RefCell;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use lemnos_hal::blocks::{UsbDeviceId, UsbDeviceInfo};
use lemnos_hal::{ErrorKind, UsbHost};
use lemnos_linux_sys::usbfs::UsbfsFile;
use lemnos_linux_sys::usbfs::fake::{Call, CraftedUrb, FakeUsbfs, Reply};
use lemnos_usb::{UsbfsDevice, UsbfsHost};

use crate::checks;
use crate::descr;
use crate::{Options, report};

/// The fixture's bus-port, and the device's numbers on its bus.
const BUSPORT: &str = "1-4";
const BUS: &str = "1";
const ADDRESS: &str = "5";

/// Writes the fixture tree under `root` (`sys/`, `dev/` and `drivers/`). `uvcvideo` is bound to
/// interfaces 0 and 1, as on the board's webcam; with `unbound_stream`, interface 1 is left free
/// (the D12 state). Existing files are overwritten, and a driver link from an earlier run is
/// removed before it is made again.
pub fn write_fixture(root: &Path, unbound_stream: bool) -> io::Result<()> {
    let sys = root.join("sys");
    let device = sys.join(BUSPORT);
    fs::create_dir_all(sys.join("usb1"))?;
    fs::create_dir_all(&device)?;
    fs::create_dir_all(root.join("dev"))?;
    fs::create_dir_all(root.join("drivers/uvcvideo"))?;
    write(&sys.join("usb1/busnum"), BUS)?;
    write(&sys.join("usb1/devnum"), "1")?;
    write(&sys.join("usb1/idVendor"), "1d6b")?;
    write(&sys.join("usb1/idProduct"), "0002")?;
    write(&sys.join("usb1/bDeviceClass"), "09")?;
    write(&sys.join("usb1/speed"), "480")?;
    write(&device.join("busnum"), BUS)?;
    write(&device.join("devnum"), ADDRESS)?;
    write(&device.join("idVendor"), "1234")?;
    write(&device.join("idProduct"), "5678")?;
    write(&device.join("bDeviceClass"), "00")?;
    write(&device.join("speed"), "480")?;
    write(&device.join("bConfigurationValue"), "1")?;
    fs::write(device.join("descriptors"), descr::fixture_descriptors())?;
    for number in 0..3 {
        let interface = sys.join(format!("{BUSPORT}:1.{number}"));
        fs::create_dir_all(&interface)?;
        let link = interface.join("driver");
        let _ = fs::remove_file(&link);
        let bound = number == 0 || (number == 1 && !unbound_stream);
        if bound {
            symlink("../../drivers/uvcvideo", &link)?;
        }
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    fs::write(path, format!("{text}\n"))
}

/// The fixture's device, found by its bus and address in the sysfs tree.
fn directory_of(sys: &Path, id: UsbDeviceId) -> Option<PathBuf> {
    fs::read_dir(sys)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|dir| {
            let number = |name: &str| {
                fs::read_to_string(dir.join(name))
                    .ok()?
                    .trim()
                    .parse::<u8>()
                    .ok()
            };
            number("busnum") == Some(id.bus) && number("devnum") == Some(id.address)
        })
}

/// A host whose enumeration reads the fixture sysfs, and whose open returns a device on a fresh
/// stand-in. The stand-in of the last open is kept, so the unplug can be made on it.
pub struct Standin {
    sys: PathBuf,
    dev: PathBuf,
    opened: Rc<RefCell<Vec<FakeUsbfs>>>,
}

impl UsbHost for Standin {
    type Error = ErrorKind;
    type Device = UsbfsDevice;

    fn enumerate(&mut self, out: &mut [UsbDeviceInfo]) -> Result<usize, ErrorKind> {
        UsbfsHost::at(&self.sys, &self.dev).enumerate(out)
    }

    fn open(&mut self, id: UsbDeviceId) -> Result<UsbfsDevice, ErrorKind> {
        let dir = directory_of(&self.sys, id).ok_or(ErrorKind::NotFound)?;
        let raw = fs::read(dir.join("descriptors")).map_err(|e| ErrorKind::from_io(e.kind()))?;
        let fake = FakeUsbfs::new();
        fake.set_descriptors(&raw);
        // The first control-in is GET_DESCRIPTOR(device): the device answers with its 18 bytes.
        fake.queue_reply(Reply {
            data: raw.get(..18).unwrap_or(&raw).to_vec(),
            returned: None,
        });
        // Bulk and interrupt IN never answer: the stand-in times them out, as a quiet device does.
        // Its streaming endpoint answers every URB with 32 full packets.
        fake.set_steady_urb(CraftedUrb {
            packets: vec![(0, 1024); 32],
            ..CraftedUrb::default()
        });
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(BUSPORT)
            .to_owned();
        for number in 0..3u8 {
            let interface = self.sys.join(format!("{name}:1.{number}"));
            if let Ok(target) = fs::read_link(interface.join("driver"))
                && let Some(driver) = target.file_name().and_then(|n| n.to_str())
            {
                fake.bind_driver(number, driver);
            }
        }
        self.opened.borrow_mut().push(fake.clone());
        Ok(UsbfsDevice::from_file(UsbfsFile::fake(fake)))
    }
}

/// Writes the fixture, runs every check against the stand-in, and prints what the stand-in
/// recorded, so the reader can see that the refusals never reached the device.
pub fn rehearse(options: &Options, root: &Path) -> std::process::ExitCode {
    if let Err(error) = write_fixture(root, options.unbound_stream) {
        eprintln!("fixture under {}: {error}", root.display());
        return std::process::ExitCode::from(2);
    }
    let opened = Rc::new(RefCell::new(Vec::new()));
    let mut host = Standin {
        sys: root.join("sys"),
        dev: root.join("dev"),
        opened: Rc::clone(&opened),
    };
    let plan = crate::plan(options, root.join("sys"));
    let hook_state = Rc::clone(&opened);
    let mut unplug = move || {
        if let Some(fake) = hook_state.borrow().last() {
            fake.set_gone(true);
            println!("stand-in: the device is pulled (set_gone)");
        }
    };
    // The stand-in records every call it answers, and a record allocates. The backend's own
    // steady-state test stops recording first (`a_steady_stream_of_every_transfer_allocates_nothing`),
    // so the count of check 6 is the backend's: recording stops when the stream starts. The calls
    // before it, the claims and the control transfers, are what the report prints.
    let stop = Rc::clone(&opened);
    let mut stream_started = move || {
        if let Some(fake) = stop.borrow().last() {
            fake.stop_recording();
        }
    };
    let lines = checks::run(&mut host, &plan, &mut unplug, &mut stream_started);
    let failed = report(&lines);
    if let Some(fake) = opened.borrow().last() {
        let calls = fake.calls();
        let control: Vec<String> = calls
            .iter()
            .filter_map(|call| match call {
                Call::Control {
                    request_type,
                    request,
                    length,
                    ..
                } => Some(format!("{request_type:#04x}/{request}/{length}")),
                _ => None,
            })
            .collect();
        let claims: Vec<String> = calls
            .iter()
            .filter_map(|call| match call {
                Call::Claim(n) => Some(format!("claim {n}")),
                Call::Release(n) => Some(format!("release {n}")),
                _ => None,
            })
            .collect();
        println!(
            "stand-in recorded {} calls: control transfers (request_type/request/length) {:?}; {}",
            calls.len(),
            control,
            claims.join(", ")
        );
    }
    if failed {
        std::process::ExitCode::from(1)
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_hal::UsbDevice;

    /// A fixture directory under TMPDIR, removed when the test ends.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("usb-board-check-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Scratch(dir)
    }

    fn opened(root: &Path) -> (Standin, UsbfsDevice) {
        write_fixture(root, false).expect("fixture");
        let mut host = Standin {
            sys: root.join("sys"),
            dev: root.join("dev"),
            opened: Rc::new(RefCell::new(Vec::new())),
        };
        let device = host
            .open(UsbDeviceId { bus: 1, address: 5 })
            .expect("the fixture device opens");
        (host, device)
    }

    /// The kernel refuses a claim on an interface a driver holds with EBUSY, which is `Busy`.
    #[test]
    fn a_claim_on_a_driver_held_interface_is_busy_and_a_free_one_claims() {
        let scratch = scratch("busy");
        let (_host, mut device) = opened(&scratch.0);
        assert_eq!(device.claim_interface(0), Err(ErrorKind::Busy));
        assert_eq!(device.claim_interface(2), Ok(()));
        assert_eq!(device.release_interface(2), Ok(()));
    }

    /// A device pulled mid-stream is `Unavailable` for the next call, as on the board. The device
    /// is built on a bare stand-in, with no steady completions (the fixture's own would answer
    /// after the pull, as a device that never left would).
    #[test]
    fn a_pulled_device_is_unavailable_mid_stream() {
        let fake = FakeUsbfs::new();
        let mut device = UsbfsDevice::from_file(UsbfsFile::fake(fake.clone()));
        device
            .iso_in_start(0x81, 2, 32, 1024)
            .expect("the stream starts");
        fake.set_gone(true);
        let mut data = vec![0u8; 32 * 1024];
        let mut packets = vec![lemnos_hal::blocks::IsoPacket::default(); 32];
        assert_eq!(
            device.iso_in_next(
                &mut data,
                &mut packets,
                std::time::Duration::from_millis(100)
            ),
            Err(ErrorKind::Unavailable)
        );
    }
}
