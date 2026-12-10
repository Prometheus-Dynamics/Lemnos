//! An IMU that the host's own daemon reads and publishes as an NT4 struct topic, served as
//! `accelerometer/1` and `gyroscope/1`.
//!
//! On some vendor systems the IMU is not a Linux device at all: a daemon of the vendor's owns its
//! bus and publishes every sample on the system's NT4 server, as one struct value holding the
//! accelerometer's and the gyroscope's three axes among other fields. This driver subscribes to
//! that topic over the NT4 protocol (WebSocket, JSON control messages, MessagePack values), takes
//! the field layout from the struct's published schema, and serves the newest sample. It is a
//! subscriber only: it publishes nothing, opens no device node, and never writes to the IMU, so it
//! is safe on a host-owned board (`owner = "host"`).
//!
//! The values are the IMU's own, as its daemon read them. Nothing is computed in their place: no
//! sample, no reading. A sample older than `stale_ms` is not served (`TIMED_OUT`).
//!
//! # Batches and stamps
//!
//! `read` serves the newest sample. The driver subscribes to every sample (`"all": true`), and
//! `read_batch` and `read_batch_stamped` on each contract serve the samples since that contract's
//! last batch, oldest first. The newest 1024 are kept (two seconds at 500 a second); older ones a
//! batch did not take are left out, and the gap shows in the stamps.
//!
//! Each sample is stamped with its own time: the NT4 time its publisher gave it, put on the host's
//! clock (the `HostClock` need) with NT4's time sync. The driver sends `[-1, 0, 2, host time]` as
//! it subscribes and then once a second; the server answers with its own time. Each answer is the
//! clocks' difference plus the message's trip to the server, so the smallest of the latest eight
//! is used. Those stamps are mode 0 (`Stamp::Model`) in a stamped batch. Until the first answer, a
//! sample is stamped when it came, mode 1 (`Stamp::TickTime`). A stamp is never later than the
//! sample came and never before the last stamp. A reconnect forgets the answers, since a server
//! that comes back may count its time from elsewhere.
//!
//! # Settings
//!
//! From the device's `config` in the board file:
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `topic` | required | The struct topic, for example `"/imu/data"`. |
//! | `accel_unit` | required | `"g"` or `"m/s2"`: what the accelerometer field holds. Served in m/s². |
//! | `gyro_unit` | required | `"deg/s"` or `"rad/s"`: what the gyroscope field holds. Served in rad/s. |
//! | `server` | `"127.0.0.1:5810"` | The NT4 server, as an IP address and port (no name lookup). |
//! | `accel_field` | `"accel"` | The struct's accelerometer field: a `double[3]` or `float[3]`. |
//! | `gyro_field` | `"gyro"` | The struct's gyroscope field: a `double[3]` or `float[3]`. |
//! | `period_ms` | 10 | How often the server sends the newest sample, 1 to 1000. |
//! | `stale_ms` | 500 | How old the newest sample may be and still be served, 10 to 10000. |
//!
//! The units are required because the schema does not say them, and a wrong guess gives readings
//! that look right and are not.
//!
//! # Binding
//!
//! `start` connects, subscribes and waits up to half a second for the server to announce the topic.
//! No server at the address, or no such topic, refuses the bind as absent (`NO_DEVICE`), and the
//! daemon tries again. A topic that is not a struct is refused as failed. A process that may not
//! open an Internet socket (a systemd unit without `AF_INET` makes the socket call fail with
//! `EAFNOSUPPORT`) is refused as failed with `NOT_PERMITTED`, and the reason says so.
//!
//! # Failure
//!
//! A lost connection is never final. The driver connects again from its tick, after 100 ms, then
//! doubling, capped at 8 s, and subscribes again; `health` says it is reconnecting until then. A
//! schema that has no such field, or a field that is not three floating-point axes, is reported in
//! `health` and the reads answer `NOT_SUPPORTED` until the schema changes. A sample whose value is
//! not finite is dropped and reported.
//!
//! # Allocation
//!
//! The buffers (64 KiB for frames, 64 KiB for a message in pieces, 1 KiB for a sample that came
//! before the schema, the 1024 samples kept for batches) are allocated when the driver starts or
//! connects. Ticks, reads, batches and time syncs allocate nothing (`tests/alloc.rs`). An announce
//! allocates the schema topic's name.
//!
//! # Packaging
//!
//! The packaged systemd unit allows no Internet socket. A board with this device installs the
//! drop-in `lemnosd.service.d/nt4.conf`, which allows the connection (`packaging/README.md`).
//!
//! # Board runs
//!
//! Untested on board under the daemon. The driver has bound to the reference board's NT4 server
//! from another machine on its network; that run, and what to run on the board, are in
//! `testing/board-runs/NT4-IMU.md`.

#![forbid(unsafe_code)]

mod json;
mod msgpack;
mod schema;
mod ws;

use lemnos_axis_cal::{Correction, Sensor};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lemnos_contract_accelerometer::{
    Accelerometer, RECORD_LEN, STAMPED_RECORD_LEN, Sample as AccelSample,
};
use lemnos_contract_gyroscope::{Gyroscope, Sample as GyroSample};
use lemnos_core::{
    Config, ConfigError, Description, Encode, Health, HostClock, HostClockHandle, HostOwned, Item,
    Key, Kind, Lifecycle, MethodId, Reading, RefusalKind, Result, Status, Unit, Vector3, Writer,
    driver,
};

