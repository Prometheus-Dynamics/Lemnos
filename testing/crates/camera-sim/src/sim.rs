//! An instance of the simulated camera chain, in process: [`Sim`], made by [`SimBuilder`].
//!
//! [`Sim::builder`] starts `lemnosd`'s `Service` on a unix socket in a temporary directory, over a
//! simulated board that carries the reference board's sensor, power switch and receiver, and with
//! [`SimBuilder::pisp`] its front end and back end, on blocks of the instance's own. The instance's state is its own: its sensor bus, clock, sensor-start
//! queue, receiver switches and lock-step frame log. Two instances in one process share none of
//! it, and their daemons' drivers find their own chain by the board's name, which the builder makes
//! unique.
//!
//! What a client does with the socket is what a board's client does: [`Sim::consumer`] opens the
//! sensor and the receiver and their `frames` stream, the way the chain proof does.
//!
//! Paced ([`Pace::Real`]) frames fall on the sensor's frame period, from the start of the receiver, on
//! the host's `CLOCK_MONOTONIC` or on a clock the test injects ([`ClockSource::Injected`],
//! [`Sim::advance_to`]). Lock-step ([`Pace::Lockstep`]) frames are made one per [`Consumer::next`],
//! with the controls that [`Sim::post`] names for each frame.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lemnos_client::{Client, FrameStart, FrameStream, HeldFrame, Next, RemoteCaller, Waited};
use lemnos_contract_camera_receiver::{CameraReceiver, Counters, Packing};
use lemnos_contract_camera_sensor::{CameraSensor, Controls};
use lemnos_core::{Bound, Status};

use lemnos_linux_stream::LinuxStreams;
use lemnosd::{Config, Service};

use crate::chain::{Chain, Control, Home, Meta, Pace, Registration, SensorFault};
use crate::codec::CodecJob;
use crate::k230isp::K230Job;
use crate::rkisp::RkispJob;
use crate::scene::{self, Scene};
use crate::synth::{Codes, SettingValue, SynthSensor, SynthState};
use crate::{Model, SimBuffers, chain_board, instance_drivers};

const REFERENCE_BOARD: &str = include_str!("../../../boards/reference.toml");

/// The largest exposure a control may ask for, in microseconds.
pub const MAX_EXPOSURE_US: u32 = 100_000;
/// The largest gain a control may ask for, in thousandths (16x).
pub const MAX_GAIN_MILLI: u32 = 16_000;

static NEXT: AtomicU64 = AtomicU64::new(1);

/// Where an instance's frame clock comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockSource {
    /// The daemon's tick: `CLOCK_MONOTONIC`.
    Monotonic,
    /// The test's clock: it moves only when [`Sim::advance_to`] moves it.
    Injected,
}

/// Where an instance's buffers come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    /// The host's dma-heap, when it has one that works. [`SimBuilder::start`] fails without one.
    DmaHeap,
    /// Sealed memfds, which can be read and written with `pread` (any host).
    Memfd,
}

/// Why a control was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The frame has been granted already: the control would land late.
    Late,
    /// The value is out of range.
    Value,
}

/// Which simulated ISP block an instance carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Isp {
    None,
    Pisp,
    K230,
    Rk(lemnos_driver_rkisp::Generation),
}

/// A builder for one instance. The defaults: paced on the host clock, dma-heap buffers if the host
/// has them (else memfds), the pattern scene, the reference sensor model.
#[derive(Clone)]
pub struct SimBuilder {
    pace: Pace,
    clock: ClockSource,
    memory: Memory,
    scene: Scene,
    model: Model,
    auto_off_after: Option<u32>,
    synth: Vec<SynthSensor>,
    isp: Isp,
    shared_back_end: bool,
    vary_bytes: bool,
    receiver_buffers: Option<u32>,
    /// Extra unlinked receivers prepended before the linked cameras (`unlinked0-receiver`, ...),
    /// each with an optional `CameraReceiver::source` value.
    unlinked_receivers: Vec<Option<String>>,
    /// Override `cam0-sensor`'s driver name (e.g. `"ov9282"` instead of `"ov9782"`).
    sensor_driver: Option<String>,
    /// Include the simulated `image.scaler/1` device (`scaler0`).
    scaler: bool,
    /// Include the simulated `codec.block/1` device (`codec`).
    codec: bool,
}

impl Default for SimBuilder {
    fn default() -> Self {
        Self {
            pace: Pace::Real,
            clock: ClockSource::Monotonic,
            memory: Memory::Memfd,
            scene: Scene::Pattern,
            model: Model::B1,
            auto_off_after: None,
            synth: Vec::new(),
            isp: Isp::None,
            shared_back_end: false,
            vary_bytes: false,
            receiver_buffers: None,
            unlinked_receivers: Vec::new(),
            sensor_driver: None,
            scaler: false,
            codec: false,
        }
    }
}

impl SimBuilder {
    /// Override `cam0-sensor`'s driver name (default: `"ov9782"`).
    #[must_use]
    pub fn sensor_driver(mut self, driver: impl Into<String>) -> Self {
        self.sensor_driver = Some(driver.into());
        self
    }
    /// How the receiver makes its frames.
    #[must_use]
    pub fn pace(mut self, pace: Pace) -> Self {
        self.pace = pace;
        self
    }

    /// Where the frame clock comes from.
    #[must_use]
    pub fn clock(mut self, clock: ClockSource) -> Self {
        self.clock = clock;
        self
    }

    /// Where the buffers come from.
    #[must_use]
    pub fn memory(mut self, memory: Memory) -> Self {
        self.memory = memory;
        self
    }

    /// How many buffers each receiver's frame stream has, as a board's `buffers` setting for the
    /// stream says: every camera's receiver. Left unset, the reference board's 8. The host checks it
    /// as it checks a board file's, so a count the stream cannot have fails [`SimBuilder::start`].
    #[must_use]
    pub fn receiver_buffers(mut self, buffers: u32) -> Self {
        self.receiver_buffers = Some(buffers);
        self
    }

