//! Reads one client's requests and answers them.

use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use lemnos_core::{HostClock, MethodId, Status};
use lemnos_host::stream::StreamMemory;
use lemnos_host::{CallSink, CallTrace, DeviceInfo};
use lemnos_wire::ring::fds;
use lemnos_wire::{
    CORE_HASH, Frame, Identity, JOB_BELL_DESCRIPTORS, LEMNOS, LemnosName, MAX_FRAME, MAX_PLANES,
    PART_BITS, PART_BYTES, PART_HASHES, PART_NAMES, PLANE_LENGTH_BYTES, REPLY_OVERHEAD, RunningJob,
    Tail, VERSION, WireError, check_parts, decode, encode_description, feature, handle_descriptors,
    package_mode, running_jobs_text, stream_layout_text, stream_standby_text,
};

use lemnos_linux_sys::unix::peer_cred;

use crate::Core;
use crate::conn::Conn;
use crate::events::{wire_refusal, wire_state};
use crate::outcomes::Answer;
use crate::packages::PackageMode;
use crate::readers::Point;

const BUFFER_START: usize = 16 * 1024;
const DESCRIPTION_MAX: usize = 64 * 1024;
const REPLY_START: usize = 4 * 1024;
/// Whether the connection should carry on.
type Keep = bool;

pub(crate) struct Client {
    core: Arc<Core>,
    conn: Arc<Conn>,
    /// The name the client gave in Hello: its identity for the outcomes of its calls.
    name: String,
    greeted: bool,
    reply: Vec<u8>,
    buf: Vec<u8>,
    start: usize,
    end: usize,
}

impl Client {
    pub(crate) fn new(core: Arc<Core>, conn: Arc<Conn>) -> Self {
        Self {
            core,
            conn,
            name: String::new(),
            greeted: false,
            reply: vec![0; REPLY_START],
            buf: vec![0; BUFFER_START],
            start: 0,
            end: 0,
        }
    }

