//! Background non-blocking `lemnosd` subscription feeds and indicator/pixel sink worker.
//!
//! Every Daedalus node tick reads only a local `Mutex<T>` snapshot (or compares cached sink
//! inputs), performing zero syscalls and zero heap allocations on steady-state ticks. All socket
//! I/O, reconnect backoff (200 ms -> 8 s cap), and decoding run on a dedicated worker thread that
//! joins cleanly on `Drop` so `cdylib` unload is always safe.

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lemnos_client::{Error as ClientError, Session};
use lemnos_contract_power_monitor::PowerReading;
use lemnos_core::{Decode, Encode, Reader, Vector3, Writer};

use crate::types::{
    ImuSample, MagSample, OrientationSample, PowerSample, ThermalSample, euler_to_quat,
};

/// Default `lemnosd` Unix socket path.
pub(crate) const DEFAULT_SOCKET: &str = "/run/lemnos/lemnosd.sock";

/// Initial reconnect delay when `lemnosd` or a device is unavailable.
const RETRY_FIRST: Duration = Duration::from_millis(200);
/// Maximum reconnect delay (Lemnos failure rule: never give up, capped at 8 s).
const RETRY_CAP: Duration = Duration::from_secs(8);
/// Bounded wait per `next_value` call so teardown joins promptly while staying quiet when idle.
const VALUE_WAIT: Duration = Duration::from_millis(50);
/// Maximum already-queued values drained per turn to coalesce bursts onto the newest reading.
const BURST_MAX: usize = 16;
/// Scratch buffer for wire replies (all sensor values are <= 64 bytes).
const REPLY_BUF: usize = 256;

const IMU_PERIOD_US: u64 = 10_000;
const ORIENTATION_PERIOD_US: u64 = 10_000;
const MAG_PERIOD_US: u64 = 50_000;
const SLOW_PERIOD_US: u64 = 250_000;

const ACCEL_TAG: &str = "accelerometer/1";
const GYRO_TAG: &str = "gyroscope/1";
const ORIENTATION_TAG: &str = "orientation/1";
const MAG_TAG: &str = "magnetometer/1";
const POWER_TAG: &str = "power-monitor/1";
const TEMP_TAG: &str = "temperature/1";
const INDICATOR_TAG: &str = "indicator/1";
const PIXELS_TAG: &str = "pixels/1";

const METHOD_READ: u16 = 1;
const METHOD_INDICATOR_SET: u16 = 1;
const METHOD_INDICATOR_LOCATE: u16 = 3;
const METHOD_INDICATOR_RELEASE: u16 = 5;
const INDICATOR_NO_PROGRESS: u16 = 0xFFFF;
const INDICATOR_LOCATE_SECS: u16 = 5;

const METHOD_PIXELS_COUNT: u16 = 1;
const METHOD_PIXELS_SET: u16 = 2;
const METHOD_PIXELS_SHOW: u16 = 3;

const TESLA_TO_MICROTESLA: f64 = 1_000_000.0;

pub(crate) struct StopSignal {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_all();
    }

    /// Sleeps up to `duration`, returning `true` immediately if stop was requested.
    fn sleep(&self, duration: Duration) -> bool {
        let guard = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        if *guard {
            return true;
        }
        let (guard, _) = self
            .wake
            .wait_timeout(guard, duration)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

pub(crate) struct Latest<T> {
    value: Mutex<T>,
}

impl<T: Copy + Default> Latest<T> {
    fn new() -> Self {
        Self {
            value: Mutex::new(T::default()),
        }
    }

    pub(crate) fn get(&self) -> T {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, value: T) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }

    fn invalidate(&self) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = T::default();
    }
}