    /// What the frames show (lock-step frames; paced frames carry their identity's bytes).
    #[must_use]
    pub fn scene(mut self, scene: Scene) -> Self {
        self.scene = scene;
        self
    }

    /// The sensor model.
    #[must_use]
    pub fn model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Adds a synthetic camera ([`crate::synth`]): the first is `cam0`, the next `cam1`, and so on,
    /// each a `synth-sensor` (`camN-sensor`) linked to its own receiver (`camN-receiver`). With any,
    /// the instance has no register sensor and no power switch, and its frames are the synthetic
    /// cameras' scenes at the codes in force on each frame, in every pace.
    #[must_use]
    pub fn synth(mut self, sensor: SynthSensor) -> Self {
        self.synth.push(sensor);
        self
    }

    /// Puts the PiSP blocks in the instance: each camera's receiver links its own front end
    /// (`camN-fe`), and `cam0-fe` links the back end (`cam0-isp`), which lends its `output0`, as on
    /// the reference board. The other cameras' front ends link nothing. The blocks are the
    /// instance's own ([`crate::pisp`]): two instances share none.
    #[must_use]
    pub fn pisp(mut self) -> Self {
        self.isp = Isp::Pisp;
        self
    }

    /// Puts the real `k230isp` driver (`cam0-isp`) in the instance over a simulated K230 ISP8000
    /// block of the instance's own ([`crate::k230isp`]): two instances share no state.
    ///
    /// With [`Memory::Memfd`] (the default) its `config` and `statistics` streams use shared
    /// memory; with [`Memory::DmaHeap`] both streams use `memory = "dma-buf"` from the host's
    /// system dma-heap.
    #[must_use]
    pub fn k230isp(mut self) -> Self {
        self.isp = Isp::K230;
        self
    }

    /// Puts the real `rkisp` driver (`cam0-isp`) for `generation` in the instance over a simulated
    /// Rockchip ISP block of the instance's own ([`crate::rkisp`]): two instances share no state.
    ///
    /// With [`Memory::Memfd`] (the default) its `config`, `statistics`, `output0` and `output1`
    /// streams use shared memory; with [`Memory::DmaHeap`] all four streams use `memory = "dma-buf"`
    /// from the host's system dma-heap.
    #[must_use]
    pub fn rkisp(mut self, generation: lemnos_driver_rkisp::Generation) -> Self {
        self.isp = Isp::Rk(generation);
        self
    }

    /// Adds the simulated `image.scaler/1` device (`scaler0`) to the instance, honoring
    /// [`SimBuilder::memory`].
    #[must_use]
    pub fn scaler(mut self) -> Self {
        self.scaler = true;
        self
    }

    /// Adds the simulated `codec.block/1` device (`codec`) to the instance, honoring
    /// [`SimBuilder::memory`]. Its state lives on this instance's chain; two instances share none.
    #[must_use]
    pub fn codec(mut self) -> Self {
        self.codec = true;
        self
    }

    /// With [`SimBuilder::pisp`] and more than one synthetic camera: every front end links the one
    /// back end, which lends from each, `camN-fe` as source N (camera.isp/1 `lent_source`). More
    /// than 4 is refused at the back end's bind, as on a board.
    #[must_use]
    pub fn shared_back_end(mut self) -> Self {
        self.shared_back_end = true;
        self
    }

    /// Each receiver's frame `n` carries `height - (n mod 4)` lines, so its bytes differ from the
    /// buffer's size three frames in four (the receiver's `vary_bytes` setting, [`crate::VARY_LINES`]).
    #[must_use]
    pub fn vary_bytes(mut self) -> Self {
        self.vary_bytes = true;
        self
    }

    /// The receiver's `auto_off_after`: the failed attempts in a row before the host turns it off.
    #[must_use]
    pub fn auto_off_after(mut self, attempts: u32) -> Self {
        self.auto_off_after = Some(attempts);
        self
    }

    /// Prepends an unlinked receiver (`unlinkedN-receiver`) ahead of the linked cameras, with no
    /// sensor linking to it and `source` answering `NOT_SUPPORTED`, so a consumer that blindly
    /// picks the first receiver is caught.
    #[must_use]
    pub fn unlinked_receiver(mut self) -> Self {
        self.unlinked_receivers.push(None);
        self
    }

    /// Like [`SimBuilder::unlinked_receiver`], with `CameraReceiver::source` answering `source`
    /// (`""` for nothing wired).
    #[must_use]
    pub fn unlinked_receiver_with_source(mut self, source: impl Into<String>) -> Self {
        self.unlinked_receivers.push(Some(source.into()));
        self
    }

