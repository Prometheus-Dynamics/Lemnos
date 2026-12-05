//! A fake NT4 server on a loopback port, run on its own thread, and the driver bound to it.
//! It speaks the server's half of the protocol as far as the driver uses it: the WebSocket
//! upgrade, the announce of a struct topic and of its schema, the schema's value, the samples a
//! test pushes, pings, and closing. Each test binary uses a part of this.

#![allow(dead_code)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use lemnos_core::{Config, ConfigValue, HostClock, HostClockHandle, Lifecycle, Result};
use lemnos_driver_nt4_imu::{Nt4Imu, Nt4ImuNeeds};

pub const TOPIC: &str = "/imu/data";
pub const TOPIC_ID: u8 = 5;
pub const SCHEMA_ID: u8 = 6;
/// The struct the reference vendor daemon publishes, cut after the fields the driver reads.
pub const SCHEMA: &str = "double accel[3];double gyro[3];double quat[4];double pitchFlat";

/// What the server does and what it saw.
#[derive(Default)]
pub struct Shared {
    /// Whether it announces the topic, and with which type.
    pub announce: bool,
    pub topic_type: String,
    pub schema: String,
    /// Connections to answer with a refusal (HTTP 400) before taking one.
    pub refuse_next: usize,
    /// Frames to send, as they are to go on the wire.
    pub out: VecDeque<Vec<u8>>,
    /// Close the connection now.
    pub close: bool,
    /// Text messages the client sent, unmasked.
    pub texts: Vec<String>,
    pub pings: usize,
    pub pongs: Vec<Vec<u8>>,
    /// Hold the schema back when it is asked for, until [`Fake::send_schema`].
    pub hold_schema: bool,
    /// Send a sample every this many milliseconds once the topic is announced, as a real
    /// publisher does (0: only the samples a test pushes).
    pub stream_ms: u64,
    /// Connections taken (upgraded).
    pub upgraded: usize,
    /// A client frame that was not masked.
    pub unmasked: bool,
    /// Answer each time sync with the client's time plus this, in µs, as a server whose clock is
    /// that far ahead and answers at once (`None`: no answer).
    pub sync_offset_us: Option<u64>,
    /// Time sync messages the client sent.
    pub syncs: usize,
    /// For each time sync answered, in turn, how long its message took to reach the server, in
    /// µs: added to the server's time in the answer (none left: 0).
    pub sync_trips_us: VecDeque<u64>,
}

pub struct Fake {
    pub addr: SocketAddr,
    pub shared: Arc<Mutex<Shared>>,
}

impl Fake {
    /// A server that announces [`TOPIC`] as `struct:IMUData` with [`SCHEMA`].
    pub fn start() -> Self {
        Self::with(|s| {
            s.announce = true;
            s.topic_type = "struct:IMUData".into();
            s.schema = SCHEMA.into();
        })
    }

    pub fn with(set: impl FnOnce(&mut Shared)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut shared = Shared::default();
        set(&mut shared);
        let shared = Arc::new(Mutex::new(shared));
        let theirs = Arc::clone(&shared);
        thread::spawn(move || serve(&listener, &theirs));
        Self { addr, shared }
    }

    pub fn set<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        f(&mut self.shared.lock().unwrap())
    }

    /// Queues one sample of the topic.
    pub fn sample(&self, accel: [f64; 3], gyro: [f64; 3]) {
        let frame = binary(&value_message(TOPIC_ID, &imu_value(accel, gyro)));
        self.set(|s| s.out.push_back(frame));
    }

    /// Queues one sample of the topic with its own NT4 time.
    pub fn sample_at(&self, time_us: u64, accel: [f64; 3], gyro: [f64; 3]) {
        let frame = binary(&value_message_at(
            TOPIC_ID,
            time_us,
            &imu_value(accel, gyro),
        ));
        self.set(|s| s.out.push_back(frame));
    }

    /// Sends the schema's announce and value now.
    pub fn send_schema(&self) {
        self.set(|s| {
            let name = format!("/.schema/{}", s.topic_type);
            s.out.push_back(announce(&name, SCHEMA_ID, "structschema"));
            let schema = s.schema.clone();
            s.out
                .push_back(binary(&value_message(SCHEMA_ID, schema.as_bytes())));
        });
    }

    /// Waits until `done` holds for what the server saw.
    pub fn wait_for(&self, what: &str, done: impl Fn(&Shared) -> bool) {
        for _ in 0..500 {
            if self.set(|s| done(s)) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("the fake server never saw {what}");
    }

    /// Waits until the server has sent every queued frame.
    pub fn flushed(&self) {
        self.wait_for("its frames sent", |s| s.out.is_empty());
        thread::sleep(Duration::from_millis(5));
    }
}