/// Handle to a background sensor reader thread. Dropping it stops and joins the thread cleanly.
pub(crate) struct SampleFeed<T: Copy + Default + Send + 'static> {
    socket: String,
    device: String,
    latest: Arc<Latest<T>>,
    stop: Arc<StopSignal>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Copy + Default + Send + 'static> SampleFeed<T> {
    pub(crate) fn spawn<F>(name: &str, socket: String, device: String, run: F) -> Self
    where
        F: FnOnce(&str, &str, &Latest<T>, &StopSignal) + Send + 'static,
    {
        let latest = Arc::new(Latest::new());
        let stop = Arc::new(StopSignal::new());
        let worker_latest = Arc::clone(&latest);
        let worker_stop = Arc::clone(&stop);
        let worker_socket = socket.clone();
        let worker_device = device.clone();
        let worker = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || run(&worker_socket, &worker_device, &worker_latest, &worker_stop))
            .ok();
        Self {
            socket,
            device,
            latest,
            stop,
            worker,
        }
    }

    pub(crate) fn matches(&self, socket: &str, device: &str) -> bool {
        self.socket == socket && self.device == device
    }

    pub(crate) fn snapshot(&self) -> T {
        self.latest.get()
    }
}

impl<T: Copy + Default + Send + 'static> Drop for SampleFeed<T> {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn decode_vector3(bytes: &[u8]) -> Option<Vector3> {
    let mut reader = Reader::new(bytes);
    Vector3::decode(&mut reader).ok()
}

fn decode_f32(bytes: &[u8]) -> Option<f32> {
    let mut reader = Reader::new(bytes);
    f32::decode(&mut reader).ok()
}

fn decode_u16(bytes: &[u8]) -> Option<u16> {
    let mut reader = Reader::new(bytes);
    u16::decode(&mut reader).ok()
}

fn decode_power(bytes: &[u8]) -> Option<PowerReading> {
    let mut reader = Reader::new(bytes);
    PowerReading::decode(&mut reader).ok()
}

fn connect_once(socket: &str, name: &str) -> Result<Session, ClientError> {
    Session::connect(Path::new(socket), name)
}

fn run_with_backoff<F>(mut cycle: F, invalidate: impl Fn(), stop: &StopSignal)
where
    F: FnMut() -> bool,
{
    let mut delay = RETRY_FIRST;
    while !stop.is_stopped() {
        let progressed = cycle();
        invalidate();
        if stop.is_stopped() {
            break;
        }
        if progressed {
            delay = RETRY_FIRST;
        }
        if stop.sleep(delay) {
            break;
        }
        delay = (delay * 2).min(RETRY_CAP);
    }
}

pub(crate) fn run_imu_feed(
    socket: &str,
    device: &str,
    latest: &Latest<ImuSample>,
    stop: &StopSignal,
) {
    let mut buf = [0u8; REPLY_BUF];
    run_with_backoff(
        || {
            let Ok(mut session) = connect_once(socket, "daedalus-imu") else {
                return false;
            };
            let Ok(mut accel) = session.open(device, ACCEL_TAG) else {
                return false;
            };
            let Ok(mut gyro) = session.open(device, GYRO_TAG) else {
                return false;
            };
            let Ok(accel_sub) = session.subscribe(&mut accel, METHOD_READ, IMU_PERIOD_US, true)
            else {
                return false;
            };
            let Ok(gyro_sub) = session.subscribe(&mut gyro, METHOD_READ, IMU_PERIOD_US, true)
            else {
                return false;
            };
            let temp_sub = session
                .open(device, TEMP_TAG)
                .ok()
                .and_then(|mut h| {
                    session
                        .subscribe(&mut h, METHOD_READ, SLOW_PERIOD_US, true)
                        .ok()
                })
                .map(|sub| sub.id);

            let mut current = ImuSample::default();
            let mut have_accel = false;
            let mut have_gyro = false;
            let mut progressed = false;

            while !stop.is_stopped() && session.is_connected() {
                let first = match session.next_value(&mut buf, VALUE_WAIT) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let mut process = |info: lemnos_client::ValueInfo, payload: &[u8]| {
                    if info.subscription == accel_sub.id {
                        if let Some(v) = decode_vector3(payload) {
                            current.ax = f64::from(v.x);
                            current.ay = f64::from(v.y);
                            current.az = f64::from(v.z);
                            current.timestamp_ns = info.stamp_ns;
                            have_accel = true;
                        }
                    } else if info.subscription == gyro_sub.id {
                        if let Some(v) = decode_vector3(payload) {
                            current.gx = f64::from(v.x);
                            current.gy = f64::from(v.y);
                            current.gz = f64::from(v.z);
                            current.timestamp_ns = info.stamp_ns;
                            have_gyro = true;
                        }
                    } else if temp_sub == Some(info.subscription)
                        && let Some(t) = decode_f32(payload)
                    {
                        current.temp_c = f64::from(t);
                    }
                };
                process(first, &buf[..first.len]);
                for _ in 1..BURST_MAX {
                    match session.next_value(&mut buf, Duration::ZERO) {
                        Ok(Some(v)) => process(v, &buf[..v.len]),
                        Ok(None) => break,
                        Err(_) => return progressed,
                    }
                }
                if have_accel && have_gyro {
                    current.valid = true;
                    latest.set(current);
                    progressed = true;
                }
            }
            progressed
        },
        || latest.invalidate(),
        stop,
    );
}