    /// Starts the instance: the service on a socket in a new temporary directory.
    ///
    /// # Errors
    /// The buffers cannot be had (`Memory::DmaHeap` on a host without one), the directory cannot be
    /// made, or the service does not start.
    pub fn start(self) -> Result<Sim, String> {
        let buffers = match self.memory {
            Memory::Memfd => SimBuffers::memfd(),
            Memory::DmaHeap => SimBuffers::dma_heap()
                .ok_or_else(|| "this host has no usable dma-heap".to_string())?,
        };
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let name = format!("camera-sim-{}-{n}", std::process::id());

        let chain = Arc::new(Chain::instance(self.model));
        match self.sensor_driver.as_deref() {
            Some("ov9282") => {
                chain.with_world(|w| {
                    if let Some(target) = w
                        .buses
                        .get_mut("i2c-10")
                        .and_then(|bus| bus.targets.get_mut(&0x60))
                    {
                        target.regs.insert(0x300a, 0x92);
                        target.regs.insert(0x300b, 0x81);
                    }
                });
            }
            Some("ov4688") => {
                chain.with_world(|w| {
                    if let Some(target) = w
                        .buses
                        .get_mut("i2c-10")
                        .and_then(|bus| bus.targets.get_mut(&0x60))
                    {
                        target.regs.insert(0x300a, 0x46);
                        target.regs.insert(0x300b, 0x88);
                        target.regs.insert(0x380c, 0x0a);
                        target.regs.insert(0x380d, 0x0e);
                        target.regs.insert(0x380e, 0x06);
                        target.regs.insert(0x380f, 0x12);
                    }
                });
            }
            _ => {}
        }
        chain.set_pace(self.pace);
        chain.set_injected(self.clock == ClockSource::Injected);
        *chain.scene() = self.scene;
        {
            let mut lock = chain.lock();
            lock.exposure_us = scene::REFERENCE_EXPOSURE_US;
            lock.gain_milli = scene::REFERENCE_GAIN_MILLI;
        }

        let mut board = chain_board(REFERENCE_BOARD)?;
        board.board.id = name.clone();
        match self.isp {
            Isp::None => {}
            Isp::Pisp => {
                if !crate::pisp::install() {
                    return Err(
                        "another simulated PiSP block was installed in this process".to_string()
                    );
                }
            }
            Isp::K230 => {
                if !crate::k230isp::install() {
                    return Err(
                        "another simulated K230 ISP block was installed in this process"
                            .to_string(),
                    );
                }
            }
            Isp::Rk(_) => {
                if !crate::rkisp::install() {
                    return Err(
                        "another simulated rkisp block was installed in this process".to_string(),
                    );
                }
            }
        }
        // The instance's board: the sensor, the power switch and the receiver, and with `pisp` the
        // front end and back end. Without `pisp` the receiver's link is left out, and the back
        // end's hardware with it. For `k230isp` and `rkisp`, `cam0-isp` is added below.
        let pisp = self.isp == Isp::Pisp;
        board.devices.retain(|d| {
            matches!(
                d.id.as_str(),
                "cam0-power" | "cam0-sensor" | "cam0-receiver"
            ) || (pisp && matches!(d.id.as_str(), "cam0-fe" | "cam0-isp"))
        });
        for device in &mut board.devices {
            if device.id == "cam0-sensor"
                && let Some(driver) = &self.sensor_driver
            {
                device.driver.clone_from(driver);
                if driver == "ov4688" {
                    device
                        .config
                        .insert("address".into(), toml::Value::Integer(0x60));
                }
            }
            if device.id == "cam0-receiver" {
                if !pisp {
                    device.link = None;
                }
                if self.sensor_driver.as_deref() == Some("ov4688")
                    && let Some(frames) = device.streams.get_mut("frames")
                {
                    // 2688x1520 packed RAW10: stride 3360 * 1520 = 5_107_200 bytes.
                    frames.buffer_bytes = frames.buffer_bytes.max(3360 * 1520);
                }
                device.auto_off_after = self.auto_off_after;
                if self.vary_bytes {
                    device
                        .config
                        .insert("vary_bytes".into(), toml::Value::Boolean(true));
                }
            }
        }
        if !pisp {
            board.hardware.retain(|h| h.controller != "pisp-be");
        }
        match self.isp {
            Isp::K230 => board.devices.push(k230isp_device(self.memory)?),
            Isp::Rk(generation) => board.devices.push(rkisp_device(generation, self.memory)?),
            Isp::None | Isp::Pisp => {}
        }
        let receiver_template = board
            .devices
            .iter()
            .find(|d| d.id == "cam0-receiver")
            .cloned()
            .ok_or("the reference board has no cam0-receiver")?;
        if !self.synth.is_empty() {
            synth_devices(
                &mut board,
                &chain,
                self.synth,
                self.isp,
                self.shared_back_end,
            )?;
        }
        if !self.unlinked_receivers.is_empty() {
            let mut leading = Vec::with_capacity(self.unlinked_receivers.len());
            for (n, source) in self.unlinked_receivers.into_iter().enumerate() {
                let mut r = receiver_template.clone();
                r.id = format!("unlinked{n}-receiver");
                r.link = None;
                r.config.insert(
                    "device".into(),
                    toml::Value::String(format!("sim-unlinked{n}")),
                );
                if let Some(source) = source {
                    r.config
                        .insert("source".into(), toml::Value::String(source));
                }
                leading.push(r);
            }
            leading.append(&mut board.devices);
            board.devices = leading;
        }
        // Every receiver's frame stream, the reference one and each synthetic camera's copy.
        if let Some(buffers) = self.receiver_buffers {
            for device in &mut board.devices {
                if device.driver == "rp1-csi2"
                    && let Some(frames) = device.streams.get_mut("frames")
                {
                    frames.buffers = buffers;
                    if !frames.is_valid() {
                        return Err(format!(
                            "receiver_buffers {buffers}: {}'s frame stream can't have that many",
                            device.id
                        ));
                    }
                }
            }
        }
        if self.scaler {
            board.devices.push(scaler_device(self.memory)?);
        }
        if self.codec {
            board.devices.push(codec_device(self.memory)?);
        }
        // The test's control of the instance over its socket (`sim.camera/1`).
        board.devices.push(
            toml::from_str("id = \"sim-control\"\ndriver = \"camera-sim-control\"\n")
                .map_err(|e| format!("the sim-control device: {e}"))?,
        );
        chain
            .dma_buf
            .store(self.memory == Memory::DmaHeap, Ordering::SeqCst);

        // The directory is made only once nothing before the service can refuse, and goes with a
        // service that does not start: a refused instance leaves nothing behind.
        let dir = std::env::temp_dir().join(format!("cs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let socket = dir.join("lemnosd.sock");
        let registration: Registration = Home::register(&name, chain.clone());
        let lines = lemnos_sim::SimBoard::new();
        lines.add_line("gpio:pinctrl-rp1:34");
        let backend = crate::Board::on(Home::Own(chain.clone()), lines);
        let mut drivers = if pisp {
            crate::drivers()
        } else {
            instance_drivers()
        };
        match self.isp {
            Isp::K230 => drivers.push(lemnos_host::entry::<lemnos_driver_k230isp::K230Isp>()),
            Isp::Rk(_) => drivers.push(lemnos_host::entry::<lemnos_driver_rkisp::Rkisp>()),
            Isp::None | Isp::Pisp => {}
        }
        let service = Service::start_with_buffers(
            Config {
                socket: socket.clone(),
                name,
                board,
                drivers,
                backend: Box::new(backend),
                options: lemnos_test_options::options(),
            },
            Arc::new(buffers),
        )
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&dir);
            e.to_string()
        })?;
        Ok(Sim {
            chain,
            socket,
            dir,
            service: Some(service),
            _registration: registration,
        })
    }
}