use schema::Triad;

const ACCEL_READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};
const GYRO_READ: MethodId = MethodId {
    contract: 1,
    method: 1,
};

const NS_PER_MS: u64 = 1_000_000;
const BACKOFF_FIRST_NS: u64 = 100 * NS_PER_MS;
const BACKOFF_MAX_NS: u64 = 8_000 * NS_PER_MS;
/// How often the driver pings the server, so a connection that died silently is found.
const PING_NS: u64 = 1_000 * NS_PER_MS;
/// The room for frames read and not yet taken, and for one message sent in pieces.
const ROOM: usize = 64 * 1024;
/// The most reads one tick makes. Each takes up to [`ROOM`] bytes, so this is far more than a
/// tick's worth of samples at any period.
const TICK_READS: usize = 16;
/// The most of a sample kept while the schema has not come.
const PENDING_ROOM: usize = 1024;
/// The samples kept for batches: two seconds at 500 a second.
const RING: usize = 1024;
/// The time sync answers kept; the closest of them is used.
const SYNCS: usize = 8;
/// The NT4 time sync message's topic id.
const SYNC_ID: i64 = -1;
/// How long `start` waits to connect, for the server's answer, and for the topic's announce.
const START_WAIT: Duration = Duration::from_millis(500);
/// How long a reconnect from the tick waits to connect and for the server's answer.
const TICK_WAIT: Duration = Duration::from_millis(200);
/// Standard gravity, for a field in g.
const STANDARD_GRAVITY: f64 = 9.806_65;
const DEFAULT_SERVER: &str = "127.0.0.1:5810";
/// The path a client opens on an NT4 server: `/nt/<client name>`.
const PATH: &str = "/nt/lemnosd";

const KEYS: &[Key] = &[
    Key::required("topic", Kind::Str),
    Key::required("accel_unit", Kind::Str),
    Key::required("gyro_unit", Kind::Str),
    Key::optional("server", Kind::Str),
    Key::optional("accel_field", Kind::Str),
    Key::optional("gyro_field", Kind::Str),
    Key::optional("period_ms", Kind::Int),
    Key::optional("stale_ms", Kind::Int),
    Key::optional("accel_cal_offset_x", Kind::Float),
    Key::optional("accel_cal_offset_y", Kind::Float),
    Key::optional("accel_cal_offset_z", Kind::Float),
    Key::optional("accel_cal_matrix_xx", Kind::Float),
    Key::optional("accel_cal_matrix_xy", Kind::Float),
    Key::optional("accel_cal_matrix_xz", Kind::Float),
    Key::optional("accel_cal_matrix_yx", Kind::Float),
    Key::optional("accel_cal_matrix_yy", Kind::Float),
    Key::optional("accel_cal_matrix_yz", Kind::Float),
    Key::optional("accel_cal_matrix_zx", Kind::Float),
    Key::optional("accel_cal_matrix_zy", Kind::Float),
    Key::optional("accel_cal_matrix_zz", Kind::Float),
    Key::optional("gyro_cal_offset_x", Kind::Float),
    Key::optional("gyro_cal_offset_y", Kind::Float),
    Key::optional("gyro_cal_offset_z", Kind::Float),
    Key::optional("gyro_cal_matrix_xx", Kind::Float),
    Key::optional("gyro_cal_matrix_xy", Kind::Float),
    Key::optional("gyro_cal_matrix_xz", Kind::Float),
    Key::optional("gyro_cal_matrix_yx", Kind::Float),
    Key::optional("gyro_cal_matrix_yy", Kind::Float),
    Key::optional("gyro_cal_matrix_yz", Kind::Float),
    Key::optional("gyro_cal_matrix_zx", Kind::Float),
    Key::optional("gyro_cal_matrix_zy", Kind::Float),
    Key::optional("gyro_cal_matrix_zz", Kind::Float),
];

/// The unit's calibration of `sensor` from its settings (`lemnos-axis-cal`): `None` when it has none.
fn calibration<'a>(
    cfg: &Config<'a>,
    sensor: Sensor,
) -> core::result::Result<Option<Correction>, ConfigError<'a>> {
    Correction::from_settings(sensor, |key| cfg.float(key))
        .map_err(|e| ConfigError::new(e.key(), e.words()))
}

/// The settings, checked.
struct Settings {
    server: SocketAddr,
    topic: String,
    accel_field: String,
    gyro_field: String,
    accel_scale: f64,
    gyro_scale: f64,
    period_ns: u64,
    stale_ns: u64,
    /// The unit's calibrations, which every sample goes through as it is taken.
    accel_cal: Option<Correction>,
    gyro_cal: Option<Correction>,
}

fn accel_scale(unit: &str) -> Option<f64> {
    match unit {
        "g" => Some(STANDARD_GRAVITY),
        "m/s2" => Some(1.0),
        _ => None,
    }
}

fn gyro_scale(unit: &str) -> Option<f64> {
    match unit {
        "deg/s" => Some(core::f64::consts::PI / 180.0),
        "rad/s" => Some(1.0),
        _ => None,
    }
}