    /// Takes what the client has sent. False when the connection should end.
    pub(crate) fn read_ready(&mut self, stream: &UnixStream) -> Keep {
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        } else if self.end == self.buf.len() {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            if self.end == self.buf.len() {
                if self.buf.len() >= MAX_FRAME {
                    return false;
                }
                self.buf.resize((self.buf.len() * 2).min(MAX_FRAME), 0);
            }
        }
        match (&*stream).read(&mut self.buf[self.end..]) {
            Ok(0) => return false,
            Ok(n) => self.end += n,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                return true;
            }
            Err(_) => return false,
        }
        // `handle` borrows the client, and each frame borrows this.
        let buf = core::mem::take(&mut self.buf);
        let keep = self.handle_frames(&buf);
        self.buf = buf;
        keep
    }

    fn handle_frames(&mut self, buf: &[u8]) -> Keep {
        loop {
            match decode(&buf[self.start..self.end]) {
                Ok(None) => return true,
                Err(WireError::LayoutMismatch(build)) => {
                    // Built from another core: say which, then close. The peer checks our core
                    // before anything else in the Welcome it gets. Nothing past the prefix is
                    // read, so the client is named by its process.
                    self.core.log_warn(&format!(
                        "refused {}: it speaks another core protocol (core hash {:#018x}, Lemnos {}; \
                         here {:#018x}, Lemnos {LEMNOS}); rebuild it against this Lemnos",
                        self.peer(),
                        build.core,
                        build.lemnos(),
                        CORE_HASH,
                    ));
                    self.conn.answer(&Frame::Welcome {
                        core: CORE_HASH,
                        parts: Tail(&PART_BYTES[..]),
                        lemnos: LemnosName(LEMNOS),
                        version: VERSION,
                        features: 0,
                        host: "",
                    });
                    return false;
                }
                Err(_) => return false,
                Ok(Some((frame, used))) => {
                    self.start += used;
                    if !self.handle(frame) {
                        return false;
                    }
                }
            }
        }
    }

    fn refuse(&self, id: u32, status: Status, text: &str) -> Keep {
        self.conn.answer(&Frame::Refusal {
            id,
            status: status.0,
            text,
        });
        true
    }

    fn handle(&mut self, frame: Frame<'_>) -> Keep {
        if let Frame::Hello {
            version,
            name,
            events,
            parts,
            ..
        } = frame
        {
            self.name = name.to_string();
            self.core.host.name_caller(self.conn.id, name);
            return self.hello(version, events, parts.0);
        }
        if !self.greeted {
            return false;
        }
        match frame {
            Frame::List { id } => self.list(id),
            Frame::Health { id } => self.health(id),
            Frame::Packages { id } => self.packages(id),
            Frame::Open { id, device, tag } => self.open(id, device, tag),
            Frame::Describe { id, device } => self.describe(id, device),
            Frame::CallToken {
                id,
                device,
                contract,
                method,
                reply_capacity,
                token,
                args,
            } => self.call_token(id, device, contract, method, reply_capacity, token, args),
            Frame::CallOutcome { id, token } => self.outcome(id, token),
            Frame::Call {
                id,
                device,
                contract,
                method,
                reply_capacity,
                args,
            } => self.call(id, device, contract, method, reply_capacity, args),
            Frame::Subscribe {
                id,
                device,
                contract,
                method,
                period_us,
                only_changes,
            } => self.subscribe(id, device, contract, method, period_us, only_changes),
            Frame::Unsubscribe { id, subscription } => self.unsubscribe(id, subscription),
            Frame::SetPower { id, device, on } => self.set_power(id, device, on),
            Frame::StreamOpen { id, device, name } => self.stream_open(id, device, name, false),
            Frame::StreamOpenBell {
                id,
                device,
                name,
                hold,
                handles,
            } => self.stream_open_as(id, device, name, handles, (hold != 0).then_some(hold), true),
            Frame::StreamOpenHandles { id, device, name } => {
                self.stream_open(id, device, name, true)
            }
            Frame::StreamOpenHeld {
                id,
                device,
                name,
                hold,
                handles,
            } => self.stream_open_as(id, device, name, handles, Some(hold), false),
            Frame::StreamClose { id, device, name } => self.stream_close(id, device, name),
            Frame::StreamTicket {
                id,
                device,
                name,
                held,
                hold_ms,
                import,
            } => self.stream_ticket(id, device, name, held, hold_ms, import),
            Frame::StreamTicketState {
                id,
                device,
                name,
                slot,
            } => self.stream_ticket_state(id, device, name, slot),
            Frame::StreamUnticket {
                id,
                device,
                name,
                slot,
            } => self.stream_unticket(id, device, name, slot),
            Frame::CallJob {
                id,
                device,
                contract,
                method,
                args,
            } => self.call_job(id, device, contract, method, args),
            Frame::JobCancel { id, job } => self.cancel_job(id, job),
            Frame::EndpointsOpen { id, device } => self.endpoints_open(id, device),
            Frame::EndpointsOpenEnd { id, device } => self.endpoints_open_end(id, device),
            Frame::EndpointsClose { id, device } => self.endpoints_close(id, device),
            // Only the service sends the rest.
            _ => false,
        }
    }

    /// The process at the other end, for a warning: its id, and its name when this process may
    /// read it (under `ProtectProc=invisible` another user's process is hidden; the id stays).
    fn peer(&self) -> String {
        match peer_cred(self.conn.stream().as_fd()) {
            Ok(cred) => match std::fs::read_to_string(format!("/proc/{}/comm", cred.pid)) {
                Ok(comm) => format!("a client of pid {} ({})", cred.pid, comm.trim_end()),
                Err(_) => format!("a client of pid {}", cred.pid),
            },
            Err(_) => "a client of an unknown process".to_string(),
        }
    }

    fn hello(&mut self, version: u16, events: bool, parts: &[u8]) -> Keep {
        if version != VERSION {
            self.core.log_warn(&format!(
                "refused client \"{}\", {}: protocol version {version}, here {VERSION}",
                self.name,
                self.peer()
            ));
            self.refuse(0, Status::NOT_SUPPORTED, "another protocol version");
            return false;
        }
        let Ok(theirs) = check_parts(parts) else {
            self.core.log_warn(&format!(
                "refused client \"{}\", {}: malformed wire parts",
                self.name,
                self.peer()
            ));
            self.refuse(0, Status::INVALID_ARGUMENT, "malformed wire parts");
            return false;
        };
        if theirs.refused != 0 {
            self.core.log_warn(&format!(
                "client \"{}\", {}: its build differs on {}; those parts are off for it",
                self.name,
                self.peer(),
                refused_parts(&theirs),
            ));
        }
        if !self.greeted {
            self.greeted = true;
            self.conn.events.store(events, Ordering::Relaxed);
        }
        // A part the client and this build disagree on is refused by name in the client; here its
        // bit is cleared, so the client does not send its frames. The rest of the connection works.
        // END belongs to the endpoints part: a client that refuses that part gets neither bit.
        let features = (feature::EVERY
            | lemnos_wire::ENDPOINTS_END
            | lemnos_wire::BOARD_ID
            | lemnos_wire::CALL_OUTCOME
            | lemnos_wire::DAEMON_HEALTH)
            & !theirs.refused
            & if theirs.refused & feature::ENDPOINTS != 0 {
                !lemnos_wire::ENDPOINTS_END
            } else {
                !0
            };
        // A client that refused frame starts gets no start records on its streams.
        self.conn
            .starts
            .store(features & feature::FRAME_STARTS != 0, Ordering::Relaxed);
        self.core.liveness.answered();
        self.conn.answer(&Frame::Welcome {
            core: CORE_HASH,
            parts: Tail(&PART_BYTES[..]),
            lemnos: LemnosName(LEMNOS),
            version: VERSION,
            features,
            host: self.core.host.board_id(),
        });
        true
    }

    fn list(&self, id: u32) -> Keep {
        for info in self.core.host.devices() {
            let (state, health, reason) = wire_state(&info, self.core.clock.now_ns());
            let (stall, since, ended, why) = match &info.last_stall {
                None => (lemnos_wire::stall::NONE, 0, 0, ""),
                Some(last) => (
                    if last.ended_ns.is_some() {
                        lemnos_wire::stall::ENDED
                    } else {
                        lemnos_wire::stall::STANDING
                    },
                    last.since_ns,
                    last.ended_ns.unwrap_or(0),
                    &*last.reason,
                ),
            };
            let tags = info
                .tags
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(",");
            self.conn.answer(&Frame::Device {
                id,
                device: info.index,
                name: &info.id,
                driver: &info.driver,
                tags: &tags,
                state,
                health,
                reason: &reason,
                link: Tail(info.link.as_deref().unwrap_or("")),
                jobs: Tail(&running_jobs_text(&self.running_jobs(info.index))),
                refusal: Tail(wire_refusal(&info.state).code()),
                stall: Tail(stall),
                stall_since: Tail(since),
                stall_ended: Tail(ended),
                stall_reason: Tail(why),
            });
        }
        self.conn.answer(&Frame::ListDone { id });
        true
    }

    /// What became of the driver packages: every file, then how packages are run.
    fn packages(&self, id: u32) -> Keep {
        let report = &self.core.packages;
        for file in &report.files {
            self.conn.answer(&Frame::Package {
                id,
                path: &file.path.to_string_lossy(),
                driver: file.driver.as_deref().unwrap_or(""),
                reason: &file.reason,
            });
        }
        self.conn.answer(&Frame::PackagesDone {
            id,
            mode: match report.mode {
                PackageMode::Off => package_mode::OFF,
                PackageMode::Signed => package_mode::SIGNED,
                PackageMode::Open => package_mode::OPEN,
            },
            note: &report.note,
        });
        true
    }

    fn resolve(&self, name: &str, tag: &str) -> Option<DeviceInfo> {
        if name.is_empty() {
            return self.core.host.find(tag).into_iter().next();
        }
        self.core
            .host
            .device(name)
            .filter(|info| info.tags.iter().any(|t| t.as_str() == tag))
    }

    fn open(&self, id: u32, name: &str, tag: &str) -> Keep {
        let Some(info) = self.resolve(name, tag) else {
            return self.refuse(id, Status::NOT_FOUND, "no such device");
        };
        let position = self
            .core
            .host
            .manifest(info.index)
            .and_then(|manifest| manifest.provides.iter().position(|c| c.tag.as_str() == tag));
        let Some(contract) = position else {
            return self.refuse(id, Status::NOT_FOUND, "no such contract");
        };
        self.conn.answer(&Frame::Opened {
            id,
            device: info.index,
            contract: contract as u8,
        });
        true
    }

    /// The device's open jobs, from the host's table, never from its driver.
    fn running_jobs(&self, device: u32) -> Vec<RunningJob> {
        self.core
            .host
            .jobs_of(device)
            .into_iter()
            .map(|job| RunningJob {
                id: job.job,
                done: job.done,
                total: job.total,
            })
            .collect()
    }

    fn describe(&self, id: u32, device: u32) -> Keep {
        let Some(manifest) = self.core.host.manifest(device) else {
            return self.refuse(id, Status::NOT_FOUND, "no such device");
        };
        // A device whose driver is not running (off, retrying, failed, never started) has no
        // driver to describe it: it is described from its manifest alone, and says so (`not_live`).
        // The host waits for a tick or a call in flight (up to its call deadline); only a driver that does
        // not come back (`TIMED_OUT`) or a panic refuses.
        let (description, not_live) = match self.core.host.describe(device) {
            Ok(description) => (description, false),
            Err(status) if status == Status::NO_DEVICE => (lemnos_core::Description::new(), true),
            Err(status) => return self.refuse(id, status, "the device can't be described now"),
        };
        // The identity the board and the host give: its label, bus and state. Read after the
        // description, so a state that changed in between is the one reported.
        let Some(info) = self
            .core
            .host
            .devices()
            .into_iter()
            .find(|i| i.index == device)
        else {
            return self.refuse(id, Status::NOT_FOUND, "no such device");
        };
        let (state, _, reason) = wire_state(&info, self.core.clock.now_ns());
        let identity = Identity {
            label: &info.label,
            bus: info.bus.as_deref().unwrap_or(""),
            state,
            reason: &reason,
            not_live,
            jobs: &running_jobs_text(&self.running_jobs(device)),
            streams: &stream_standby_text(
                &self
                    .core
                    .host
                    .stream_standby(device)
                    .iter()
                    .map(|(name, standby, held)| (name.as_str(), *standby, *held))
                    .collect::<Vec<_>>(),
            ),
            refusal: wire_refusal(&info.state),
            stream_layouts: &stream_layout_text(
                &self
                    .core
                    .host
                    .stream_layouts(device)
                    .iter()
                    .map(|(name, buffers, bytes)| (name.as_str(), *buffers, *bytes))
                    .collect::<Vec<_>>(),
            ),
            driven_by: &self.core.host.driven_by(device).join(","),
        };
        let mut bytes = vec![0; DESCRIPTION_MAX];
        match encode_description(&manifest, &description, &identity, &mut bytes) {
            Ok(n) => self.conn.answer(&Frame::Description {
                id,
                bytes: &bytes[..n],
            }),
            Err(status) => return self.refuse(id, status, "the description is too large"),
        }
        true
    }

    fn call(
        &mut self,
        id: u32,
        device: u32,
        contract: u8,
        method: u16,
        reply_capacity: u32,
        args: &[u8],
    ) -> Keep {
        self.run_call(
            id,
            device,
            MethodId { contract, method },
            reply_capacity,
            args,
            None,
        )
    }

    /// A call made with a token: its outcome is kept under this client's name and the token, so
    /// [`outcome`](Self::outcome) can answer for it after a timeout or a reconnect. A call with a
    /// token still running is refused, and is not started.
    #[allow(clippy::too_many_arguments)]
    fn call_token(
        &mut self,
        id: u32,
        device: u32,
        contract: u8,
        method: u16,
        reply_capacity: u32,
        token: u64,
        args: &[u8],
    ) -> Keep {
        let Some(ticket) = self.core.outcomes.begin(&self.name, token) else {
            return self.refuse(id, Status::BUSY, "a call with this token is still running");
        };
        let sink: Arc<dyn CallSink> = self.core.outcomes.clone();
        // A method the contract does not have is refused here, before any driver runs it: the call
        // was not applied. (The host would refuse it inside the driver's dispatch, after its start.)
        if let Some(manifest) = self.core.host.manifest(device) {
            let known = manifest
                .provides
                .get(usize::from(contract))
                .is_some_and(|info| info.methods.iter().any(|m| m.id == method));
            if !known {
                sink.finished(ticket, Status::NOT_SUPPORTED);
                let text = call_refusal(Some(&manifest), contract, method, Status::NOT_SUPPORTED);
                return self.refuse(id, Status::NOT_SUPPORTED, &text);
            }
        }
        self.run_call(
            id,
            device,
            MethodId { contract, method },
            reply_capacity,
            args,
            Some(CallTrace::new(sink, ticket)),
        )
    }

    /// What became of the call this client made with `token`.
    fn outcome(&self, id: u32, token: u64) -> Keep {
        let (state, status) = match self.core.outcomes.query(&self.name, token) {
            Answer::Unknown => (lemnos_wire::outcome::UNKNOWN, 0),
            Answer::Pending => (lemnos_wire::outcome::PENDING, 0),
            Answer::Applied(status) => (lemnos_wire::outcome::APPLIED, status),
            Answer::NotApplied(status) => (lemnos_wire::outcome::NOT_APPLIED, status),
        };
        self.conn.answer(&Frame::OutcomeIs { id, state, status });
        true
    }

    /// The daemon's own liveness and device health summary. The request came through the
    /// serving thread, so the socket answered now: that is stamped before the answer, and no probe
    /// is needed for it.
    fn health(&self, id: u32) -> Keep {
        self.core.liveness.answered();
        let devices = self.core.host.devices();
        let total = u32::try_from(devices.len()).unwrap_or(u32::MAX);
        let mut running = 0u32;
        let mut degraded = 0u32;
        let mut failed = 0u32;
        let mut retrying = 0u32;
        let mut off = 0u32;
        let mut held = 0u32;
        for info in &devices {
            match info.state {
                lemnos_host::DeviceState::Running => {
                    running += 1;
                    match info.health {
                        lemnos_core::Health::Ok => {}
                        lemnos_core::Health::Degraded(_) => degraded += 1,
                        lemnos_core::Health::Failed(_) | lemnos_core::Health::Gone(_) => {
                            failed += 1;
                        }
                        lemnos_core::Health::Held(_) => held += 1,
                    }
                }
                lemnos_host::DeviceState::Backoff { .. } => {
                    retrying += 1;
                    match info.health {
                        lemnos_core::Health::Ok => {}
                        lemnos_core::Health::Degraded(_) => degraded += 1,
                        lemnos_core::Health::Failed(_) | lemnos_core::Health::Gone(_) => {
                            failed += 1;
                        }
                        lemnos_core::Health::Held(_) => held += 1,
                    }
                }
                lemnos_host::DeviceState::Off(_) => off += 1,
            }
        }
        self.conn.answer(&Frame::HealthIs {
            id,
            alive: self.core.liveness.healthy(),
            total,
            running,
            degraded,
            failed,
            retrying,
            off,
            held: Tail(held),
        });
        true
    }

    fn run_call(
        &mut self,
        id: u32,
        device: u32,
        method: MethodId,
        reply_capacity: u32,
        args: &[u8],
        trace: Option<CallTrace>,
    ) -> Keep {
        let capacity = reply_capacity as usize;
        if capacity > MAX_FRAME - REPLY_OVERHEAD {
            return self.refuse(id, Status::INVALID_ARGUMENT, "reply capacity too large");
        }
        if self.reply.len() < capacity {
            self.reply.resize(capacity, 0);
        }
        let reply = &mut self.reply[..capacity];
        let done = match trace {
            None => self
                .core
                .host
                .call_as(self.conn.id, device, method, args, reply),
            Some(trace) => {
                self.core
                    .host
                    .call_traced(self.conn.id, device, method, args, reply, trace)
            }
        };
        match done {
            Ok(n) => self.conn.answer(&Frame::Reply {
                id,
                bytes: &reply[..n],
            }),
            Err(status) => {
                // The driver's own words for the cause, when it gave them.
                let text = self
                    .core
                    .host
                    .take_refusal(device, self.conn.id)
                    .unwrap_or_else(|| {
                        call_refusal(
                            self.core.host.manifest(device).as_ref(),
                            method.contract,
                            method.method,
                            status,
                        )
                    });
                return self.refuse(id, status, &text);
            }
        }
        true
    }

    fn call_job(&self, id: u32, device: u32, contract: u8, method: u16, args: &[u8]) -> Keep {
        let method = MethodId { contract, method };
        match self.core.host.start_job(self.conn.id, device, method, args) {
            Ok(job) => self.conn.answer(&Frame::JobStarted { id, job }),
            Err(status) => {
                let text = self
                    .core
                    .host
                    .take_refusal(device, self.conn.id)
                    .unwrap_or_else(|| "the job could not be started".to_string());
                return self.refuse(id, status, &text);
            }
        }
        // What the job has already done goes out after this answer.
        self.core.wake();
        true
    }

    fn cancel_job(&self, id: u32, job: u64) -> Keep {
        match self.core.host.cancel_job(self.conn.id, job) {
            Ok(()) => {
                self.conn.answer(&Frame::Reply { id, bytes: &[] });
                self.core.wake();
                true
            }
            Err(status) => self.refuse(id, status, "can't cancel the job"),
        }
    }

    fn subscribe(
        &self,
        id: u32,
        device: u32,
        contract: u8,
        method: u16,
        period_us: u64,
        only_changes: bool,
    ) -> Keep {
        // A method with no arguments can be subscribed to. So can one that fills an out buffer, when
        // it declares a reading (its value is the buffer): the others may do work a read would repeat.
        let found = self
            .core
            .host
            .manifest(device)
            .and_then(|m| m.provides.get(contract as usize).copied())
            .and_then(|c| c.methods.iter().find(|m| m.id == method).copied());
        let Some(found) =
            found.filter(|m| m.params.is_empty() && (!m.has_out_buffer || m.reading.is_some()))
        else {
            return self.refuse(id, Status::INVALID_ARGUMENT, "not a readable method");
        };
        let target = MethodId { contract, method };
        let now = self.core.clock.now_us();
        let subscribed = self.core.readers.subscribe(
            &self.conn,
            Point {
                device,
                method: target,
                out: found.has_out_buffer,
            },
            period_us,
            only_changes,
            now,
            self.core.readers.pace_for(found.reading),
            |subscription, period_us| {
                crate::lock(&self.conn.subscriptions).push(subscription);
                self.conn.answer(&Frame::Subscribed {
                    id,
                    subscription,
                    period_us,
                });
            },
        );
        match subscribed {
            Ok(()) => true,
            Err(status) => self.refuse(id, status, "can't subscribe"),
        }
    }

    fn unsubscribe(&self, id: u32, subscription: u64) -> Keep {
        let now = self.core.clock.now_us();
        if !self.core.readers.unsubscribe(&self.conn, subscription, now) {
            return self.refuse(id, Status::NOT_FOUND, "no such subscription");
        }
        crate::lock(&self.conn.subscriptions).retain(|s| *s != subscription);
        self.conn.answer(&Frame::Reply { id, bytes: &[] });
        true
    }

    fn set_power(&self, id: u32, device: u32, on: bool) -> Keep {
        let Some(info) = self
            .core
            .host
            .devices()
            .into_iter()
            .find(|d| d.index == device)
        else {
            return self.refuse(id, Status::NOT_FOUND, "no such device");
        };
        let done = if on {
            self.core.host.on(&info.id)
        } else {
            self.core.host.off(&info.id)
        };
        if done.is_err() {
            return self.refuse(id, Status::NOT_FOUND, "no such device");
        }
        self.conn.answer(&Frame::Reply { id, bytes: &[] });
        true
    }

    /// `takes_handles` is whether the client asked in the way that says it can take one
    /// descriptor per buffer for an answer.
    fn stream_open(&self, id: u32, device: u32, name: &str, takes_handles: bool) -> Keep {
        self.stream_open_as(id, device, name, takes_handles, None, false)
    }

    /// As [`stream_open`](Self::stream_open). `hold` is the consumer's declared hold, when it made
    /// one: the host reserves that many buffers for it, and a declaration that does not fit is
    /// refused with its reason. `bell` asks for the job doorbell too (StreamOpenBell): its
    /// [`JOB_BELL_DESCRIPTORS`] descriptors go at the end of the answer, counted in `descriptors`.
    fn stream_open_as(
        &self,
        id: u32,
        device: u32,
        name: &str,
        takes_handles: bool,
        hold: Option<u32>,
        bell: bool,
    ) -> Keep {
        let Some(memory) = self.core.host.stream_memory(device, name) else {
            return self.refuse(id, Status::NOT_FOUND, "can't open the stream");
        };
        let dma_bufs = memory == StreamMemory::DmaBuf;
        // Before anything is taken or allocated: a client from before streams of dma-bufs gets
        // an answer it understands, and the stream stays free.
        if dma_bufs && !takes_handles {
            return self.refuse(
                id,
                Status::NOT_SUPPORTED,
                "the stream's buffers are dma-bufs, which this client can't take",
            );
        }
        let starts = self.conn.starts.load(Ordering::Relaxed);
        let attached = self
            .core
            .host
            .stream_attach_with(device, name, self.conn.id, hold, starts)
            .map_err(|refused| (refused.status, refused.text));
        let lease = match attached {
            Ok(lease) => lease,
            // A declared hold is refused with its reason, never as a bare status.
            Err((status, text)) if hold.is_some() => return self.refuse(id, status, &text),
            Err((Status::BUSY, _)) => {
                return self.refuse(id, Status::BUSY, "can't open the stream");
            }
            Err((status, _)) if dma_bufs => {
                return self.refuse(id, status, "can't get dma-bufs for the stream");
            }
            Err((status, _)) => return self.refuse(id, status, "can't open the stream"),
        };
        let bell = if bell {
            match self.core.host.stream_job_bell(device, name, self.conn.id) {
                Ok(fds) => Some(fds),
                Err(status) => {
                    let _ = self.core.host.stream_detach(device, name, self.conn.id);
                    return self.refuse(id, status, "can't give the stream's job bell");
                }
            }
        } else {
            None
        };
        let bell_count = if bell.is_some() {
            JOB_BELL_DESCRIPTORS
        } else {
            0
        };
        let mut sent = lease.descriptors;
        let layout = lease.layout;
        if let Some(handles) = lease.handles {
            let planes = lease.planes.count();
            let descriptors = handle_descriptors(layout.buffers, planes)
                .filter(|_| {
                    takes_handles
                        && sent.len() == fds::BEFORE + handles.len()
                        && handles.len() == layout.buffers as usize * planes as usize
                })
                .and_then(|count| count.checked_add(bell_count));
            let mut plane_bytes = [0; PLANE_LENGTH_BYTES * MAX_PLANES as usize];
            let plane_len = lease.planes.encode(&mut plane_bytes);
            let Some(descriptors) = descriptors else {
                let _ = self.core.host.stream_detach(device, name, self.conn.id);
                return self.refuse(id, Status::IO, "the stream's descriptors can't be sent");
            };
            sent.extend(bell.into_iter().flatten());
            // The descriptors close here if this connection has already gone, and the host's
            // hold on the buffers goes with them.
            self.conn.answer_with_descriptors(
                &Frame::StreamRingHandles {
                    id,
                    buffers: layout.buffers,
                    descriptors,
                    buffer_bytes: layout.buffer_bytes,
                    frame_slots: layout.frame_slots,
                    job_slots: layout.job_slots,
                    job_bytes: layout.job_bytes,
                    plane_bytes: plane_bytes.get(..plane_len).unwrap_or(&[]),
                    working: Tail(lease.working),
                    kind: Tail(u32::from(
                        lease.kind == lemnos_host::stream::StreamKind::JobDriven,
                    )),
                },
                sent,
            );
            return true;
        }
        sent.extend(bell.into_iter().flatten());
        let Ok(descriptors) = u8::try_from(sent.len()) else {
            let _ = self.core.host.stream_detach(device, name, self.conn.id);
            return self.refuse(id, Status::IO, "too many descriptors");
        };
        // The descriptors close here if this connection has already gone. It stays attached
        // until `release` runs, which it will.
        self.conn.answer_with_descriptors(
            &Frame::StreamRings {
                id,
                buffers: layout.buffers,
                descriptors,
                buffer_bytes: layout.buffer_bytes,
                frame_slots: layout.frame_slots,
                job_slots: layout.job_slots,
                job_bytes: layout.job_bytes,
                working: Tail(lease.working),
                kind: Tail(u32::from(
                    lease.kind == lemnos_host::stream::StreamKind::JobDriven,
                )),
            },
            sent,
        );
        true
    }

    /// Lends this connection the bulk pair of a device's function. The descriptors close here if
    /// the connection has already gone, and the host's hold on them goes with it.
    fn endpoints_open(&self, id: u32, device: u32) -> Keep {
        match self.core.host.usb_endpoints(self.conn.id, device) {
            Ok([out, input]) => {
                self.conn
                    .answer_with_descriptors(&Frame::Endpoints { id }, vec![out, input]);
                true
            }
            Err(status) => self.refuse(id, status, "can't open the endpoints"),
        }
    }

    /// Lends this connection the bulk pair and the END descriptor of a device's function. As
    /// [`Self::endpoints_open`], and the hold's END goes when the hold is over for good.
    fn endpoints_open_end(&self, id: u32, device: u32) -> Keep {
        match self.core.host.usb_endpoints_end(self.conn.id, device) {
            Ok([out, input, end]) => {
                self.conn
                    .answer_with_descriptors(&Frame::EndpointsEnd { id }, vec![out, input, end]);
                true
            }
            Err(status) => self.refuse(id, status, "can't open the endpoints"),
        }
    }

    fn endpoints_close(&self, id: u32, device: u32) -> Keep {
        match self.core.host.usb_endpoints_release(self.conn.id, device) {
            Ok(()) => {
                self.conn.answer(&Frame::Reply { id, bytes: &[] });
                true
            }
            Err(status) => self.refuse(id, status, "can't close the endpoints"),
        }
    }

    /// A reader slot for a third process on the stream this connection has open: the descriptors go in
    /// the answer, read-only where the stream shares them. If this connection has gone, the descriptors
    /// close here and the reader's liveness pipe hangs up, so the slot is freed.
    fn stream_ticket(
        &self,
        id: u32,
        device: u32,
        name: &str,
        held: u32,
        hold_ms: u32,
        import: bool,
    ) -> Keep {
        let ticket =
            match self
                .core
                .host
                .stream_ticket(device, name, self.conn.id, held, hold_ms, import)
            {
                Ok(ticket) => ticket,
                Err(refused) => return self.refuse(id, refused.status, &refused.text),
            };
        let layout = ticket.layout;
        let Ok(descriptors) = u8::try_from(ticket.descriptors.len()) else {
            let _ = self
                .core
                .host
                .stream_unticket(device, name, self.conn.id, ticket.slot);
            return self.refuse(id, Status::IO, "too many descriptors");
        };
        let mut plane_bytes = [0; PLANE_LENGTH_BYTES * MAX_PLANES as usize];
        let plane_len = ticket.planes.encode(&mut plane_bytes);
        self.conn.answer_with_descriptors(
            &Frame::StreamTicketRings {
                id,
                slot: ticket.slot,
                buffers: layout.buffers,
                buffer_bytes: layout.buffer_bytes,
                frame_slots: layout.frame_slots,
                job_slots: layout.job_slots,
                job_bytes: layout.job_bytes,
                held: ticket.held,
                hold_ms: ticket.hold_ms,
                tail_bytes: ticket.tail_bytes,
                rights: ticket.rights,
                descriptors,
                plane_bytes: plane_bytes.get(..plane_len).unwrap_or(&[]),
            },
            ticket.descriptors,
        );
        true
    }

    /// What the host knows of a reader slot this connection's stream granted.
    fn stream_ticket_state(&self, id: u32, device: u32, name: &str, slot: u32) -> Keep {
        match self
            .core
            .host
            .stream_ticket_state(device, name, self.conn.id, slot)
        {
            Ok(state) => {
                self.conn.answer(&Frame::StreamTicketInfo {
                    id,
                    slot,
                    live: state.live,
                    reason: state.reason,
                    cut_at_ns: state.cut_at_ns,
                    cuts: state.cuts,
                });
                true
            }
            Err(status) => self.refuse(id, status, "no such reader slot on the stream"),
        }
    }

    /// Gives back a reader slot this connection's stream granted.
    fn stream_unticket(&self, id: u32, device: u32, name: &str, slot: u32) -> Keep {
        match self
            .core
            .host
            .stream_unticket(device, name, self.conn.id, slot)
        {
            Ok(()) => {
                self.conn.answer(&Frame::Reply { id, bytes: &[] });
                true
            }
            Err(status) => self.refuse(id, status, "can't give the reader slot back"),
        }
    }

    fn stream_close(&self, id: u32, device: u32, name: &str) -> Keep {
        match self.core.host.stream_detach(device, name, self.conn.id) {
            Ok(()) => {
                self.conn.answer(&Frame::Reply { id, bytes: &[] });
                true
            }
            Err(status) => self.refuse(id, status, "can't close the stream"),
        }
    }

    /// Ends every subscription this connection held.
    pub(crate) fn release(&self) {
        let held = core::mem::take(&mut *crate::lock(&self.conn.subscriptions));
        let now = self.core.clock.now_us();
        for subscription in held {
            self.core.readers.unsubscribe(&self.conn, subscription, now);
        }
        // A client that is finishing comes through here twice.
        if !self.conn.gone.swap(true, Ordering::AcqRel) {
            self.core.host.caller_gone(self.conn.id);
        }
    }
}