/// A running instance. Dropping it stops its service and removes its directory.
pub struct Sim {
    chain: Arc<Chain>,
    socket: PathBuf,
    dir: PathBuf,
    service: Option<Service>,
    _registration: Registration,
}

impl Sim {
    /// A builder for an instance.
    #[must_use]
    pub fn builder() -> SimBuilder {
        SimBuilder::default()
    }

    /// The service's socket. Clients connect to it as they do to a board's daemon.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Stops the daemon as a stop signal does (`Service::stop`), with every client still
    /// connected: for a test of what a consumer sees when the daemon goes. The sim's own state
    /// stays; nothing can connect again.
    pub fn stop_daemon(&mut self) {
        if let Some(service) = self.service.take() {
            service.stop();
        }
    }

    /// The sensor's frame period, from its registers (ns).
    #[must_use]
    pub fn period_ns(&self) -> u64 {
        self.chain.period_ns()
    }

    /// The clock the instance reads (ns): the injected one, or the instance's own sim time.
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        self.chain.clock.now()
    }

    /// Writes the instance's clock to a file at `path` from now on, for a program that reads the
    /// sim clock (the chain proof's `--clock-file`).
    ///
    /// # Errors
    /// The file cannot be made.
    pub fn install_clock_file(&self, path: &Path) -> std::io::Result<()> {
        self.chain.clock.install_file(path)
    }

    /// Moves the injected clock to `ns` (a time not later than now changes nothing). A paced
    /// receiver makes every frame that has fallen due by then, in one tick.
    pub fn advance_to(&self, ns: u64) {
        self.chain.clock.advance_to(ns);
    }

    /// Whether the sensor is streaming (its mode-select register is set).
    #[must_use]
    pub fn streaming(&self) -> bool {
        self.chain.with_world(|w| w.streaming)
    }

    /// The switches these methods act on: the first synthetic camera's when the instance has one
    /// (each camera has its own, see [`crate::chain::Chain::faults_of`]), else the register sensor's.
    fn switches(&self) -> crate::chain::FaultsGuard<'_> {
        let camera = self.chain.cameras().into_iter().next();
        self.chain.faults_of(camera.as_deref())
    }

    /// Sets the sensor fault. Either stays until [`clear_sensor_fault`](Self::clear_sensor_fault):
    /// [`SensorFault::Failed`] keeps the sensor bound and failing; [`SensorFault::Gone`] has the host
    /// bind it again, and every bind fails until the fault is cleared.
    pub fn sensor_fault(&self, fault: SensorFault) {
        self.switches().sensor = Some(fault);
    }

    /// Clears the sensor fault.
    pub fn clear_sensor_fault(&self) {
        self.switches().sensor = None;
    }

    /// The receiver's next `n` starts are refused with `IO`.
    pub fn refuse_receiver_starts(&self, n: u32) {
        self.switches().refusals = n;
    }

    /// The receiver makes no frames while this is on, and raises no fault. Turning it on forgets
    /// the first frame left unmade by an earlier silence; turning it off keeps it.
    pub fn receiver_silent(&self, on: bool) {
        let mut faults = self.switches();
        if on && !faults.silent {
            faults.first_unmade = None;
        }
        faults.silent = on;
    }

    /// The receiver is held up by its consumer while this is on: it makes no frames and reports
    /// [`lemnos_core::Health::Held`], so the host reads the stall as the consumer's
    /// ([`lemnos_client::ProducerState::HeldByConsumer`]), as a receiver whose consumer holds every
    /// buffer past the driver's bound. Off, frames go on. The first frame left unmade is kept as for
    /// [`receiver_silent`](Self::receiver_silent).
    pub fn receiver_held(&self, on: bool) {
        let mut faults = self.switches();
        if on && !faults.held && !faults.silent {
            faults.first_unmade = None;
        }
        faults.held = on;
    }

    /// The first frame the receiver did not make while silent, if it has been silent.
    #[must_use]
    pub fn first_unmade(&self) -> Option<u64> {
        self.switches().first_unmade
    }

    /// The receiver is gone for good: it reports [`lemnos_core::Health::Gone`] with `reason`.
    pub fn receiver_gone(&self, reason: &'static str) {
        self.switches().gone = Some(reason);
    }

    /// How many times the receiver has reported itself gone to the host.
    #[must_use]
    pub fn gone_reports(&self) -> u64 {
        self.switches().gone_reports
    }

    /// The receiver's next tick ends its consumer (`fault_consumer`).
    pub fn fault_consumer(&self) {
        self.switches().consumer = true;
    }

    /// Each frame takes the receiver this much longer to draw, as on a busy machine.
    pub fn receiver_slow(&self, by: Duration) {
        self.switches().slow = by;
    }

    /// Grants one frame: the receiver makes the next frame when a buffer is free. Lock-step only.
    /// [`Consumer::next`] grants for you; a test that drives the sensor itself uses this.
    ///
    /// # Errors
    /// The instance is not in lock-step.
    pub fn grant(&self) -> Result<u64, String> {
        if self.chain.pace() != Pace::Lockstep {
            return Err("grant needs the lock-step pace".to_string());
        }
        Ok(self.chain.grant())
    }

    /// Whether a granted frame is still waiting for the receiver to take it (lock-step). A test
    /// that counts the starts a fault took waits for this to clear between grants.
    #[must_use]
    pub fn grant_waiting(&self) -> bool {
        self.chain.grant_waiting()
    }

    /// Posts `control` for frame `frame`: it lands on that frame and holds from there on.
    ///
    /// # Errors
    /// [`Refusal::Late`] when the frame has been granted already; [`Refusal::Value`] when the value
    /// is out of range (an exposure of 1 to [`MAX_EXPOSURE_US`], a gain of 1x to [`MAX_GAIN_MILLI`]).
    pub fn post(&self, frame: u64, control: Control) -> Result<(), Refusal> {
        let mut lock = self.chain.lock();
        if frame < lock.granted {
            return Err(Refusal::Late);
        }
        match control {
            Control::Exposure(us) if !(1..=MAX_EXPOSURE_US).contains(&us) => {
                return Err(Refusal::Value);
            }
            Control::Gain(milli) if !(1000..=MAX_GAIN_MILLI).contains(&milli) => {
                return Err(Refusal::Value);
            }
            _ => {}
        }
        lock.pending.entry(frame).or_default().push(control);
        Ok(())
    }

    /// What frame `frame` was made with, if it has been made and is still in the log.
    #[must_use]
    pub fn meta(&self, frame: u64) -> Option<Meta> {
        self.chain.lock().meta.get(&frame).copied()
    }

    /// The codes in force on frame `frame` of the synthetic camera `camera` (`cam0`, ...), if the
    /// frame is among the last [`crate::synth::KEEP_FRAMES`] it made.
    #[must_use]
    pub fn synth_frame(&self, camera: &str, frame: u64) -> Option<Codes> {
        self.chain.with_synth(camera, |s| s.frame(frame)).flatten()
    }

    /// The last code written to each of the camera's lanes (exposure, analogue gain, frame
    /// length), whether it has landed or not.
    #[must_use]
    pub fn synth_written(&self, camera: &str) -> Option<[Option<u32>; 3]> {
        self.chain.with_synth(camera, |s| s.last_written())
    }

    /// How many writes the camera's driver has made: a group, or an immediate write, is one.
    #[must_use]
    pub fn synth_writes(&self, camera: &str) -> Option<u64> {
        self.chain.with_synth(camera, |s| s.writes())
    }

    /// The jobs committed so far to this instance's simulated K230 ISP block, in order.
    #[must_use]
    pub fn k230_jobs(&self) -> Vec<K230Job> {
        self.chain.k230_jobs()
    }

    /// Forgets the K230 ISP jobs recorded so far on this instance.
    pub fn clear_k230_jobs(&self) {
        self.chain.clear_k230_jobs();
    }

    /// The jobs queued so far to this instance's simulated `rkisp` block, in order.
    #[must_use]
    pub fn rkisp_jobs(&self) -> Vec<RkispJob> {
        self.chain.rkisp_jobs()
    }

    /// Forgets the `rkisp` jobs recorded so far on this instance.
    pub fn clear_rkisp_jobs(&self) {
        self.chain.clear_rkisp_jobs();
    }

    /// The `codec.block/1` jobs observed so far on this instance, in order.
    #[must_use]
    pub fn codec_jobs(&self) -> Vec<CodecJob> {
        self.chain.codec.jobs()
    }

    /// Forgets the `codec.block/1` jobs recorded so far on this instance.
    pub fn clear_codec_jobs(&self) {
        self.chain.codec.clear_jobs();
    }

    /// Enables or disables stale-refresh mode on this instance's simulated codec block.
    pub fn codec_set_stale_refresh(&self, on: bool) {
        self.chain.codec.set_stale_refresh(on);
    }

    /// Has this instance's simulated codec block wait in-place after the next `count` completions
    /// for a follow-up job inside the same `serve` call.
    pub fn codec_await_jobs(&self, count: u32) {
        self.chain.codec.set_await_jobs(count);
    }

    /// Refuses the next `count` jobs on this instance's simulated codec block with
    /// [`JobStatus::Refused`](lemnos_contract_codec_block::JobStatus::Refused).
    pub fn codec_refuse_jobs(&self, count: u32) {
        self.chain.codec.set_refuse_jobs(count);
    }

    /// Opens the sensor and the receiver as a client of the socket, configures the receiver for the
    /// sensor's mode 0 and opens its `frames` stream. Nothing is started yet: [`Consumer::start`].
    ///
    /// # Errors
    /// A device is missing or refuses the set-up. The message names which.
    pub fn consumer(&self) -> Result<Consumer, String> {
        self.consumer_of("cam0", 0)
    }

    /// As [`Sim::consumer`], for camera `camera` (`cam0`, `cam1`, ...) in mode `mode`.
    ///
    /// # Errors
    /// A device is missing or refuses the set-up. The message names which.
    pub fn consumer_of(&self, camera: &str, mode: u16) -> Result<Consumer, String> {
        let sensor_name = format!("{camera}-sensor");
        let receiver_name = format!("{camera}-receiver");
        let client = Client::connect(&self.socket, "camera-sim").map_err(|e| e.to_string())?;
        client.set_timeout(Duration::from_secs(30));
        let list = client.list().map_err(|e| e.to_string())?;
        let index = |name: &str| {
            list.iter()
                .find(|d| d.name == name)
                .map(|d| d.index)
                .ok_or(format!("no device {name}"))
        };
        let receiver_index = index(&receiver_name)?;
        let mut sensor = client
            .open::<dyn CameraSensor>(&sensor_name)
            .map_err(|e| format!("{sensor_name}: {e}"))?;
        let mut receiver = client
            .open::<dyn CameraReceiver>(&receiver_name)
            .map_err(|e| format!("{receiver_name}: {e}"))?;
        let _ = sensor.stop();
        sensor
            .select_mode(mode)
            .map_err(|s| format!("select_mode: {s:?}"))?;
        let mode = sensor.mode(mode).map_err(|s| format!("mode: {s:?}"))?;
        receiver
            .configure(mode.link, Packing::Packed)
            .map_err(|s| format!("receiver configure: {s:?}"))?;
        let frames = client
            .open_stream(receiver_index, "frames", Arc::new(LinuxStreams))
            .map_err(|e| format!("frames stream: {e}"))?;
        let synth = self.chain.with_synth(camera, |_| ()).is_some();
        Ok(Consumer {
            chain: self.chain.clone(),
            camera: synth.then(|| camera.to_string()),
            client,
            sensor: Some(sensor),
            receiver: Some(receiver),
            frames,
        })
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.stop();
        }
        // The front ends hold the chain; they go with the instance.
        self.chain
            .front_ends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Builds the `cam0-isp` board device for `k230isp`.