/// 28 doubles: accel, gyro, then 22 more as the reference struct has them.
pub fn imu_value(accel: [f64; 3], gyro: [f64; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in accel
        .iter()
        .chain(&gyro)
        .chain([1.0, 0.0, 0.0, 0.0].iter())
        .chain([0.0; 18].iter())
    {
        out.extend(v.to_le_bytes());
    }
    out
}

/// `[id, time 1 s, raw type 5, bin(value)]` as MessagePack.
pub fn value_message(id: u8, value: &[u8]) -> Vec<u8> {
    value_message_at(id, 1_000_000, value)
}

/// `[id, time_us, raw type 5, bin(value)]` as MessagePack.
pub fn value_message_at(id: u8, time_us: u64, value: &[u8]) -> Vec<u8> {
    let mut m = vec![0x94, id, 0xCF];
    m.extend(time_us.to_be_bytes());
    m.push(5);
    let len = value.len();
    if len < 256 {
        m.extend([0xC4, len as u8]);
    } else {
        m.push(0xC5);
        m.extend((len as u16).to_be_bytes());
    }
    m.extend(value);
    m
}

/// A server frame: final, unmasked.
pub fn frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![if fin { 0x80 } else { 0 } | opcode];
    let len = payload.len();
    if len <= 125 {
        f.push(len as u8);
    } else if len <= 0xFFFF {
        f.push(126);
        f.extend((len as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend((len as u64).to_be_bytes());
    }
    f.extend(payload);
    f
}

pub fn binary(payload: &[u8]) -> Vec<u8> {
    frame(0x2, true, payload)
}

pub fn text(payload: &str) -> Vec<u8> {
    frame(0x1, true, payload.as_bytes())
}

/// An announce, written as the reference server writes it: every `/` escaped as `\/`.
fn announce(name: &str, id: u8, ty: &str) -> Vec<u8> {
    let name = name.replace('/', "\\/");
    let ty = ty.replace('/', "\\/");
    text(&format!(
        r#"[{{"method":"announce","params":{{"name":"{name}","id":{id},"type":"{ty}","pubuid":1,"properties":{{"retained":true}}}}}}]"#
    ))
}

fn serve(listener: &TcpListener, shared: &Mutex<Shared>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { return };
        connection(stream, shared);
    }
}

fn connection(mut stream: TcpStream, shared: &Mutex<Shared>) {
    // As a real server does: small frames go out at once, with no pause for an ACK.
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    {
        let mut s = shared.lock().unwrap();
        if s.refuse_next > 0 {
            s.refuse_next -= 1;
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return;
        }
        s.upgraded += 1;
    }
    let _ = stream.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Protocol: v4.1.networktables.first.wpi.edu\r\n\r\n",
    );
    stream.set_nonblocking(true).unwrap();
    let mut inbuf: Vec<u8> = Vec::new();
    let mut announced = false;
    let mut last_stream = std::time::Instant::now();
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => inbuf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
        while let Some((opcode, payload, used)) = client_frame(&inbuf, shared) {
            inbuf.drain(..used);
            let mut s = shared.lock().unwrap();
            match opcode {
                0x1 => {
                    let msg = String::from_utf8(payload).unwrap();
                    if msg.contains(&format!("\"{TOPIC}\"")) && s.announce {
                        let ty = s.topic_type.clone();
                        s.out.push_back(announce(TOPIC, TOPIC_ID, &ty));
                        announced = true;
                    }
                    if msg.contains("/.schema/") && !s.hold_schema {
                        let name = format!("/.schema/{}", s.topic_type);
                        s.out.push_back(announce(&name, SCHEMA_ID, "structschema"));
                        let schema = s.schema.clone();
                        s.out
                            .push_back(binary(&value_message(SCHEMA_ID, schema.as_bytes())));
                    }
                    s.texts.push(msg);
                }
                0x2 => {
                    // Only the time sync is ever sent: [-1, 0, 2, client_us], the time a uint64.
                    assert_eq!(payload[..5], [0x94, 0xFF, 0x00, 0x02, 0xCF], "a time sync");
                    s.syncs += 1;
                    if let Some(offset) = s.sync_offset_us {
                        let sent = u64::from_be_bytes(payload[5..13].try_into().unwrap());
                        let trip = s.sync_trips_us.pop_front().unwrap_or(0);
                        let mut m = vec![0x94, 0xFF, 0xCF];
                        m.extend((sent + offset + trip).to_be_bytes());
                        m.extend([0x02, 0xCF]);
                        m.extend(sent.to_be_bytes());
                        s.out.push_back(binary(&m));
                    }
                }
                0x9 => {
                    s.pings += 1;
                    s.out.push_front(frame(0xA, true, &payload));
                }
                0xA => s.pongs.push(payload),
                _ => {}
            }
        }
        let (out, close) = {
            let mut s = shared.lock().unwrap();
            if announced
                && s.stream_ms > 0
                && last_stream.elapsed() >= Duration::from_millis(s.stream_ms)
            {
                last_stream = std::time::Instant::now();
                s.out.push_back(binary(&value_message(
                    TOPIC_ID,
                    &imu_value([0.0, 0.0, 1.0], [0.0; 3]),
                )));
            }
            (
                s.out.drain(..).collect::<Vec<_>>(),
                std::mem::take(&mut s.close),
            )
        };
        for f in out {
            stream.set_nonblocking(false).unwrap();
            let _ = stream.write_all(&f);
            stream.set_nonblocking(true).unwrap();
        }
        if close {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// One masked client frame from the front of `buf`: its opcode, unmasked payload, and length.
fn client_frame(buf: &[u8], shared: &Mutex<Shared>) -> Option<(u8, Vec<u8>, usize)> {
    if buf.len() < 2 {
        return None;
    }
    let opcode = buf[0] & 0x0F;
    if buf[1] & 0x80 == 0 {
        shared.lock().unwrap().unmasked = true;
    }
    let (len, mut at) = match buf[1] & 0x7F {
        126 => (u16::from_be_bytes([*buf.get(2)?, *buf.get(3)?]) as usize, 4),
        127 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(buf.get(2..10)?);
            (u64::from_be_bytes(b) as usize, 10)
        }
        n => (n as usize, 2),
    };
    let mask: [u8; 4] = buf.get(at..at + 4)?.try_into().unwrap();
    at += 4;
    let payload = buf.get(at..at + len)?;
    let unmasked = payload
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % 4])
        .collect();
    Some((opcode, unmasked, at + len))
}

