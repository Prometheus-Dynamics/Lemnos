//! The `camera-sim-control` driver: `sim.camera/1` over an instance's chain, so a test in another
//! process drives the simulation's switches through the daemon's socket.
//!
//! It takes no hardware and no settings. Only the simulation's own builds have it: [`crate::Sim`]
//! adds a `sim-control` device to every instance, and the off-board daemon's board file names one
//! when it wants it. Camera `n` is the synthetic camera whose `camera` setting is `camN`.

use std::time::{Duration, Instant};

use lemnos_contract_sim_camera::{
    Codes, LAW_BLACK64, LogRecord, MAX_LATCH_WAIT_MS, Pace as WirePace, SensorFault as WireFault,
    SimCamera, SimInfo, Written, log_record_len, write_log_record,
};
use lemnos_core::{Health, Lifecycle, Result, Status, driver};

use crate::chain::{Chain, Home, Pace, SensorFault};
use crate::synth;

/// What a `Failed` sensor fault says.
const FAILED: &str = "the sensor fails (sim.camera sensor_fault)";
/// What a `Gone` sensor fault says: a fixed reason; the host's own words say what follows.
const GONE: &str = "the sensor's handle is dead (sim.camera sensor_fault)";
/// What a gone receiver says.
const RECEIVER_GONE: &str = "the receiver is gone (sim.camera receiver_gone)";

/// How often a latch wait looks again.
const LATCH_POLL: Duration = Duration::from_millis(1);

/// The `camera-sim-control` driver.
#[driver("camera-sim-control", provides = [SimCamera])]
pub struct SimControl {
    home: Home,
}

impl Lifecycle for SimControl {
    type Needs = SimControlNeeds;
    fn start(_needs: SimControlNeeds, cfg: &lemnos_core::Config<'_>) -> Result<Self> {
        Ok(Self {
            home: Home::lookup(cfg.board()),
        })
    }
    fn health(&self) -> Health {
        Health::Ok
    }
}

impl SimControl {
    fn chain(&self) -> &Chain {
        self.home.chain()
    }

    /// The name of camera `n`, `NOT_FOUND` when the instance has no such camera.
    fn camera(&self, n: u8) -> Result<String> {
        let name = format!("cam{n}");
        self.chain()
            .with_synth(&name, |_| ())
            .map(|()| name)
            .ok_or(Status::NOT_FOUND)
    }

    fn with_camera<R>(&self, n: u8, f: impl FnOnce(&mut synth::SynthState) -> R) -> Result<R> {
        let name = self.camera(n)?;
        self.chain().with_synth(&name, f).ok_or(Status::NOT_FOUND)
    }
}

const fn wire(codes: synth::Codes) -> Codes {
    Codes {
        exposure: codes.exposure,
        analogue_gain: codes.analogue_gain,
        frame_length: codes.frame_length,
    }
}

impl SimCamera for SimControl {
    fn info(&mut self) -> Result<SimInfo> {
        let chain = self.chain();
        let cameras = u8::try_from(chain.cameras().len()).unwrap_or(u8::MAX);
        let rgb = chain
            .first_synth(|s| s.sensor.sensitivity_rgb())
            .unwrap_or([0.0; 3]);
        Ok(SimInfo {
            cameras,
            pace: match chain.pace() {
                Pace::Lockstep => WirePace::Lockstep,
                Pace::Real => WirePace::Real,
                Pace::Demand | Pace::Stepped => WirePace::Free,
            },
            injected_clock: chain.injected(),
            dma_buf: chain.dma_buf.load(std::sync::atomic::Ordering::SeqCst),
            law: LAW_BLACK64,
            black: synth::BLACK,
            sensitivity_milli: rgb.map(|v| (v * 1000.0).round() as u16),
        })
    }

    fn set_pace(&mut self, pace: WirePace) -> Result<()> {
        let chain = self.chain();
        if chain.has_receivers() {
            return Err(Status::BUSY);
        }
        chain.set_pace(match pace {
            WirePace::Lockstep => Pace::Lockstep,
            WirePace::Free => Pace::Demand,
            WirePace::Real => Pace::Real,
        });
        Ok(())
    }

    fn now(&mut self) -> Result<u64> {
        Ok(self.chain().source_now())
    }