fn k230isp_device(memory: Memory) -> Result<lemnos_host::board::DeviceSpec, String> {
    let mem = match memory {
        Memory::Memfd => "",
        Memory::DmaHeap => "memory = \"dma-buf\"\nheap = \"system\"\n",
    };
    let config_bytes = (lemnos_driver_k230isp::CONFIG_BYTES as u32).next_multiple_of(4096);
    let stats_bytes = (lemnos_driver_k230isp::STATISTICS_BYTES as u32).next_multiple_of(4096);
    let text = format!(
        "id = \"cam0-isp\"\n\
         driver = \"k230isp\"\n\
         [streams.config]\n\
         buffers = 4\n\
         buffer_bytes = {config_bytes}\n\
         job_slots = 8\n\
         job_bytes = 128\n\
         {mem}\
         [streams.statistics]\n\
         buffers = 4\n\
         buffer_bytes = {stats_bytes}\n\
         {mem}"
    );
    toml::from_str(&text).map_err(|e| format!("the k230isp device: {e}"))
}

/// Builds the `cam0-isp` board device for `rkisp` of `generation`.
fn rkisp_device(
    generation: lemnos_driver_rkisp::Generation,
    memory: Memory,
) -> Result<lemnos_host::board::DeviceSpec, String> {
    let mem = match memory {
        Memory::Memfd => "",
        Memory::DmaHeap => "memory = \"dma-buf\"\nheap = \"system\"\n",
    };
    let config_bytes = generation.config_layout().bytes.next_multiple_of(4096);
    let stats_bytes = generation.statistics_layout().bytes.next_multiple_of(4096);
    let gen_name = generation.name();
    let text = format!(
        "id = \"cam0-isp\"\n\
         driver = \"rkisp\"\n\
         config = {{ generation = \"{gen_name}\" }}\n\
         [streams.config]\n\
         buffers = 4\n\
         buffer_bytes = {config_bytes}\n\
         job_slots = 8\n\
         job_bytes = 128\n\
         {mem}\
         [streams.statistics]\n\
         buffers = 4\n\
         buffer_bytes = {stats_bytes}\n\
         {mem}\
         [streams.output0]\n\
         buffers = 4\n\
         buffer_bytes = 1536000\n\
         {mem}\
         [streams.output1]\n\
         buffers = 4\n\
         buffer_bytes = 614400\n\
         {mem}"
    );
    toml::from_str(&text).map_err(|e| format!("the rkisp device: {e}"))
}