/// The text a refused call carries when the driver gave no words of its own. A method the
/// device's contract does not have, or one its driver does not support, is named by number and,
/// where the contract names it, by name. Any other status names the method and the status.
fn call_refusal(
    manifest: Option<&lemnos_core::Manifest>,
    contract: u8,
    method: u16,
    status: Status,
) -> String {
    let info = manifest.and_then(|manifest| manifest.provides.get(usize::from(contract)));
    let found = info.and_then(|info| info.methods.iter().find(|m| m.id == method));
    let words = lemnos_core::status_words(status);
    match (info, found) {
        (Some(info), Some(found)) if status == Status::NOT_SUPPORTED => format!(
            "the device's driver does not support method {} `{}` of {}",
            found.id,
            found.name,
            info.tag.as_str()
        ),
        (Some(info), None) if status == Status::NOT_SUPPORTED => {
            format!("contract {} has no method {method}", info.tag.as_str())
        }
        (Some(info), Some(found)) => format!(
            "method {} `{}` of {} failed: {words} ({})",
            found.id,
            found.name,
            info.tag.as_str(),
            status.0
        ),
        _ => format!(
            "method {method} of contract {contract} failed: {words} ({})",
            status.0
        ),
    }
}

/// The parts a client's build differs on, each with its hash and this build's.
fn refused_parts(parts: &lemnos_wire::Parts) -> String {
    let mut out = String::new();
    for (index, name) in PART_NAMES.iter().enumerate() {
        if parts.refused & PART_BITS[index] == 0 {
            continue;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!(
            "{name} (hash {:#018x}, here {:#018x})",
            parts.theirs[index], PART_HASHES[index]
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use lemnos_core::{ContractInfo, Manifest, MethodInfo, Shape, Status, Tag};

    use super::call_refusal;

    const METHODS: &[MethodInfo] = &[MethodInfo {
        id: 2,
        name: "read_batch",
        params: &[],
        returns: Shape::Bytes,
        has_out_buffer: true,
        job: false,
        stall_secs: 0,
        reads: true,
        reading: None,
        added: false,
        samples: false,
    }];

    const MANIFEST: Manifest = Manifest {
        name: "imu",
        needs: &[],
        provides: &[ContractInfo {
            tag: Tag::new("gyroscope/1"),
            kind: "sensor",
            methods: METHODS,
        }],
    };

    /// A refusal with no words from the driver names the method and the status, never only
    /// that the call failed.
    #[test]
    fn a_refused_call_names_its_method_and_its_status() {
        let said =
            |contract, method, status| call_refusal(Some(&MANIFEST), contract, method, status);
        assert_eq!(
            said(0, 2, Status::NOT_PERMITTED),
            "method 2 `read_batch` of gyroscope/1 failed: not permitted (-1)"
        );
        assert_eq!(
            said(0, 2, Status::NOT_SUPPORTED),
            "the device's driver does not support method 2 `read_batch` of gyroscope/1"
        );
        assert_eq!(
            said(0, 9, Status::NOT_SUPPORTED),
            "contract gyroscope/1 has no method 9"
        );
        assert_eq!(
            call_refusal(None, 1, 3, Status::TIMED_OUT),
            "method 3 of contract 1 failed: timed out (-110)"
        );
    }
}
