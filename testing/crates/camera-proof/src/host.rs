//! A [`Bus`] over a [`lemnos_host::Host`] in this process, with simulated time.
//!
//! Calls go through the host's own dispatch, so a driver's panic, error and backoff reach the tool
//! the way they would reach any caller. Frames come off the host's real ring. Time moves only when
//! [`Bus::wait`] moves it, to the next tick a device asked for.

use std::time::Duration;

use lemnos_core::{Bound, Caller, CallerId, Contract, LOCAL_ARGS, MethodId, Result, Status};
use lemnos_host::Host;
use lemnos_sim::SimClock;
use lemnos_wire::ring::{Consumer, FrameSlot, Layout, RingError};

use crate::{Bus, Device, Error, Frames};

/// The host, and the simulated clock it was started with.
pub struct HostBus {
    host: Host,
    clock: SimClock,
}

impl HostBus {
    /// `clock` must be the clock the host was started with, or [`Bus::wait`] moves nothing.
    pub fn new(host: Host, clock: SimClock) -> Self {
        Self { host, clock }
    }

    /// The simulated clock's present.
    pub fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    /// The host, for a caller that needs what the bus does not offer.
    pub fn host(&self) -> &Host {
        &self.host
    }
}

/// Carries one contract's calls to a device on the host.
pub struct HostCaller<'a> {
    host: &'a Host,
    device: u32,
    contract: u8,
    args: [u8; LOCAL_ARGS],
}

impl Caller for HostCaller<'_> {
    fn args(&mut self) -> &mut [u8] {
        &mut self.args
    }

    fn call(&mut self, method: u16, args_len: usize, reply: &mut [u8]) -> Result<usize> {
        let args = self.args.get(..args_len).ok_or(Status::BUFFER_TOO_SMALL)?;
        let method = MethodId {
            contract: self.contract,
            method,
        };
        self.host.call(self.device, method, args, reply)
    }
}

/// A consumer's end of a stream on the host. Gives the stream back when dropped.
struct HostFrames<'a> {
    host: &'a Host,
    device: u32,
    stream: String,
    layout: Layout,
    consumer: Consumer,
}

impl Drop for HostFrames<'_> {
    fn drop(&mut self) {
        let _ = self
            .host
            .stream_detach(self.device, &self.stream, CallerId::LOCAL);
    }
}

impl Frames for HostFrames<'_> {
    fn buffer_bytes(&self) -> usize {
        self.layout.buffer_bytes as usize
    }

    fn pop(&mut self) -> std::result::Result<Option<FrameSlot>, Error> {
        match self.consumer.pop_entry().map_err(Error::Ring)? {
            None => Ok(None),
            // A job's end on a stream the proof reads frames from is a failure: the proof has no
            // frame for it, and it was a failure before job ends had their own arm.
            Some(entry) => entry
                .frame()
                .map(Some)
                .ok_or(Error::Ring(RingError::Broken)),
        }
    }

    fn read(&mut self, frame: &FrameSlot, out: &mut [u8]) -> std::result::Result<(), Error> {
        if frame.buffer >= self.layout.buffers {
            return Err(Error::BadBuffer);
        }
        if self.consumer.read(frame.buffer, 0, out) {
            Ok(())
        } else {
            Err(Error::ReadFailed)
        }
    }

    fn release(&mut self, frame: FrameSlot) -> std::result::Result<(), Error> {
        // The consumer holds no frame on this buffer: it was released already, or never taken.
        if self.consumer.release(frame.buffer) {
            Ok(())
        } else {
            Err(Error::BadBuffer)
        }
    }
}

impl Bus for HostBus {
    type Caller<'a>
        = HostCaller<'a>
    where
        Self: 'a;

    fn devices(&self, tag: &str) -> Vec<Device> {
        self.host
            .devices()
            .into_iter()
            .filter(|info| info.tags.iter().any(|t| t.as_str() == tag))
            .map(|info| Device {
                index: info.index,
                id: info.id,
            })
            .collect()
    }

    fn link(&self, device: &Device) -> std::result::Result<Option<Device>, Error> {
        let Some(id) = self.host.link(&device.id) else {
            return Ok(None);
        };
        let info = self
            .host
            .device(&id)
            .ok_or_else(|| Error::NoSuchDevice(id.clone()))?;
        Ok(Some(Device {
            index: info.index,
            id: info.id,
        }))
    }

    fn open<'a, C: Contract + ?Sized>(
        &'a self,
        device: &Device,
    ) -> std::result::Result<Bound<C, HostCaller<'a>>, Error> {
        let manifest = self
            .host
            .manifest(device.index)
            .ok_or_else(|| Error::NoSuchDevice(device.id.clone()))?;
        let wanted = <C as Contract>::TAG.as_str();
        let position = manifest
            .provides
            .iter()
            .position(|c| c.tag.as_str() == wanted)
            .ok_or_else(|| Error::WrongContract {
                device: device.id.clone(),
                contract: wanted,
            })?;
        let contract = u8::try_from(position).map_err(|_| Error::BadBuffer)?;
        Ok(Bound::new(HostCaller {
            host: &self.host,
            device: device.index,
            contract,
            args: [0; LOCAL_ARGS],
        }))
    }

    fn open_frames<'a>(
        &'a self,
        device: &Device,
        stream: &str,
    ) -> std::result::Result<Box<dyn Frames + 'a>, Error> {
        let lease = self
            .host
            .stream_attach(device.index, stream, CallerId::LOCAL)
            .map_err(|status| Error::Stream {
                stream: stream.to_string(),
                status,
            })?;
        let layout = lease.layout;
        let consumer = lease.consumer().map_err(Error::Ring)?;
        Ok(Box::new(HostFrames {
            host: &self.host,
            device: device.index,
            stream: stream.to_string(),
            layout,
            consumer,
        }))
    }

    fn wait(&self) -> std::result::Result<(), Error> {
        let next = self.host.next_tick_ns().ok_or(Error::NoTicks)?;
        let now = self.clock.now_ns();
        self.clock
            .advance(Duration::from_nanos(next.saturating_sub(now)));
        self.host.run_ticks();
        Ok(())
    }
}

impl HostBus {
    /// Moves simulated time on by `by` and runs every tick that falls due, so a test can post at a
    /// time of its own choosing rather than at the next tick.
    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
        self.host.run_ticks();
    }
}