/// Builds the `scaler0` board device for `sim-scaler`.
fn scaler_device(memory: Memory) -> Result<lemnos_host::board::DeviceSpec, String> {
    let mem = match memory {
        Memory::Memfd => "",
        Memory::DmaHeap => "memory = \"dma-buf\"\nheap = \"system\"\n",
    };
    let text = format!(
        "id = \"scaler0\"\n\
         driver = \"sim-scaler\"\n\
         [streams.scale]\n\
         buffers = 4\n\
         buffer_bytes = 16384\n\
         job_slots = 8\n\
         job_bytes = 256\n\
         {mem}"
    );
    toml::from_str(&text).map_err(|e| format!("the scaler0 device: {e}"))
}

/// Builds the `codec` board device for `sim-codec`.
fn codec_device(memory: Memory) -> Result<lemnos_host::board::DeviceSpec, String> {
    let mem = match memory {
        Memory::Memfd => "",
        Memory::DmaHeap => "memory = \"dma-buf\"\nheap = \"system\"\n",
    };
    let job_bytes = lemnos_contract_codec_block::JOB_BYTES;
    let text = format!(
        "id = \"codec\"\n\
         driver = \"sim-codec\"\n\
         [streams.jobs]\n\
         buffers = 8\n\
         buffer_bytes = 131072\n\
         job_slots = 8\n\
         job_bytes = {job_bytes}\n\
         {mem}"
    );
    toml::from_str(&text).map_err(|e| format!("the codec device: {e}"))
}

