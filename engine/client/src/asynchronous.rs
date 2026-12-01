use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lemnos_core::Contract;
use lemnos_wire::Frame;
use tokio::io::Interest;
use tokio::net::UnixStream as TokioStream;
use tokio::time::{Instant, timeout_at};

use crate::DeviceDescription;
use crate::error::Error;
use crate::session::{
    DeviceEntry, Handle, JobEvent, Mode, PackageList, Session, Stall, Subscription,
    SubscriptionState, ValueInfo,
};
use crate::stream::{FrameStream, StreamPlatform};
use lemnos_wire::ring::Mapping;

/// [`Session`] for a tokio program. It waits on the socket's readiness and
/// otherwise runs the same core.
#[derive(Debug)]
pub struct AsyncClient {
    session: Session,
    registered: Option<(u64, TokioStream)>,
}

impl AsyncClient {
    pub async fn connect(path: impl AsRef<Path>, name: &str) -> Result<Self, Error> {
        let mut client = Self {
            session: Session::new(path.as_ref(), name, Mode::Polled),
            registered: None,
        };
        client.settle().await?;
        Ok(client)
    }

    fn refresh_registration(&mut self) {
        let generation = self.session.generation();
        if self
            .registered
            .as_ref()
            .is_some_and(|(at, _)| *at == generation)
        {
            return;
        }
        self.registered = None;
        let Some(stream) = self.session.stream() else {
            return;
        };
        if let Ok(fd) = stream.try_clone().and_then(TokioStream::from_std) {
            self.registered = Some((generation, fd));
        }
    }