/// A name that can go into a JSON string as it is: no quote, backslash or control character.
fn plain(text: &str) -> bool {
    !text.is_empty()
        && !text
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
}

impl Settings {
    fn from(cfg: &Config<'_>) -> Option<Self> {
        Some(Self {
            server: cfg.str("server").unwrap_or(DEFAULT_SERVER).parse().ok()?,
            topic: cfg.str("topic")?.to_owned(),
            accel_field: cfg.str("accel_field").unwrap_or("accel").to_owned(),
            gyro_field: cfg.str("gyro_field").unwrap_or("gyro").to_owned(),
            accel_scale: accel_scale(cfg.str("accel_unit")?)?,
            gyro_scale: gyro_scale(cfg.str("gyro_unit")?)?,
            period_ns: u64::try_from(cfg.int("period_ms").unwrap_or(10)).ok()? * NS_PER_MS,
            stale_ns: u64::try_from(cfg.int("stale_ms").unwrap_or(500)).ok()? * NS_PER_MS,
            accel_cal: calibration(cfg, Sensor::Accel).ok()?,
            gyro_cal: calibration(cfg, Sensor::Gyro).ok()?,
        })
    }
}

/// Why the connection is down, or could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// Nothing listens at the address (or it could not be reached in time).
    NoServer,
    /// The server answered, but not as an NT4 server.
    NotNt4,
    /// The server closed the connection, or it broke.
    Closed,
    /// The server sent something this client cannot read.
    Garbled,
    /// The system refused this process the socket or the connection: under a service that does
    /// not allow `AF_INET`, opening the socket fails with `EAFNOSUPPORT`.
    Blocked,
}

impl Lost {
    const fn words(self) -> &'static str {
        match self {
            Self::NoServer => "no NT4 server answers at the address; reconnecting",
            Self::NotNt4 => "the server did not take the NT4 upgrade; reconnecting",
            Self::Closed => "the NT4 server closed the connection; reconnecting",
            Self::Garbled => {
                "the NT4 server sent a frame or message this driver cannot read; reconnecting"
            }
            Self::Blocked => {
                "this process may not open an Internet socket (address family not supported by \
                 protocol, or permission denied): the service must allow AF_INET; reconnecting"
            }
        }
    }

    /// How `start` refuses the bind when the first connection fails this way.
    const fn refusal(self) -> (Status, RefusalKind) {
        match self {
            Self::NoServer => (Status::NO_DEVICE, RefusalKind::Absent),
            Self::Blocked => (Status::NOT_PERMITTED, RefusalKind::Failed),
            Self::NotNt4 | Self::Closed | Self::Garbled => (Status::IO, RefusalKind::Failed),
        }
    }
}

fn io_lost(error: &io::Error) -> Lost {
    if error.raw_os_error() == Some(libc::EAFNOSUPPORT) {
        return Lost::Blocked;
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => Lost::Blocked,
        io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            Lost::NoServer
        }
        _ => Lost::Closed,
    }
}

/// An open connection to the server.
struct Link {
    stream: TcpStream,
    inbuf: Box<[u8]>,
    inlen: usize,
    /// A message that came in pieces, and its opcode.
    msg: Box<[u8]>,
    msglen: usize,
    msgop: u8,
    /// The topic's id and the name of its schema's topic, once the server announced it.
    topic_id: Option<i64>,
    schema_name: Option<String>,
    schema_id: Option<i64>,
    /// The schema's topic was announced and its subscription is still to be sent.
    want_schema: bool,
    /// When the last ping and time sync went out, on the host's clock.
    pinged_at: u64,
}

/// One sample kept for batches.
#[derive(Clone, Copy, Default)]
struct Entry {
    at_ns: u64,
    /// The stamp is the sample's own time (true), or the time it came (false).
    own_time: bool,
    accel: Vector3,
    gyro: Vector3,
}

/// What the samples say.
struct Readings {
    layout: Option<(Triad, Triad)>,
    layout_error: Option<&'static str>,
    pending: Box<[u8]>,
    pending_len: usize,
    /// The NT4 time of the sample held in `pending`.
    pending_time: i64,
    accel: Vector3,
    gyro: Vector3,
    /// The host time the newest sample came at.
    sample_at: Option<u64>,
    bad_sample: bool,
    /// The server's clock less the host's, in µs, from each recent time sync answer: the server's
    /// time when it took the message, less the host time the message left. Each is the true
    /// difference plus the trip to the server, so the smallest is the closest.
    offsets: [i64; SYNCS],
    offsets_len: usize,
    offsets_next: usize,
    /// The samples kept for batches, written in turn; `written` counts every one written.
    ring: Box<[Entry]>,
    written: u64,
    /// How far each batch (accelerometer, gyroscope) has taken.
    taken: [u64; 2],
    /// The latest stamp given, so stamps never go back.
    last_stamp: u64,
}