/// Puts the synthetic cameras on the instance's board in place of the register sensor and its
/// power switch: for each, a `synth-sensor` linked to a copy of the reference receiver, both named
/// by the camera, and its state on the chain.
fn synth_devices(
    board: &mut lemnos_host::board::BoardFile,
    chain: &Chain,
    sensors: Vec<SynthSensor>,
    isp: Isp,
    shared_back_end: bool,
) -> Result<(), String> {
    let pisp = isp == Isp::Pisp;
    let receiver = board
        .devices
        .iter()
        .find(|d| d.id == "cam0-receiver")
        .cloned()
        .ok_or("the reference board has no cam0-receiver")?;
    let sensor = board
        .devices
        .iter()
        .find(|d| d.id == "cam0-sensor")
        .cloned()
        .ok_or("the reference board has no cam0-sensor")?;
    let front_end = board.devices.iter().find(|d| d.id == "cam0-fe").cloned();
    let back_end = board.devices.iter().find(|d| d.id == "cam0-isp").cloned();
    board.devices.clear();
    board.lines.clear();
    board
        .hardware
        .retain(|h| h.controller == "csi0" || (pisp && h.controller == "pisp-be"));
    if let (true, Some(back_end)) = (isp != Isp::None, back_end) {
        board.devices.push(back_end);
    }
    for (n, data) in sensors.into_iter().enumerate() {
        let camera = format!("cam{n}");
        // Each camera's receiver and front end name their own block.
        let device = format!("sim-csi{n}");
        let device_value = toml::Value::String(device.clone());
        let mut r = receiver.clone();
        r.id = format!("{camera}-receiver");
        r.config
            .insert("camera".into(), toml::Value::String(camera.clone()));
        r.config.insert("device".into(), device_value.clone());
        if let Some(abandon_every) = data.starts_setting() {
            r.config.insert("starts".into(), toml::Value::Boolean(true));
            r.config.insert(
                "abandon_every".into(),
                toml::Value::Integer(i64::from(abandon_every)),
            );
        }
        if let Some(source) = data.receiver_source_setting() {
            r.config
                .insert("source".into(), toml::Value::String(source.to_string()));
        }
        if data.has_embedded_registers() {
            if let Some(mut embedded) = r.streams.get("frames").cloned() {
                embedded.buffers = 4;
                embedded.buffer_bytes = crate::synth::EMBEDDED_BYTES as u32;
                embedded.planes = None;
                r.streams.insert("embedded".into(), embedded);
            }
            r.config.insert(
                "embedded_bytes".into(),
                toml::Value::Integer(crate::synth::EMBEDDED_BYTES as i64),
            );
        }
        r.link = None;
        if let (true, Some(front_end)) = (pisp, front_end.as_ref()) {
            let mut fe = front_end.clone();
            fe.id = format!("{camera}-fe");
            fe.config.insert("device".into(), device_value);
            if n > 0 && !shared_back_end {
                fe.link = None;
            }
            r.link = Some(fe.id.clone());
            board.devices.push(fe);
        }
        chain.feed(&device, &camera);
        let mut s = sensor.clone();
        s.id = format!("{camera}-sensor");
        s.driver = "synth-sensor".into();
        s.bus = None;
        s.uses.clear();
        s.streams.clear();
        s.link = if data.is_unlinked() {
            None
        } else {
            Some(r.id.clone())
        };
        s.config = toml::Table::new();
        s.config
            .insert("camera".into(), toml::Value::String(camera.clone()));
        // The camera's settings, as a board file for the off-board daemon gives them, and the
        // camera made from them, as that daemon's driver makes it: both ways read the same.
        let settings = data.settings();
        let (mut texts, mut lists) = (Vec::new(), Vec::new());
        for (key, value) in &settings {
            let value = match value {
                SettingValue::Str(text) => {
                    texts.push((*key, text.as_str()));
                    toml::Value::String(text.clone())
                }
                SettingValue::List(list) => {
                    lists.push((*key, list.iter().map(String::as_str).collect::<Vec<_>>()));
                    toml::Value::Array(list.iter().cloned().map(toml::Value::String).collect())
                }
            };
            s.config.insert((*key).into(), value);
        }
        let entries: Vec<_> = texts
            .iter()
            .map(|(key, text)| (*key, lemnos_core::ConfigValue::Str(text)))
            .collect();
        let lists: Vec<_> = lists
            .iter()
            .map(|(key, list)| (*key, list.as_slice()))
            .collect();
        let data =
            SynthSensor::from_settings(&lemnos_core::Config::new(&entries).with_lists(&lists))
                .map_err(|why| format!("{camera}: {why}"))?;
        board.devices.push(r);
        board.devices.push(s);
        chain.add_synth(&camera, SynthState::new(data));
    }
    Ok(())
}

/// What [`Consumer::next_or_start`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOrFrame {
    /// A frame start, said before its frame.
    Started(FrameStart),
    /// A frame, already given back.
    Frame { buffer: u32, sequence: u64 },
    /// The time passed with neither.
    Nothing,
}

/// One event of a lock-step consumer.
pub enum Event {
    /// A frame, with what it was made with. Give it back with [`Consumer::release`].
    Frame(SimFrame),
    /// The time passed with no frame: the grant is still outstanding.
    Idle,
    /// The receiver has stopped making frames (a fault, or silence); `since_ns` is when it was
    /// first seen to stop.
    Stalled { since_ns: u64 },
    /// The receiver is making frames again.
    Resumed,
    /// The stream ended.
    Ended,
}

/// A frame a consumer has.
pub struct SimFrame {
    pub id: u64,
    pub timestamp_ns: u64,
    pub meta: Meta,
    pub lease: HeldFrame,
}

/// A client's view of the instance: the sensor, the receiver and the receiver's frames.
pub struct Consumer {
    chain: Arc<Chain>,
    /// The synthetic camera read, whose own grants a lock-step `next` makes.
    camera: Option<String>,
    client: Client,
    sensor: Option<Bound<dyn CameraSensor, RemoteCaller>>,
    receiver: Option<Bound<dyn CameraReceiver, RemoteCaller>>,
    frames: FrameStream,
}

impl Consumer {
    /// What the sim and the daemon say now, for a test whose wait for a frame ran out (the
    /// stand-in receiver's tick path is where a lock-step frame is made): the chain's clock, the
    /// grants issued and the step queue, the receiver's counters, and each device's state, health
    /// and reason with its last stall. Each part that cannot be read says why.
    pub fn diagnose(&mut self) -> String {
        let mut text = format!(
            "sim clock {} ns, granted {}, {}\n",
            self.chain.clock.now(),
            self.chain.lock().granted,
            self.chain.steps_text()
        );
        match self.counters() {
            Ok(c) => text.push_str(&format!(
                "receiver counters: frames {} dropped {} errors {}\n",
                c.frames, c.dropped, c.errors
            )),
            Err(status) => text.push_str(&format!("receiver counters: not read ({status:?})\n")),
        }
        match self.client.list() {
            Ok(devices) => {
                for d in devices {
                    text.push_str(&format!(
                        "device {} [{}]: {:?} {:?} {}\n",
                        d.name, d.driver, d.state, d.health, d.reason
                    ));
                }
            }
            Err(error) => text.push_str(&format!("devices: not listed ({error:?})\n")),
        }
        match self.client.last_stalls() {
            Ok(stalls) => {
                for s in stalls {
                    text.push_str(&format!("last stall: {s:?}\n"));
                }
            }
            Err(error) => text.push_str(&format!("last stalls: not read ({error:?})\n")),
        }
        text
    }