/// The config for a server at `addr`, in g and deg/s, with `extra` settings.
pub fn config<'a>(
    addr: &'a str,
    extra: &[(&'a str, ConfigValue<'a>)],
) -> Vec<(&'a str, ConfigValue<'a>)> {
    let mut entries = vec![
        ("server", ConfigValue::Str(addr)),
        ("topic", ConfigValue::Str(TOPIC)),
        ("accel_unit", ConfigValue::Str("g")),
        ("gyro_unit", ConfigValue::Str("deg/s")),
    ];
    entries.extend_from_slice(extra);
    entries
}

thread_local! {
    /// The host clock as this test thread's driver sees it: the time of its latest tick.
    static NOW_NS: Cell<u64> = const { Cell::new(0) };
}

/// The host clock for the driver: the time [`tick`] last set on this thread.
struct TestClock;

impl HostClock for TestClock {
    fn now_ns(&self) -> u64 {
        NOW_NS.with(Cell::get)
    }
}

static CLOCK: TestClock = TestClock;

pub fn start(entries: &[(&str, ConfigValue<'_>)]) -> Result<Nt4Imu> {
    let needs = Nt4ImuNeeds {
        clock: HostClockHandle::shared(&CLOCK),
    };
    <Nt4Imu as Lifecycle>::start(needs, &Config::new(entries).for_host_owned())
}

pub const fn ms(ms: u64) -> u64 {
    ms * 1_000_000
}

/// Ticks at `now_ms`; returns the next tick asked, in ms.
pub fn tick(imu: &mut Nt4Imu, now_ms: u64) -> Option<u64> {
    NOW_NS.with(|now| now.set(ms(now_ms)));
    <Nt4Imu as Lifecycle>::tick(imu, ms(now_ms)).map(|ns| ns / 1_000_000)
}

/// Ticks from `from_ms` in 10 ms steps until `done` holds; returns the time it held at.
pub fn tick_until(imu: &mut Nt4Imu, from_ms: u64, done: impl Fn(&mut Nt4Imu) -> bool) -> u64 {
    let mut now = from_ms;
    for _ in 0..400 {
        tick(imu, now);
        if done(imu) {
            return now;
        }
        thread::sleep(Duration::from_millis(1));
        now += 10;
    }
    panic!("never held, ticking from {from_ms} ms");
}