impl Readings {
    fn new() -> Self {
        Self {
            layout: None,
            layout_error: None,
            pending: vec![0; PENDING_ROOM].into_boxed_slice(),
            pending_len: 0,
            pending_time: 0,
            accel: Vector3::default(),
            gyro: Vector3::default(),
            sample_at: None,
            bad_sample: false,
            offsets: [0; SYNCS],
            offsets_len: 0,
            offsets_next: 0,
            ring: vec![Entry::default(); RING].into_boxed_slice(),
            written: 0,
            taken: [0; 2],
            last_stamp: 0,
        }
    }

    /// Takes a time sync answer: the server's time `server_us` for the message that left at the
    /// host's `sent_us`.
    fn synced(&mut self, server_us: i64, sent_us: i64) {
        let Some(offset) = server_us.checked_sub(sent_us) else {
            return;
        };
        self.offsets[self.offsets_next] = offset;
        self.offsets_next = (self.offsets_next + 1) % SYNCS;
        self.offsets_len = (self.offsets_len + 1).min(SYNCS);
    }

    /// Forgets every time sync answer.
    fn forget_sync(&mut self) {
        self.offsets_len = 0;
        self.offsets_next = 0;
    }

    /// The server's clock less the host's, in µs, once a time sync has been answered.
    fn offset(&self) -> Option<i64> {
        self.offsets[..self.offsets_len].iter().copied().min()
    }

    /// A sample's stamp on the host's clock: its own NT4 time `time_us` once the clocks are
    /// synced, else the time it came. Never later than it came, never before the last stamp.
    fn stamp(&mut self, time_us: i64, came_ns: u64) -> (u64, bool) {
        let own = self.offset().and_then(|offset| {
            let host_us = time_us.checked_sub(offset)?;
            u64::try_from(host_us).ok()?.checked_mul(1_000)
        });
        let at = own.unwrap_or(came_ns).min(came_ns).max(self.last_stamp);
        self.last_stamp = at;
        (at, own.is_some())
    }

    /// Writes the samples batch `which` (0 accelerometer, 1 gyroscope) has not taken, oldest
    /// first, as records into `into`, each led by its stamp's mode when `stamped`. Samples
    /// overwritten before a batch took them are not in it. Returns the bytes written.
    fn deliver(&mut self, which: usize, into: &mut [u8], stamped: bool) -> usize {
        let len = if stamped {
            STAMPED_RECORD_LEN
        } else {
            RECORD_LEN
        };
        let oldest = self.written.saturating_sub(RING as u64);
        let taken = &mut self.taken[which];
        if *taken < oldest {
            *taken = oldest;
        }
        let mut out = Writer::new(into);
        while *taken < self.written && out.remaining() >= len {
            let entry = self.ring[(*taken % RING as u64) as usize];
            // The room was checked, so neither write can fail. Mode 0 is the sample's own time
            // (`Stamp::Model`), 1 the time it came (`Stamp::TickTime`).
            if stamped {
                let _ = out.write(&[u8::from(!entry.own_time)]);
            }
            let _ = if which == 0 {
                AccelSample {
                    at_ns: entry.at_ns,
                    value: entry.accel,
                }
                .encode(&mut out)
            } else {
                GyroSample {
                    at_ns: entry.at_ns,
                    value: entry.gyro,
                }
                .encode(&mut out)
            };
            *taken += 1;
        }
        out.len()
    }

    fn schema(&mut self, text: &[u8], settings: &Settings, now_ns: u64) {
        let found = core::str::from_utf8(text)
            .map_err(|_| "the schema is not text")
            .and_then(|text| {
                Ok((
                    schema::triad(text, &settings.accel_field)?,
                    schema::triad(text, &settings.gyro_field)?,
                ))
            });
        match found {
            Ok(layout) => {
                self.layout = Some(layout);
                self.layout_error = None;
                if self.pending_len > 0 {
                    let pending = core::mem::take(&mut self.pending_len);
                    let value = core::mem::take(&mut self.pending);
                    self.sample(&value[..pending], self.pending_time, settings, now_ns);
                    self.pending = value;
                }
            }
            Err(why) => {
                self.layout = None;
                self.layout_error = Some(why);
            }
        }
    }

    /// Takes a sample whose NT4 time is `time_us`, which came at the host's `now_ns`.
    fn sample(&mut self, value: &[u8], time_us: i64, settings: &Settings, now_ns: u64) {
        let Some((accel, gyro)) = self.layout else {
            let n = value.len().min(self.pending.len());
            self.pending[..n].copy_from_slice(&value[..n]);
            self.pending_len = n;
            self.pending_time = time_us;
            return;
        };
        let (Some(a), Some(g)) = (accel.read(value), gyro.read(value)) else {
            self.bad_sample = true;
            return;
        };
        let convert = |axes: [f64; 3], scale: f64, cal: Option<&Correction>| {
            let v = lemnos_axis_cal::apply(cal, axes.map(|x| (x * scale) as f32));
            v.iter().all(|x| x.is_finite()).then_some(Vector3 {
                x: v[0],
                y: v[1],
                z: v[2],
            })
        };
        match (
            convert(a, settings.accel_scale, settings.accel_cal.as_ref()),
            convert(g, settings.gyro_scale, settings.gyro_cal.as_ref()),
        ) {
            (Some(a), Some(g)) => {
                self.accel = a;
                self.gyro = g;
                self.sample_at = Some(now_ns);
                self.bad_sample = false;
                let (at_ns, own_time) = self.stamp(time_us, now_ns);
                self.ring[(self.written % RING as u64) as usize] = Entry {
                    at_ns,
                    own_time,
                    accel: a,
                    gyro: g,
                };
                self.written += 1;
            }
            _ => self.bad_sample = true,
        }
    }
}