pub(crate) fn run_orientation_feed(
    socket: &str,
    device: &str,
    latest: &Latest<OrientationSample>,
    stop: &StopSignal,
) {
    let mut buf = [0u8; REPLY_BUF];
    run_with_backoff(
        || {
            let Ok(mut session) = connect_once(socket, "daedalus-orientation") else {
                return false;
            };
            let Ok(mut handle) = session.open(device, ORIENTATION_TAG) else {
                return false;
            };
            let Ok(sub) = session.subscribe(&mut handle, METHOD_READ, ORIENTATION_PERIOD_US, true)
            else {
                return false;
            };
            let mut progressed = false;
            while !stop.is_stopped() && session.is_connected() {
                let mut newest = match session.next_value(&mut buf, VALUE_WAIT) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let mut len = newest.len;
                for _ in 1..BURST_MAX {
                    match session.next_value(&mut buf, Duration::ZERO) {
                        Ok(Some(v)) => {
                            newest = v;
                            len = v.len;
                        }
                        Ok(None) => break,
                        Err(_) => return progressed,
                    }
                }
                if newest.subscription == sub.id
                    && let Some(euler) = decode_vector3(&buf[..len])
                {
                    let roll = f64::from(euler.x);
                    let pitch = f64::from(euler.y);
                    let yaw = f64::from(euler.z);
                    let (qw, qx, qy, qz) = euler_to_quat(roll, pitch, yaw);
                    latest.set(OrientationSample {
                        timestamp_ns: newest.stamp_ns,
                        qw,
                        qx,
                        qy,
                        qz,
                        roll,
                        pitch,
                        yaw,
                        valid: true,
                    });
                    progressed = true;
                }
            }
            progressed
        },
        || latest.invalidate(),
        stop,
    );
}

pub(crate) fn run_mag_feed(
    socket: &str,
    device: &str,
    latest: &Latest<MagSample>,
    stop: &StopSignal,
) {
    let mut buf = [0u8; REPLY_BUF];
    run_with_backoff(
        || {
            let Ok(mut session) = connect_once(socket, "daedalus-magnetometer") else {
                return false;
            };
            let Ok(mut handle) = session.open(device, MAG_TAG) else {
                return false;
            };
            let Ok(sub) = session.subscribe(&mut handle, METHOD_READ, MAG_PERIOD_US, true) else {
                return false;
            };
            let mut progressed = false;
            while !stop.is_stopped() && session.is_connected() {
                let mut newest = match session.next_value(&mut buf, VALUE_WAIT) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let mut len = newest.len;
                for _ in 1..BURST_MAX {
                    match session.next_value(&mut buf, Duration::ZERO) {
                        Ok(Some(v)) => {
                            newest = v;
                            len = v.len;
                        }
                        Ok(None) => break,
                        Err(_) => return progressed,
                    }
                }
                if newest.subscription == sub.id
                    && let Some(field_t) = decode_vector3(&buf[..len])
                {
                    latest.set(MagSample {
                        timestamp_ns: newest.stamp_ns,
                        mx: f64::from(field_t.x) * TESLA_TO_MICROTESLA,
                        my: f64::from(field_t.y) * TESLA_TO_MICROTESLA,
                        mz: f64::from(field_t.z) * TESLA_TO_MICROTESLA,
                        valid: true,
                    });
                    progressed = true;
                }
            }
            progressed
        },
        || latest.invalidate(),
        stop,
    );
}