    /// Runs `step` until it finishes, waiting on the socket between tries.
    async fn until<R>(
        &mut self,
        timeout: Duration,
        mut step: impl FnMut(&mut Session) -> Option<R>,
    ) -> Result<R, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(out) = step(&mut self.session) {
                return Ok(out);
            }
            self.refresh_registration();
            let interest = if self.session.has_unsent() {
                Interest::READABLE | Interest::WRITABLE
            } else {
                Interest::READABLE
            };
            if let Some((_, fd)) = &self.registered {
                let ready = timeout_at(deadline, fd.ready(interest))
                    .await
                    .map_err(|_| Error::TimedOut)?
                    .map_err(|_| Error::Disconnected)?;
                // The core does the reading, on the same socket. This tells
                // tokio that readiness was used.
                for wanted in [Interest::READABLE, Interest::WRITABLE] {
                    if (wanted == Interest::READABLE && ready.is_readable())
                        || (wanted == Interest::WRITABLE && ready.is_writable())
                    {
                        let _ = fd.try_io(wanted, || Err::<(), _>(ErrorKind::WouldBlock.into()));
                    }
                }
            } else {
                let pause = self.session.until_next_try().max(Duration::from_millis(1));
                timeout_at(deadline, tokio::time::sleep(pause))
                    .await
                    .map_err(|_| Error::TimedOut)?;
            }
        }
    }

    async fn settle(&mut self) -> Result<(), Error> {
        let timeout = self.session.timeout();
        self.until(timeout, |s| s.try_settle(None)).await?
    }

    async fn wait<R>(
        &mut self,
        id: u32,
        mut pick: impl FnMut(Frame<'_>) -> Option<Result<R, Error>>,
    ) -> Result<R, Error> {
        let generation = self.session.generation();
        let timeout = self.session.timeout();
        self.until(timeout, |s| s.try_answer(None, generation, id, &mut pick))
            .await?
    }

    pub async fn list(&mut self) -> Result<Vec<DeviceEntry>, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_list()?;
        self.wait(id, pick).await
    }

    /// Each device's last stall, kept after it recovers. See [`Session::last_stalls`].
    pub async fn last_stalls(&mut self) -> Result<Vec<Stall>, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_last_stalls()?;
        self.wait(id, pick).await
    }

    /// The board the service serves: the board file's `[board] id`. See [`Session::board_id`].
    pub async fn board_id(&mut self) -> Result<String, Error> {
        self.settle().await?;
        self.session.known_board_id()
    }

    /// What became of the service's driver packages: which were loaded, which refused and why.
    pub async fn packages(&mut self) -> Result<PackageList, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_packages()?;
        self.wait(id, pick).await
    }

    pub async fn open(&mut self, name: &str, tag: &str) -> Result<Handle, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_open(name, tag)?;
        self.wait(id, pick).await
    }

    /// [`Session::open_typed`]: opens contract `C` on the device called `name`, checked against `C`
    /// before the handle is returned.
    pub async fn open_typed<C: Contract + ?Sized>(&mut self, name: &str) -> Result<Handle, Error> {
        let mut handle = self.open(name, C::TAG.as_str()).await?;
        let description = self.describe(handle.device()).await?;
        handle.set_refused(crate::bind::verify::<C>(&description)?);
        Ok(handle)
    }

    pub async fn describe(&mut self, device: u32) -> Result<DeviceDescription, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_describe(device)?;
        self.wait(id, pick).await
    }

    /// A stale handle gets [`Error::Stale`]; open it again.
    pub async fn call(
        &mut self,
        handle: &Handle,
        method: u16,
        args: &[u8],
        reply: &mut [u8],
    ) -> Result<usize, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_call(handle, method, args, reply)?;
        self.wait(id, pick).await
    }

    /// See [`Session::start_job`]. A stale handle gets [`Error::Stale`]; open it again.
    pub async fn start_job(
        &mut self,
        handle: &Handle,
        method: u16,
        args: &[u8],
    ) -> Result<u64, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_start_job(handle, method, args)?;
        self.wait(id, pick).await
    }

    /// See [`Session::cancel_job`].
    pub async fn cancel_job(&mut self, job: u64) -> Result<(), Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_cancel_job(job)?;
        self.wait(id, pick).await
    }

    /// See [`Session::wait_job`]. `None` after `timeout`, with the job still running.
    pub async fn wait_job(
        &mut self,
        job: u64,
        timeout: Duration,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Option<(lemnos_core::Status, Vec<u8>)> {
        self.until(timeout, |s| s.try_job(None, job, progress))
            .await
            .ok()
    }

    /// See [`Session::next_job_event`]. Doesn't wait.
    pub fn next_job_event(&mut self) -> Option<JobEvent> {
        self.session.next_job_event()
    }

    pub async fn subscribe(
        &mut self,
        handle: &Handle,
        method: u16,
        period_us: u64,
        only_changes: bool,
    ) -> Result<Subscription, Error> {
        self.settle().await?;
        let (id, local, pick) =
            self.session
                .op_subscribe(handle, method, period_us, only_changes)?;
        let result = self.wait(id, pick).await;
        match result {
            Ok(_) => {}
            Err(Error::Refused { .. }) => self.session.forget(local),
            Err(_) => self.session.cancel_subscription(local),
        }
        result
    }

    /// See [`Session::subscribe_pending`]. Does not wait for the service, so it is not async.
    pub fn subscribe_pending(
        &mut self,
        handle: &Handle,
        method: u16,
        period_us: u64,
        only_changes: bool,
    ) -> Result<u64, Error> {
        self.session
            .subscribe_pending_on(handle, method, period_us, only_changes)
    }

    /// See [`Session::subscription_state`].
    pub fn subscription_state(&mut self, id: u64) -> SubscriptionState {
        self.session.subscription_state(id)
    }

    /// See [`Session::open_stream`]. The frames then come off the ring as they do anywhere else.
    pub async fn open_stream(
        &mut self,
        device: u32,
        name: &str,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.open_stream_as(device, name, Mapping::ReadOnly, None, platform)
            .await
    }

    /// See [`Session::open_stream_held`].
    pub async fn open_stream_held(
        &mut self,
        device: u32,
        name: &str,
        hold: u32,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.open_stream_as(device, name, Mapping::ReadOnly, Some(hold), platform)
            .await
    }

    /// See [`Session::open_stream_writable_held`].
    pub async fn open_stream_writable_held(
        &mut self,
        device: u32,
        name: &str,
        hold: u32,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.open_stream_as(device, name, Mapping::Writable, Some(hold), platform)
            .await
    }

    /// See [`Session::open_stream_unmapped`].
    pub async fn open_stream_unmapped(
        &mut self,
        device: u32,
        name: &str,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.open_stream_as(device, name, Mapping::Unmapped, None, platform)
            .await
    }

    /// See [`Session::open_stream_writable`].
    pub async fn open_stream_writable(
        &mut self,
        device: u32,
        name: &str,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.open_stream_as(device, name, Mapping::Writable, None, platform)
            .await
    }

    async fn open_stream_as(
        &mut self,
        device: u32,
        name: &str,
        mapping: Mapping,
        hold: Option<u32>,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<FrameStream, Error> {
        self.settle().await?;
        let (id, pick) = self.session.op_open_stream(device, name, hold, &platform)?;
        let ready = self.wait(id, pick).await;
        self.session
            .finish_open_stream(ready, device, name, mapping, hold, platform)
    }

    /// See [`Session::close_stream`].
    pub async fn close_stream(&mut self, stream: FrameStream) -> Result<(), Error> {
        stream.release_hold();
        self.settle().await?;
        let (id, pick) = self.session.op_close_stream(&stream)?;
        self.wait(id, pick).await
    }

    /// The next value from any subscription, or `None` after `timeout`.
    pub async fn next_value(
        &mut self,
        into: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<ValueInfo>, Error> {
        match self.until(timeout, |s| s.try_value(None, into)).await {
            Ok(value) => value.map(Some),
            Err(Error::TimedOut) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