    fn advance_to(&mut self, ns: u64) -> Result<()> {
        let chain = self.chain();
        if !chain.injected() {
            return Err(Status::FAILED_PRECONDITION);
        }
        chain.clock.advance_to(ns);
        Ok(())
    }

    fn grant(&mut self, camera: u8) -> Result<u64> {
        if self.chain().pace() != Pace::Lockstep {
            return Err(Status::FAILED_PRECONDITION);
        }
        let now = self.chain().clock.now();
        self.with_camera(camera, |s| s.grant(now).1)
    }

    fn latched(&mut self, camera: u8, frame: u64, timeout_ms: u32) -> Result<Codes> {
        if timeout_ms > MAX_LATCH_WAIT_MS {
            return Err(Status::INVALID_ARGUMENT);
        }
        let until = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            let (begun, codes) =
                self.with_camera(camera, |s| (s.frames > frame, s.frame(frame)))?;
            if begun {
                // Begun, and either kept or passed out of the frames kept: waiting longer can
                // never answer it, so it is not `TIMED_OUT`.
                return codes.map(wire).ok_or(Status::NOT_FOUND);
            }
            if Instant::now() >= until {
                return Err(Status::TIMED_OUT);
            }
            std::thread::sleep(LATCH_POLL);
        }
    }

    fn pause(&mut self, camera: u8, on: bool) -> Result<()> {
        let name = self.camera(camera)?;
        let mut faults = self.chain().faults_of(Some(&name));
        if on && !faults.silent {
            faults.first_unmade = None;
        }
        faults.silent = on;
        Ok(())
    }

    fn stalled_from(&mut self, camera: u8) -> Result<Option<u64>> {
        let name = self.camera(camera)?;
        Ok(self.chain().faults_of(Some(&name)).first_unmade)
    }

    fn fail_starts(&mut self, camera: u8, n: u32) -> Result<()> {
        let name = self.camera(camera)?;
        self.chain().faults_of(Some(&name)).refusals = n;
        Ok(())
    }

    fn receiver_gone(&mut self, camera: u8) -> Result<()> {
        let name = self.camera(camera)?;
        self.chain().faults_of(Some(&name)).gone = Some(RECEIVER_GONE);
        Ok(())
    }

    fn sensor_fault(&mut self, camera: u8, fault: WireFault) -> Result<()> {
        let name = self.camera(camera)?;
        self.chain().faults_of(Some(&name)).sensor = match fault {
            WireFault::None => None,
            WireFault::Failed => Some(SensorFault::Failed(FAILED)),
            WireFault::Gone => Some(SensorFault::Gone(GONE)),
        };
        Ok(())
    }

    fn hold(&mut self, camera: u8, on: bool) -> Result<()> {
        let name = self.camera(camera)?;
        let mut faults = self.chain().faults_of(Some(&name));
        if on && !faults.held && !faults.silent {
            faults.first_unmade = None;
        }
        faults.held = on;
        Ok(())
    }

    fn fault_consumer(&mut self, camera: u8) -> Result<()> {
        let name = self.camera(camera)?;
        self.chain().faults_of(Some(&name)).consumer = true;
        Ok(())
    }

    fn frame_codes(&mut self, camera: u8, frame: u64) -> Result<Option<Codes>> {
        self.with_camera(camera, |s| s.frame(frame).map(wire))
    }

    fn last_written(&mut self, camera: u8) -> Result<Written> {
        let [exposure, analogue_gain, frame_length] =
            self.with_camera(camera, |s| s.last_written())?;
        Ok(Written {
            exposure,
            analogue_gain,
            frame_length,
        })
    }

    fn writes(&mut self, camera: u8) -> Result<u64> {
        self.with_camera(camera, |s| s.writes())
    }

    fn take_log(&mut self, into: &mut [u8]) -> Result<usize> {
        let mut at = 0;
        let mut first_too_big = false;
        self.chain().take_log(|device, method| {
            if log_record_len(device, method) > into.len() - at {
                first_too_big = at == 0;
                return false;
            }
            match write_log_record(&LogRecord { device, method }, &mut into[at..]) {
                Ok(n) => {
                    at += n;
                    true
                }
                Err(_) => false,
            }
        });
        if first_too_big {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        Ok(at)
    }
}