pub(crate) fn run_power_feed(
    socket: &str,
    device: &str,
    latest: &Latest<PowerSample>,
    stop: &StopSignal,
) {
    let mut buf = [0u8; REPLY_BUF];
    run_with_backoff(
        || {
            let Ok(mut session) = connect_once(socket, "daedalus-power") else {
                return false;
            };
            let Ok(mut power) = session.open(device, POWER_TAG) else {
                return false;
            };
            let Ok(power_sub) = session.subscribe(&mut power, METHOD_READ, SLOW_PERIOD_US, true)
            else {
                return false;
            };
            let temp_sub = session
                .open(device, TEMP_TAG)
                .ok()
                .and_then(|mut h| {
                    session
                        .subscribe(&mut h, METHOD_READ, SLOW_PERIOD_US, true)
                        .ok()
                })
                .map(|sub| sub.id);

            let mut current = PowerSample::default();
            let mut have_power = false;
            let mut progressed = false;

            while !stop.is_stopped() && session.is_connected() {
                let first = match session.next_value(&mut buf, VALUE_WAIT) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let mut process = |info: lemnos_client::ValueInfo, payload: &[u8]| {
                    if info.subscription == power_sub.id {
                        if let Some(p) = decode_power(payload) {
                            current.timestamp_ns = info.stamp_ns;
                            current.voltage_v = f64::from(p.bus_v);
                            current.current_a = f64::from(p.current_a);
                            current.power_w = f64::from(p.power_w);
                            have_power = true;
                        }
                    } else if temp_sub == Some(info.subscription)
                        && let Some(t) = decode_f32(payload)
                    {
                        current.temp_c = f64::from(t);
                    }
                };
                process(first, &buf[..first.len]);
                for _ in 1..BURST_MAX {
                    match session.next_value(&mut buf, Duration::ZERO) {
                        Ok(Some(v)) => process(v, &buf[..v.len]),
                        Ok(None) => break,
                        Err(_) => return progressed,
                    }
                }
                if have_power {
                    current.valid = true;
                    latest.set(current);
                    progressed = true;
                }
            }
            progressed
        },
        || latest.invalidate(),
        stop,
    );
}

pub(crate) fn run_thermal_feed(
    socket: &str,
    device: &str,
    latest: &Latest<ThermalSample>,
    stop: &StopSignal,
) {
    let mut buf = [0u8; REPLY_BUF];
    run_with_backoff(
        || {
            let Ok(mut session) = connect_once(socket, "daedalus-thermal") else {
                return false;
            };
            let Ok(mut handle) = session.open(device, TEMP_TAG) else {
                return false;
            };
            let Ok(sub) = session.subscribe(&mut handle, METHOD_READ, SLOW_PERIOD_US, true) else {
                return false;
            };
            let mut progressed = false;
            while !stop.is_stopped() && session.is_connected() {
                let mut newest = match session.next_value(&mut buf, VALUE_WAIT) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let mut len = newest.len;
                for _ in 1..BURST_MAX {
                    match session.next_value(&mut buf, Duration::ZERO) {
                        Ok(Some(v)) => {
                            newest = v;
                            len = v.len;
                        }
                        Ok(None) => break,
                        Err(_) => return progressed,
                    }
                }
                if newest.subscription == sub.id
                    && let Some(temp_c) = decode_f32(&buf[..len])
                {
                    latest.set(ThermalSample {
                        timestamp_ns: newest.stamp_ns,
                        temp_c: f64::from(temp_c),
                        valid: true,
                    });
                    progressed = true;
                }
            }
            progressed
        },
        || latest.invalidate(),
        stop,
    );
}