/// A small generator for the WebSocket masks and key. They need only be hard to predict from
/// outside, not secret.
struct Masks(u64);

impl Masks {
    fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
        Self(seed | 1)
    }

    fn next(&mut self) -> u32 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }

    fn mask(&mut self) -> [u8; 4] {
        self.next().to_be_bytes()
    }
}

/// Opens a connection to `server`, upgrades it to NT4 and subscribes to `topic`. Blocking, each
/// step bounded by `wait`; the stream is left with reads bounded by `wait` too.
fn open(
    server: SocketAddr,
    topic: &str,
    period_ns: u64,
    wait: Duration,
    masks: &mut Masks,
    clock: &dyn HostClock,
) -> core::result::Result<Link, Lost> {
    let mut stream = TcpStream::connect_timeout(&server, wait).map_err(|e| io_lost(&e))?;
    stream.set_nodelay(true).map_err(|_| Lost::Closed)?;
    stream
        .set_read_timeout(Some(wait))
        .map_err(|_| Lost::Closed)?;
    stream
        .set_write_timeout(Some(wait))
        .map_err(|_| Lost::Closed)?;
    let mut key = [0u8; 16];
    for chunk in key.chunks_mut(4) {
        chunk.copy_from_slice(&masks.mask());
    }
    let host = server.to_string();
    stream
        .write_all(ws::request(&host, PATH, key).as_bytes())
        .map_err(|_| Lost::Closed)?;
    let mut inbuf = vec![0u8; ROOM].into_boxed_slice();
    let mut inlen = 0;
    let deadline = Instant::now() + wait;
    let head = loop {
        if let Some(end) = ws::answer_end(&inbuf[..inlen]) {
            break end;
        }
        if inlen == inbuf.len() || Instant::now() >= deadline {
            return Err(Lost::NotNt4);
        }
        match stream.read(&mut inbuf[inlen..]) {
            Ok(0) => return Err(Lost::NotNt4),
            Ok(n) => inlen += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Lost::NotNt4),
        }
    };
    if !ws::answer_ok(&inbuf[..head]) {
        return Err(Lost::NotNt4);
    }
    // Frames that came behind the answer stay for the first pump.
    inbuf.copy_within(head..inlen, 0);
    inlen -= head;
    let mut link = Link {
        stream,
        inbuf,
        inlen,
        msg: vec![0u8; ROOM].into_boxed_slice(),
        msglen: 0,
        msgop: 0,
        topic_id: None,
        schema_name: None,
        schema_id: None,
        want_schema: false,
        pinged_at: 0,
    };
    let periodic = period_ns as f64 / 1e9;
    let subscribe = format!(
        r#"[{{"method":"subscribe","params":{{"topics":["{topic}"],"subuid":1,"options":{{"periodic":{periodic},"all":true}}}}}}]"#
    );
    send(&mut link.stream, ws::TEXT, subscribe.as_bytes(), masks)?;
    let now = clock.now_ns();
    link.pinged_at = now;
    sync(&mut link.stream, now, masks)?;
    Ok(link)
}

/// Sends an NT4 time sync message: the host's time `now_ns`, which the server answers with its own.
fn sync(stream: &mut TcpStream, now_ns: u64, masks: &mut Masks) -> core::result::Result<(), Lost> {
    send(stream, ws::BINARY, &msgpack::sync(now_ns / 1_000), masks)
}

/// Sends one frame. A frame of any size goes through a buffer of its own; the steady-state frames
/// (pings, pongs) are small and use the stack.
fn send(
    stream: &mut TcpStream,
    opcode: u8,
    payload: &[u8],
    masks: &mut Masks,
) -> core::result::Result<(), Lost> {
    let mut small = [0u8; 2 + 4 + 125];
    let mask = masks.mask();
    let written = if let Some(n) = ws::encode(opcode, payload, mask, &mut small) {
        stream.write_all(&small[..n])
    } else {
        let mut big = vec![0u8; payload.len() + 14];
        let n = ws::encode(opcode, payload, mask, &mut big).ok_or(Lost::Garbled)?;
        stream.write_all(&big[..n])
    };
    written.map_err(|_| Lost::Closed)
}

/// An IMU published as an NT4 struct topic, served as `accelerometer/1` and `gyroscope/1`.
#[driver("nt4-imu", provides = [Accelerometer, Gyroscope])]
pub struct Nt4Imu {
    /// The host's clock: when a time sync leaves and when a sample comes.
    #[needs]
    clock: HostClockHandle,
    settings: Settings,
    link: Option<Link>,
    readings: Readings,
    masks: Masks,
    now_ns: u64,
    lost: Option<Lost>,
    retry_at: u64,
    backoff: u64,
    location: String,
}