    /// Starts the receiver, then the sensor, as the chain proof does.
    ///
    /// # Errors
    /// The receiver or the sensor refuses its start: the status it gave.
    pub fn start(&mut self) -> Result<(), Status> {
        if let Some(receiver) = self.receiver.as_mut() {
            receiver.start()?;
        }
        if let Some(sensor) = self.sensor.as_mut() {
            sensor.start()?;
        }
        Ok(())
    }

    /// Advances exactly one frame in lock-step: grants it (unless a grant is still waiting for its
    /// buffer) and waits up to `timeout` for a frame.
    ///
    /// # Errors
    /// The instance is not in lock-step, or the stream is malformed.
    pub fn next(&mut self, timeout: Duration) -> Result<Event, String> {
        if self.chain.pace() != Pace::Lockstep {
            return Err("next needs the lock-step pace".to_string());
        }
        if let Some(camera) = &self.camera {
            let now = self.chain.clock.now();
            self.chain.with_synth(camera, |s| {
                if !s.grant_waiting() {
                    s.grant(now);
                }
            });
        } else if !self.chain.grant_waiting() {
            self.chain.grant();
        }
        self.recv(timeout)
    }

    /// Waits up to `timeout` for the next frame the stream has, granting nothing. A paced instance
    /// is read this way.
    ///
    /// # Errors
    /// The stream is malformed.
    pub fn recv(&mut self, timeout: Duration) -> Result<Event, String> {
        let next = self
            .frames
            .next_or_end(timeout)
            .map_err(|e| e.to_string())?;
        Ok(match next {
            Next::Frame(lease) => {
                let id = lease.sequence();
                let meta = self.chain.lock().meta.get(&id).copied().unwrap_or(Meta {
                    exposure_us: 0,
                    analogue_gain_milli: 0,
                    applied: [None, None],
                    sensor_timestamp_ns: 0,
                });
                Event::Frame(SimFrame {
                    id,
                    timestamp_ns: lease.timestamp_ns(),
                    meta,
                    lease,
                })
            }
            Next::Stalled(_) => Event::Stalled {
                since_ns: self.chain.clock.now(),
            },
            Next::Resumed { .. } => Event::Resumed,
            Next::Ended(_) => Event::Ended,
            Next::TimedOut | Next::AtLimit | Next::JobEnded { .. } => Event::Idle,
        })
    }

    /// Gives a frame back to the stream.
    ///
    /// # Errors
    /// The stream refuses the release.
    pub fn release(&mut self, frame: SimFrame) -> Result<(), String> {
        self.frames.release(frame.lease).map_err(|e| e.to_string())
    }

    /// The bytes of a frame this consumer holds.
    #[must_use]
    pub fn bytes<'a>(&'a self, frame: &'a SimFrame) -> &'a [u8] {
        self.frames.bytes(&frame.lease)
    }

    /// The frames the stream skipped (a frame that came while the consumer held all it may).
    #[must_use]
    pub fn skipped(&self) -> u64 {
        self.frames.skipped()
    }

    /// Waits for a frame start or a frame, for a camera whose receiver says starts
    /// ([`crate::SynthSensor::starts`]): [`Started`] with the start (its state says whether it began
    /// or was abandoned), [`Frame`] with the frame's buffer and sequence (it is given back here), or
    /// [`Nothing`] when the time passed. Anything else on the stream is an error.
    ///
    /// [`Started`]: StartOrFrame::Started
    /// [`Frame`]: StartOrFrame::Frame
    /// [`Nothing`]: StartOrFrame::Nothing
    ///
    /// # Errors
    /// The stream fails, or ends, stalls or ends a job.
    pub fn next_or_start(&mut self, timeout: Duration) -> Result<StartOrFrame, String> {
        match self
            .frames
            .next_or_start(timeout)
            .map_err(|e| e.to_string())?
        {
            Waited::Started(start) => Ok(StartOrFrame::Started(start)),
            Waited::Next(Next::Frame(frame)) => {
                let seen = (frame.buffer(), frame.sequence());
                self.frames.release(frame).map_err(|e| e.to_string())?;
                Ok(StartOrFrame::Frame {
                    buffer: seen.0,
                    sequence: seen.1,
                })
            }
            Waited::Next(Next::TimedOut) => Ok(StartOrFrame::Nothing),
            Waited::Next(other) => Err(format!("not a start or a frame: {other:?}")),
        }
    }

    /// Sets the sensor's frame length in lines (its vertical total): the frame period follows it.
    ///
    /// # Errors
    /// The sensor refuses the length.
    pub fn set_frame_length(&mut self, lines: u32) -> Result<(), Status> {
        match self.sensor.as_mut() {
            Some(sensor) => sensor.set_controls(Controls {
                frame_length: Some(lines),
                ..Controls::default()
            }),
            None => Err(Status::NOT_SUPPORTED),
        }
    }

    /// The receiver's counters: frames made, dropped (no buffer free) and errors.
    ///
    /// # Errors
    /// The receiver is not open, or refuses.
    pub fn counters(&mut self) -> Result<Counters, Status> {
        match self.receiver.as_mut() {
            Some(receiver) => receiver.counters(),
            None => Err(Status::NOT_SUPPORTED),
        }
    }

    /// The sensor, for the contract's calls a test makes itself (`set_exposure`, `post_values_for`
    /// and the rest). `None` once it has been given up.
    pub fn sensor(&mut self) -> Option<&mut Bound<dyn CameraSensor, RemoteCaller>> {
        self.sensor.as_mut()
    }

    /// The client, for the socket's other calls.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }
}