#[derive(Default)]
struct LightsCommand {
    generation: u64,
    r: u8,
    g: u8,
    b: u8,
    pattern: String,
    stop: bool,
}

struct LightsShared {
    cmd: Mutex<LightsCommand>,
    wake: Condvar,
}

/// Background worker driving `indicator/1` and/or `pixels/1` only when inputs change.
pub(crate) struct LightsWorker {
    socket: String,
    device: String,
    shared: Arc<LightsShared>,
    worker: Option<JoinHandle<()>>,
}

impl LightsWorker {
    pub(crate) fn spawn(socket: String, device: String) -> Self {
        let shared = Arc::new(LightsShared {
            cmd: Mutex::new(LightsCommand::default()),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker_socket = socket.clone();
        let worker_device = device.clone();
        let worker = thread::Builder::new()
            .name("lemnos-daedalus-lights".to_owned())
            .spawn(move || run_lights_worker(&worker_socket, &worker_device, &worker_shared))
            .ok();
        Self {
            socket,
            device,
            shared,
            worker,
        }
    }

    pub(crate) fn matches(&self, socket: &str, device: &str) -> bool {
        self.socket == socket && self.device == device
    }

    pub(crate) fn submit(&self, r: u8, g: u8, b: u8, pattern: &str) {
        let mut guard = self
            .shared
            .cmd
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.r = r;
        guard.g = g;
        guard.b = b;
        guard.pattern.clear();
        guard.pattern.push_str(pattern);
        guard.generation = guard.generation.wrapping_add(1);
        self.shared.wake.notify_all();
    }
}

impl Drop for LightsWorker {
    fn drop(&mut self) {
        {
            let mut guard = self
                .shared
                .cmd
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.stop = true;
            self.shared.wake.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn sleep_lights(shared: &LightsShared, duration: Duration) -> bool {
    let guard = shared.cmd.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.stop {
        return true;
    }
    let (guard, _) = shared
        .wake
        .wait_timeout(guard, duration)
        .unwrap_or_else(PoisonError::into_inner);
    guard.stop
}

fn run_lights_worker(socket: &str, device: &str, shared: &LightsShared) {
    let mut delay = RETRY_FIRST;
    let mut frame_buf: Vec<u8> = Vec::new();
    let mut args_buf: Vec<u8> = Vec::new();
    let mut reply = [0u8; 64];
    let mut local_pattern = String::new();

    loop {
        // Wait until at least one command is submitted or stop is requested.
        {
            let mut guard = shared.cmd.lock().unwrap_or_else(PoisonError::into_inner);
            while !guard.stop && guard.generation == 0 {
                guard = shared
                    .wake
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if guard.stop {
                return;
            }
        }

        let Ok(mut session) = connect_once(socket, "daedalus-lights") else {
            if sleep_lights(shared, delay) {
                return;
            }
            delay = (delay * 2).min(RETRY_CAP);
            continue;
        };

        let mut indicator = session.open(device, INDICATOR_TAG).ok();
        let mut pixels = session.open(device, PIXELS_TAG).ok();
        if indicator.is_none() && pixels.is_none() {
            if sleep_lights(shared, delay) {
                return;
            }
            delay = (delay * 2).min(RETRY_CAP);
            continue;
        }

        let pixel_count = match pixels.as_mut() {
            Some(handle) => match session.call(handle, METHOD_PIXELS_COUNT, &[], &mut reply) {
                Ok(n) => decode_u16(&reply[..n]).unwrap_or(0) as usize,
                Err(_) => 0,
            },
            None => 0,
        };

        delay = RETRY_FIRST;
        let mut applied_gen = 0u64;
        let mut drove_pixels = false;

        loop {
            let (cmd_gen, r, g, b) = {
                let mut guard = shared.cmd.lock().unwrap_or_else(PoisonError::into_inner);
                while !guard.stop && guard.generation == applied_gen {
                    guard = shared
                        .wake
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                if guard.stop {
                    return;
                }
                local_pattern.clear();
                local_pattern.push_str(&guard.pattern);
                (guard.generation, guard.r, guard.g, guard.b)
            };

            let result = if !local_pattern.is_empty() {
                apply_pattern(
                    &mut session,
                    indicator.as_mut(),
                    &local_pattern,
                    &mut drove_pixels,
                    &mut args_buf,
                    &mut reply,
                )
            } else {
                apply_rgb(
                    &mut session,
                    pixels.as_mut(),
                    pixel_count,
                    r,
                    g,
                    b,
                    &mut drove_pixels,
                    &mut frame_buf,
                    &mut args_buf,
                    &mut reply,
                )
            };

            match result {
                Ok(()) => applied_gen = cmd_gen,
                Err(_) => {
                    if !session.is_connected() {
                        break;
                    }
                    // Refusal (e.g. unknown pattern or BUSY): mark this generation attempted so we
                    // do not busy-spin retrying the exact same invalid command.
                    applied_gen = cmd_gen;
                }
            }
        }

        if sleep_lights(shared, delay) {
            return;
        }
        delay = (delay * 2).min(RETRY_CAP);
    }
}

fn apply_pattern(
    session: &mut Session,
    indicator: Option<&mut lemnos_client::Handle>,
    pattern: &str,
    drove_pixels: &mut bool,
    args_buf: &mut Vec<u8>,
    reply: &mut [u8],
) -> Result<(), ClientError> {
    let Some(handle) = indicator else {
        return Ok(());
    };
    if pattern == "locate" {
        args_buf.resize(2, 0);
        let mut w = Writer::new(args_buf);
        let _ = INDICATOR_LOCATE_SECS.encode(&mut w);
        let len = w.len();
        session.call(handle, METHOD_INDICATOR_LOCATE, &args_buf[..len], reply)?;
        return Ok(());
    }
    if *drove_pixels {
        let _ = session.call(handle, METHOD_INDICATOR_RELEASE, &[], reply);
        *drove_pixels = false;
    }
    let need = 4 + pattern.len() + 2;
    if args_buf.len() < need {
        args_buf.resize(need, 0);
    }
    let mut w = Writer::new(args_buf);
    let _ = pattern.encode(&mut w);
    let _ = INDICATOR_NO_PROGRESS.encode(&mut w);
    let len = w.len();
    session.call(handle, METHOD_INDICATOR_SET, &args_buf[..len], reply)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_rgb(
    session: &mut Session,
    pixels: Option<&mut lemnos_client::Handle>,
    pixel_count: usize,
    r: u8,
    g: u8,
    b: u8,
    drove_pixels: &mut bool,
    frame_buf: &mut Vec<u8>,
    args_buf: &mut Vec<u8>,
    reply: &mut [u8],
) -> Result<(), ClientError> {
    let Some(handle) = pixels else {
        return Ok(());
    };
    if pixel_count == 0 {
        return Ok(());
    }
    let frame_len = pixel_count * 4;
    frame_buf.resize(frame_len, 0);
    for chunk in frame_buf.as_chunks_mut::<4>().0 {
        *chunk = [r, g, b, 0];
    }
    let need = 2 + 4 + frame_len;
    if args_buf.len() < need {
        args_buf.resize(need, 0);
    }
    let mut w = Writer::new(args_buf);
    let _ = 0u16.encode(&mut w);
    let _ = frame_buf.as_slice().encode(&mut w);
    let len = w.len();
    session.call(handle, METHOD_PIXELS_SET, &args_buf[..len], reply)?;
    session.call(handle, METHOD_PIXELS_SHOW, &[], reply)?;
    *drove_pixels = true;
    Ok(())
}