impl Nt4Imu {
    /// Reads what the server has sent and takes every whole frame. Returns when nothing more is
    /// there to read, or after `reads` reads: a server that never pauses still lets the caller go
    /// on.
    fn pump(&mut self, reads: usize) -> core::result::Result<(), Lost> {
        let Some(link) = self.link.as_mut() else {
            return Ok(());
        };
        for _ in 0..reads {
            match link.stream.read(&mut link.inbuf[link.inlen..]) {
                Ok(0) => return Err(Lost::Closed),
                Ok(n) => {
                    link.inlen += n;
                    take_frames(
                        link,
                        &mut self.readings,
                        &self.settings,
                        &mut self.masks,
                        self.clock.now_ns(),
                    )?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => return Err(Lost::Closed),
            }
        }
        if core::mem::take(&mut link.want_schema)
            && let Some(name) = &link.schema_name
        {
            let subscribe = format!(
                r#"[{{"method":"subscribe","params":{{"topics":["{name}"],"subuid":2,"options":{{}}}}}}]"#
            );
            send(
                &mut link.stream,
                ws::TEXT,
                subscribe.as_bytes(),
                &mut self.masks,
            )?;
        }
        Ok(())
    }

    fn drop_link(&mut self, why: Lost) {
        self.link = None;
        // A server that comes back may count its time from somewhere else.
        self.readings.forget_sync();
        self.lost = Some(why);
        self.backoff = if self.backoff == 0 {
            BACKOFF_FIRST_NS
        } else {
            (self.backoff * 2).min(BACKOFF_MAX_NS)
        };
        self.retry_at = self.now_ns.saturating_add(self.backoff);
    }

    /// A batch for `which` (0 accelerometer, 1 gyroscope); see [`Readings::deliver`].
    fn batch(&mut self, which: usize, into: &mut [u8], stamped: bool) -> Result<usize> {
        if self.readings.layout_error.is_some() {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(self.readings.deliver(which, into, stamped))
    }

    fn fresh(&self) -> Result<()> {
        if self.readings.layout_error.is_some() {
            return Err(Status::NOT_SUPPORTED);
        }
        match self.readings.sample_at {
            Some(at) if self.now_ns.saturating_sub(at) <= self.settings.stale_ns => Ok(()),
            _ => Err(Status::TIMED_OUT),
        }
    }
}

/// Takes every whole frame at the front of `link.inbuf`.
fn take_frames(
    link: &mut Link,
    readings: &mut Readings,
    settings: &Settings,
    masks: &mut Masks,
    now_ns: u64,
) -> core::result::Result<(), Lost> {
    let mut at = 0;
    loop {
        let parsed = ws::parse(&link.inbuf[at..link.inlen], ROOM).map_err(|_| Lost::Garbled)?;
        let Some((frame, used)) = parsed else { break };
        match frame.opcode {
            ws::TEXT | ws::BINARY if frame.fin && link.msglen == 0 => message(
                frame.opcode,
                frame.payload,
                &mut link.topic_id,
                &mut link.schema_name,
                &mut link.schema_id,
                &mut link.want_schema,
                readings,
                settings,
                now_ns,
            )?,
            ws::TEXT | ws::BINARY | ws::CONTINUATION => {
                if frame.opcode != ws::CONTINUATION {
                    if link.msglen != 0 {
                        return Err(Lost::Garbled);
                    }
                    link.msgop = frame.opcode;
                } else if link.msgop == 0 {
                    return Err(Lost::Garbled);
                }
                let end = link.msglen + frame.payload.len();
                link.msg
                    .get_mut(link.msglen..end)
                    .ok_or(Lost::Garbled)?
                    .copy_from_slice(frame.payload);
                link.msglen = end;
                if frame.fin {
                    let len = core::mem::take(&mut link.msglen);
                    let op = core::mem::take(&mut link.msgop);
                    message(
                        op,
                        &link.msg[..len],
                        &mut link.topic_id,
                        &mut link.schema_name,
                        &mut link.schema_id,
                        &mut link.want_schema,
                        readings,
                        settings,
                        now_ns,
                    )?;
                }
            }
            ws::PING => send(&mut link.stream, ws::PONG, frame.payload, masks)?,
            ws::CLOSE => return Err(Lost::Closed),
            _ => {}
        }
        at += used;
    }
    link.inbuf.copy_within(at..link.inlen, 0);
    link.inlen -= at;
    if link.inlen == link.inbuf.len() {
        return Err(Lost::Garbled);
    }
    Ok(())
}

/// Takes one whole message: control messages (text) or values (binary).
#[allow(clippy::too_many_arguments)]
fn message(
    opcode: u8,
    payload: &[u8],
    topic_id: &mut Option<i64>,
    schema_name: &mut Option<String>,
    schema_id: &mut Option<i64>,
    want_schema: &mut bool,
    readings: &mut Readings,
    settings: &Settings,
    now_ns: u64,
) -> core::result::Result<(), Lost> {
    if opcode == ws::TEXT {
        return json::messages(payload, |m| match m.method {
            b"announce" => {
                if m.name.is_some_and(|n| json::same(n, &settings.topic)) {
                    *topic_id = m.id;
                    let name =
                        m.ty.and_then(json::unescape)
                            .filter(|ty| ty.starts_with("struct:") && plain(ty))
                            .map(|ty| format!("/.schema/{ty}"));
                    if name.is_none() {
                        readings.layout_error = Some("the topic is not a struct");
                    }
                    if name != *schema_name {
                        *schema_id = None;
                        *want_schema = name.is_some();
                        *schema_name = name;
                    }
                } else if m
                    .name
                    .is_some_and(|n| schema_name.as_deref().is_some_and(|s| json::same(n, s)))
                {
                    *schema_id = m.id;
                }
            }
            b"unannounce" => {
                if m.id.is_some() && m.id == *topic_id {
                    *topic_id = None;
                }
                if m.id.is_some() && m.id == *schema_id {
                    *schema_id = None;
                }
            }
            _ => {}
        })
        .map_err(|_| Lost::Garbled);
    }
    let mut r = msgpack::Reader::new(payload);
    while !r.done() {
        let bad = |_| Lost::Garbled;
        if r.array().map_err(bad)? != 4 {
            return Err(Lost::Garbled);
        }
        let msgpack::Value::Int(id) = r.value().map_err(bad)? else {
            return Err(Lost::Garbled);
        };
        let msgpack::Value::Int(time) = r.value().map_err(bad)? else {
            return Err(Lost::Garbled);
        };
        let _ty = r.value().map_err(bad)?;
        let value = r.value().map_err(bad)?;
        if id == SYNC_ID {
            if let msgpack::Value::Int(sent) = value {
                readings.synced(time, sent);
            }
            continue;
        }
        let msgpack::Value::Bytes(bytes) = value else {
            continue;
        };
        if Some(id) == *topic_id {
            readings.sample(bytes, time, settings, now_ns);
        } else if Some(id) == *schema_id {
            readings.schema(bytes, settings, now_ns);
        }
    }
    Ok(())
}

impl Lifecycle for Nt4Imu {
    type Needs = Nt4ImuNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;
    /// The tick reads what the server sent, pings it, and reconnects.
    const TICKS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        calibration(cfg, Sensor::Accel)?;
        calibration(cfg, Sensor::Gyro)?;
        if let Some(server) = cfg.str("server")
            && server.parse::<SocketAddr>().is_err()
        {
            return Err(ConfigError::new(
                "server",
                "must be an IP address and port, such as 127.0.0.1:5810",
            ));
        }
        for key in ["topic", "accel_field", "gyro_field"] {
            if let Some(text) = cfg.str(key)
                && !plain(text)
            {
                return Err(ConfigError::new(
                    key,
                    "must not be empty or hold a quote, backslash or control character",
                ));
            }
        }
        if let Some(unit) = cfg.str("accel_unit")
            && accel_scale(unit).is_none()
        {
            return Err(ConfigError::new("accel_unit", "must be g or m/s2"));
        }
        if let Some(unit) = cfg.str("gyro_unit")
            && gyro_scale(unit).is_none()
        {
            return Err(ConfigError::new("gyro_unit", "must be deg/s or rad/s"));
        }
        if let Some(ms) = cfg.int("period_ms")
            && !(1..=1000).contains(&ms)
        {
            return Err(ConfigError::new("period_ms", "must be 1 to 1000"));
        }
        if let Some(ms) = cfg.int("stale_ms")
            && !(10..=10_000).contains(&ms)
        {
            return Err(ConfigError::new("stale_ms", "must be 10 to 10000"));
        }
        Ok(())
    }

    fn start(needs: Nt4ImuNeeds, cfg: &Config<'_>) -> Result<Self> {
        // Checked by check_config.
        let settings = Settings::from(cfg).ok_or(Status::INVALID_ARGUMENT)?;
        let mut masks = Masks::new();
        let link = match open(
            settings.server,
            &settings.topic,
            settings.period_ns,
            START_WAIT,
            &mut masks,
            &*needs.clock,
        ) {
            Ok(link) => link,
            Err(Lost::NoServer) => {
                let (status, kind) = Lost::NoServer.refusal();
                return Err(cfg.refuse(
                    status,
                    kind,
                    format_args!("no NT4 server at {}", settings.server),
                ));
            }
            Err(why) => {
                let (status, kind) = why.refusal();
                return Err(cfg.refuse(
                    status,
                    kind,
                    format_args!("NT4 server at {}: {}", settings.server, why.words()),
                ));
            }
        };
        let location = format!("nt4://{}{}", settings.server, settings.topic);
        let mut imu = Self {
            clock: needs.clock,
            settings,
            link: Some(link),
            readings: Readings::new(),
            masks,
            now_ns: 0,
            lost: None,
            retry_at: 0,
            backoff: 0,
            location,
        };
        // Short reads while waiting, so the wait ends soon after the announce comes.
        if let Some(link) = imu.link.as_mut() {
            link.stream
                .set_read_timeout(Some(Duration::from_millis(20)))
                .map_err(|_| Status::IO)?;
        }
        let deadline = Instant::now() + START_WAIT;
        while imu.link.as_ref().is_some_and(|l| l.topic_id.is_none()) && Instant::now() < deadline {
            if let Err(why) = imu.pump(1) {
                return Err(cfg.refuse(
                    Status::IO,
                    RefusalKind::Failed,
                    format_args!("NT4 server at {}: {}", imu.settings.server, why.words()),
                ));
            }
        }
        if imu.link.as_ref().is_none_or(|l| l.topic_id.is_none()) {
            return Err(cfg.refuse(
                Status::NO_DEVICE,
                RefusalKind::Absent,
                format_args!(
                    "no topic {} on the NT4 server at {}",
                    imu.settings.topic, imu.settings.server
                ),
            ));
        }
        if let Some(why) = imu.readings.layout_error {
            return Err(cfg.refuse(
                Status::NOT_SUPPORTED,
                RefusalKind::Failed,
                format_args!("topic {}: {why}", imu.settings.topic),
            ));
        }
        if let Some(link) = imu.link.as_mut() {
            link.stream.set_nonblocking(true).map_err(|_| Status::IO)?;
        }
        Ok(imu)
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        for (name, field) in [("accel_x", "x"), ("accel_y", "y"), ("accel_z", "z")] {
            out.add(
                Item::value(name, ACCEL_READ)
                    .unit(Unit::MetrePerSecondSquared, 0)
                    .field(field)
                    .group("acceleration")
                    .reading(Reading::ThreeAxes),
            );
        }
        for (name, field) in [("gyro_x", "x"), ("gyro_y", "y"), ("gyro_z", "z")] {
            out.add(
                Item::value(name, GYRO_READ)
                    .unit(Unit::RadianPerSecond, 0)
                    .field(field)
                    .group("angular_rate")
                    .reading(Reading::ThreeAxes),
            );
        }
    }

    fn health(&self) -> Health {
        if let Some(why) = self.lost {
            return Health::Failed(why.words());
        }
        if let Some(why) = self.readings.layout_error {
            return Health::Failed(why);
        }
        if self.readings.bad_sample {
            return Health::Degraded("a sample was too short or not finite, and was dropped");
        }
        if self.fresh().is_err() {
            return Health::Degraded("no sample from the topic within stale_ms");
        }
        Health::Ok
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        self.now_ns = now_ns;
        if self.link.is_none() {
            if now_ns < self.retry_at {
                return Some(self.retry_at);
            }
            match open(
                self.settings.server,
                &self.settings.topic,
                self.settings.period_ns,
                TICK_WAIT,
                &mut self.masks,
                &*self.clock,
            ) {
                Ok(link) => match link.stream.set_nonblocking(true) {
                    Ok(()) => {
                        self.link = Some(link);
                        self.lost = None;
                        self.backoff = 0;
                    }
                    Err(_) => {
                        self.drop_link(Lost::Closed);
                        return Some(self.retry_at);
                    }
                },
                Err(why) => {
                    self.drop_link(why);
                    return Some(self.retry_at);
                }
            }
        }
        if let Err(why) = self.pump(TICK_READS) {
            self.drop_link(why);
            return Some(self.retry_at);
        }
        if let Some(link) = self.link.as_mut() {
            let now = self.clock.now_ns();
            if now.saturating_sub(link.pinged_at) >= PING_NS {
                link.pinged_at = now;
                let sent = send(&mut link.stream, ws::PING, &[], &mut self.masks)
                    .and_then(|()| sync(&mut link.stream, now, &mut self.masks));
                if let Err(why) = sent {
                    self.drop_link(why);
                    return Some(self.retry_at);
                }
            }
        }
        Some(now_ns.saturating_add(self.settings.period_ns))
    }
}

impl Accelerometer for Nt4Imu {
    fn read(&mut self) -> Result<Vector3> {
        self.fresh().map(|()| self.readings.accel)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        self.batch(0, into, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        self.batch(0, into, true)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.settings.accel_cal.as_ref()))
    }
}

