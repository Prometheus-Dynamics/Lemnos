//! Times a three-axis sensor's `read` through the daemon, one call after another, and prints the
//! spread of the times and the sensor's calibration id.
//!
//! ```text
//! lemnos-read-timing --socket SOCK --device ID --contract magnetometer|accelerometer|gyroscope [--count N] [--warm N]
//! ```
//!
//! Each time is one call's span on the client, so it holds the round trip through the daemon and the
//! driver's read with it. `--warm` reads (default 200) are made first and not counted. The
//! calibration id is `not_supported` for a driver from before the contracts' `calibration()`
//! method. A read that fails stops the run: exit 4. Exit 3 when the daemon or the device is not
//! there; 2 for usage.

use std::io::Write;
use std::time::Instant;

use lemnos_client::Client;
use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_contract_magnetometer::Magnetometer;
use lemnos_core::{Result, Status, Vector3};
use lemnos_read_timing::summarise;

fn fail(code: i32, text: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "{text}");
    std::process::exit(code);
}

/// A sensor's read and its calibration id, whichever contract it is.
struct Sensor {
    read: Box<dyn FnMut() -> Result<Vector3>>,
    calibration: Box<dyn FnMut() -> Result<u32>>,
}

fn open(client: &Client, contract: &str, device: &str) -> Sensor {
    let missing = |e: lemnos_client::Error| -> ! {
        fail(
            3,
            &format!("{device:?} is not a {contract} the daemon serves: {e}"),
        )
    };
    match contract {
        "magnetometer" => {
            let dev = std::rc::Rc::new(std::cell::RefCell::new(
                client
                    .open::<dyn Magnetometer>(device)
                    .unwrap_or_else(|e| missing(e)),
            ));
            let other = dev.clone();
            Sensor {
                read: Box::new(move || dev.borrow_mut().read()),
                calibration: Box::new(move || other.borrow_mut().calibration()),
            }
        }
        "accelerometer" => {
            let dev = std::rc::Rc::new(std::cell::RefCell::new(
                client
                    .open::<dyn Accelerometer>(device)
                    .unwrap_or_else(|e| missing(e)),
            ));
            let other = dev.clone();
            Sensor {
                read: Box::new(move || dev.borrow_mut().read()),
                calibration: Box::new(move || other.borrow_mut().calibration()),
            }
        }
        "gyroscope" => {
            let dev = std::rc::Rc::new(std::cell::RefCell::new(
                client
                    .open::<dyn Gyroscope>(device)
                    .unwrap_or_else(|e| missing(e)),
            ));
            let other = dev.clone();
            Sensor {
                read: Box::new(move || dev.borrow_mut().read()),
                calibration: Box::new(move || other.borrow_mut().calibration()),
            }
        }
        other => fail(
            2,
            &format!("--contract {other:?}: magnetometer, accelerometer or gyroscope"),
        ),
    }
}

fn main() {
    let mut socket = None;
    let mut device = None;
    let mut contract = None;
    let mut count = 5_000usize;
    let mut warm = 200usize;
    let args: Vec<String> = std::env::args().skip(1).collect();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            fail(2, "every flag takes a value")
        };
        let number = || {
            value
                .parse()
                .unwrap_or_else(|_| fail(2, &format!("{key}: a number")))
        };
        match key.as_str() {
            "--socket" => socket = Some(value.clone()),
            "--device" => device = Some(value.clone()),
            "--contract" => contract = Some(value.clone()),
            "--count" => count = number(),
            "--warm" => warm = number(),
            _ => fail(2, &format!("unknown flag {key}")),
        }
    }
    let (Some(socket), Some(device), Some(contract)) = (socket, device, contract) else {
        fail(2, "--socket, --device and --contract are required")
    };
    let client = Client::connect(&socket, "read-timing")
        .unwrap_or_else(|e| fail(3, &format!("the daemon at {socket} is not reachable: {e}")));
    let mut sensor = open(&client, &contract, &device);
    // A driver from before `calibration()` answers NOT_SUPPORTED: it reads uncorrected.
    let id = match (sensor.calibration)() {
        Ok(id) => format!("{id:#010x}"),
        Err(Status::NOT_SUPPORTED) => "not_supported".to_owned(),
        Err(s) => fail(4, &format!("calibration: {s:?}")),
    };
    for _ in 0..warm {
        (sensor.read)().unwrap_or_else(|s| fail(4, &format!("read: {s:?}")));
    }
    let mut times = Vec::with_capacity(count);
    for _ in 0..count {
        let at = Instant::now();
        (sensor.read)().unwrap_or_else(|s| fail(4, &format!("read: {s:?}")));
        times.push(u64::try_from(at.elapsed().as_nanos()).unwrap_or(u64::MAX));
    }
    let Some(s) = summarise(&mut times) else {
        fail(2, "--count must be at least 1")
    };
    let _ = writeln!(
        std::io::stdout(),
        "device={device} contract={contract} calibration={id} count={} min_ns={} median_ns={} p90_ns={} p99_ns={} max_ns={} mean_ns={}",
        s.count,
        s.min,
        s.median,
        s.p90,
        s.p99,
        s.max,
        s.mean
    );
}