impl Gyroscope for Nt4Imu {
    fn read(&mut self) -> Result<Vector3> {
        self.fresh().map(|()| self.readings.gyro)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        self.batch(1, into, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        self.batch(1, into, true)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.settings.gyro_cal.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Lost, RefusalKind, Status, io_lost};
    use std::io;

    /// A unit that does not allow `AF_INET` makes the socket call fail with `EAFNOSUPPORT`: the
    /// bind is refused as failed with `NOT_PERMITTED`, and the reason names the cause.
    #[test]
    fn a_blocked_internet_socket_refuses_the_bind_and_says_why() {
        for error in [
            io::Error::from_raw_os_error(libc::EAFNOSUPPORT),
            io::Error::from_raw_os_error(libc::EPERM),
            io::Error::from_raw_os_error(libc::EACCES),
        ] {
            let why = io_lost(&error);
            assert_eq!(why, Lost::Blocked, "{error}");
            assert_eq!(why.refusal(), (Status::NOT_PERMITTED, RefusalKind::Failed));
        }
        let words = Lost::Blocked.words();
        assert!(
            words.contains("address family not supported by protocol"),
            "{words}"
        );
        assert!(words.contains("AF_INET"), "{words}");
        // The other causes keep their refusals.
        assert_eq!(
            io_lost(&io::Error::from(io::ErrorKind::ConnectionRefused)).refusal(),
            (Status::NO_DEVICE, RefusalKind::Absent)
        );
        assert_eq!(
            io_lost(&io::Error::from(io::ErrorKind::ConnectionReset)).refusal(),
            (Status::IO, RefusalKind::Failed)
        );
    }
}
