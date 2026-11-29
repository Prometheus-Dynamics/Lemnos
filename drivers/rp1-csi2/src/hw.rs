//! The block as the driver sees it, and the Linux implementation over the kernel node.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;

use lemnos_contract_camera_receiver::{Counters, FrameStarts};
use lemnos_core::{Result, Status};
use lemnos_driver_rp1_csi2_sys::{
    self as sys, Embedded, Node, Start, Stream, StreamParams, UNPACK16,
};

use crate::relay::Set;

/// What a stream start names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartParams {
    pub lanes: u32,
    pub mbps: u32,
    pub vc: u32,
    pub data_type: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub size: u32,
    pub unpack16: bool,
    pub buffers: u32,
    pub frame_slots: u32,
    /// The embedded stream's buffers: 0 when there is none.
    pub embedded_buffers: u32,
    /// Its frame slots, a power of two.
    pub embedded_frame_slots: u32,
    /// Bytes per embedded line.
    pub embedded_bytes: u32,
}

/// Which of the block's two streams a call is about: the image's, or the embedded data's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The image frames (CSI-2 data type from the link).
    Image,
    /// The embedded data (CSI-2 data type 0x12 on the image's virtual channel).
    Embedded,
}

/// A frame the block finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    /// The buffer it is in.
    pub buffer: u32,
    /// Bytes.
    pub bytes: u32,
    /// Counts frame starts from the start of the stream.
    pub sequence: u64,
    /// When the frame started.
    pub timestamp_ns: u64,
    /// What giving the buffer back must carry.
    pub fence: u32,
}

/// The block's latest frame start, as [`Hardware::in_progress`] answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InProgress {
    /// Frame starts since the module stream's start: the latest one's frame takes sequence
    /// `count - 1`, as its [`Finished`] will.
    pub count: u64,
    /// When it started, `CLOCK_MONOTONIC` ns.
    pub start_ns: u64,
    /// The buffer its frame is written into: `None` when none was armed for it (a drop).
    pub buffer: Option<u32>,
}

/// What the driver asks of the block. The real one is [`LinuxHardware`]; tests use a stand-in.
pub trait Hardware: Send {
    /// Whether the block is there and answers, without claiming or changing it. The driver asks at
    /// bind: a block that is not there refuses the bind rather than starting without it.
    fn present(&mut self) -> Result<()> {
        Ok(())
    }
    /// Data lanes wired.
    fn max_lanes(&mut self) -> Result<u8>;
    /// Ends whatever ran and makes the module's stream, with no buffer having memory yet.
    /// Nothing is received.
    fn make(&mut self, params: &StartParams) -> Result<()>;
    /// Starts receiving into the stream [`make`](Self::make) made.
    fn go(&mut self) -> Result<()>;
    /// Stops receiving and ends the module's stream; the kernel waits for the DMA, and then
    /// lets go of every buffer's memory (or of none, if the DMA couldn't be seen to stop).
    fn stop(&mut self) -> Result<()>;
    /// Gives `buffer` of `channel`'s stream its memory, or swaps it: the module pins `memory`
    /// and, from then on, that is where the block writes the buffer's frames. An error means
    /// the stream is over.
    fn set_buffer(&mut self, channel: Channel, buffer: u32, memory: BorrowedFd<'_>) -> Result<Set>;
    /// The next frame of `channel`'s stream the block finished.
    fn next_frame(&mut self, channel: Channel) -> Result<Option<Finished>>;
    /// Gives a finished frame's buffer of `channel`'s stream back to the block.
    fn give_back(&mut self, channel: Channel, buffer: u32, fence: u32) -> Result<()>;
    /// The finished frame in `buffer` of `channel`'s stream was published to the stream's consumer.
    /// The buffer is still held from the block until [`give_back`](Self::give_back), which comes
    /// when the consumer has returned it; it no longer counts against the frames the driver may
    /// have in hand, so a consumer that keeps frames does not stop the driver taking the next one.
    fn handed_on(&mut self, channel: Channel, buffer: u32) -> Result<()>;
    /// Whether the stream is still running.
    fn check(&mut self) -> Result<()>;
    /// The module's counters since the last start.
    fn counters(&mut self) -> Result<Counters>;
    /// The frame-start count since the last start, or `None` while nothing is streaming (not
    /// started, or stopped): unknown, and not a count of zero.
    fn frame_starts(&mut self) -> Result<Option<FrameStarts>>;
    /// The frame in progress: the latest frame start of the module's stream and the buffer its
    /// frame is written into. `None` while nothing is streaming, before the first start, and where
    /// the block cannot say (a module from before the word). Counted from the module stream's
    /// start, as [`Finished::sequence`] is.
    fn in_progress(&mut self) -> Result<Option<InProgress>> {
        Ok(None)
    }
    /// What the block's DMA holds and how each part's last stop ended (the kernel's
    /// `LEMNOS_RP1_CSI2_IOC_DMA`). `None` where the block can't say: a module without the call, or a
    /// node that is gone.
    fn dma(&mut self) -> Result<Option<sys::Dma>>;
    /// The doorbell the block's streams ring at each finished frame: an eventfd the driver waits
    /// on in place of a poll. `None` where there is none (the driver then polls).
    fn doorbell(&self) -> Option<BorrowedFd<'_>> {
        None
    }
}

/// Where the block is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Device name from `/dev/lemnos-rp1-csi2-<device>`, or `None` to use the only one.
    device: Option<String>,
}

impl Settings {
    /// The node this block is at, as a person reads it: the named one, or the pattern when the
    /// board names none.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.device {
            Some(device) => format!("/dev/lemnos-rp1-csi2-{device}"),
            None => "/dev/lemnos-rp1-csi2-*".to_owned(),
        }
    }

    /// `INVALID_ARGUMENT` for a device name that could name a path elsewhere.
    pub fn new(device: Option<&str>) -> Result<Self> {
        let ok = |name: &str| !name.is_empty() && !name.contains('/') && !name.contains('\0');
        if device.is_some_and(|d| !ok(d)) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            device: device.map(str::to_owned),
        })
    }

    fn node_path(&self) -> io::Result<PathBuf> {
        const PREFIX: &str = "lemnos-rp1-csi2-";

        if let Some(device) = &self.device {
            return Ok(PathBuf::from(format!("/dev/{PREFIX}{device}")));
        }
        let mut found = std::fs::read_dir("/dev")?
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(PREFIX))
            .map(|e| e.path());
        match (found.next(), found.next()) {
            (Some(path), None) => Ok(path),
            (None, _) => Err(io::ErrorKind::NotFound.into()),
            (Some(_), Some(_)) => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
}

/// The block through `/dev/lemnos-rp1-csi2-<device>`. Opened as it's needed, so a block not yet
/// bound is a failed call rather than a failed bind, and a call can succeed once it is.
pub struct LinuxHardware {
    settings: Settings,
    node: Option<Node>,
    /// Whether `node` holds the receiver part's claim. Set by the first driving call on an open
    /// node; a refused claim (another file holds the part) is asked again by the next driving call.
    claimed: bool,
    /// The module's stream and what it is started with, held until stopped. Dropping the
    /// stream ends it: the module stops the block first and then unpins every buffer.
    running: Option<(Stream, StartParams)>,
    /// The embedded data's module stream, when the board asks for it, held as `running` is.
    running_embedded: Option<Stream>,
    /// The eventfd both streams ring, made once and kept for the driver's life.
    doorbell: Option<Arc<OwnedFd>>,
}

impl LinuxHardware {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            node: None,
            claimed: false,
            running: None,
            running_embedded: None,
            doorbell: crate::sys::doorbell().ok().map(Arc::new),
        }
    }

    /// The eventfd the streams ring, for [`Hardware::doorbell`].
    fn doorbell_fd(&self) -> Option<BorrowedFd<'_>> {
        self.doorbell.as_deref().map(AsFd::as_fd)
    }

    /// The module's stream of `channel`, while it runs.
    fn stream_mut(&mut self, channel: Channel) -> Result<&mut Stream> {
        let stream = match channel {
            Channel::Image => self.running.as_mut().map(|(stream, _)| stream),
            Channel::Embedded => self.running_embedded.as_mut(),
        };
        stream.ok_or(Status::NO_DEVICE)
    }

    fn node(&mut self) -> Result<&Node> {
        if self.node.is_none() {
            let node = Node::open(self.settings.node_path().map_err(status)?).map_err(status)?;
            self.node = Some(node);
        }
        self.node.as_ref().ok_or(Status::NO_DEVICE)
    }

    /// The node, with the receiver part claimed for this file: for the calls that drive the
    /// receiver. Observing calls use `node` and need no claim. A refused claim is `BUSY`.
    fn driving(&mut self) -> Result<&Node> {
        if !self.claimed {
            let claim = self.node()?.claim(sys::PART_CSI2);
            if let Err(e) = claim {
                return Err(self.node_error(e));
            }
            self.claimed = true;
        }
        self.node()
    }

    /// An error from the node. A node whose block was unbound answers `ENODEV` to everything
    /// for good, and a block bound again is a new node at the same path: the old one is
    /// dropped, so the next call opens the new one.
    fn node_error(&mut self, error: io::Error) -> Status {
        if node_is_gone(&error) {
            self.node = None;
            self.claimed = false;
            self.running = None;
            self.running_embedded = None;
        }
        status(error)
    }
}

/// Whether the node answered that its block is gone.
fn node_is_gone(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc_errno::ENODEV)
}

/// Frames the driver may have in hand at once: taken from the module's stream and not yet handed on
/// to the `frames` stream's consumer. From the margin rule (docs/streams.md): `B >= W + held + 2`,
/// with the producer's working set `W` of one buffer. Below four buffers no count meets the rule;
/// one is kept anyway, and the module counts the frames a short pool loses. A frame handed on is
/// still held from the module until its buffer comes back, and is not counted here: how many of
/// those there are is the consumer's doing, and a consumer keeping frames is not a reason to stop
/// taking the block's next one.
fn held_limit(buffers: u32) -> u32 {
    buffers.saturating_sub(3).max(1)
}

fn status(error: io::Error) -> Status {
    match error.kind() {
        io::ErrorKind::NotFound => Status::NO_DEVICE,
        io::ErrorKind::PermissionDenied => Status::ACCESS,
        io::ErrorKind::InvalidInput => Status::INVALID_ARGUMENT,
        io::ErrorKind::ResourceBusy => Status::BUSY,
        _ => Status::IO,
    }
}

impl Hardware for LinuxHardware {
    fn present(&mut self) -> Result<()> {
        // Opens the node if it is not open (no claim): NotFound when the block is not in /dev.
        self.node()?.info().map_err(status)?;
        Ok(())
    }

    fn max_lanes(&mut self) -> Result<u8> {
        let info = self.node()?.info().map_err(status)?;
        u8::try_from(info.max_lanes).map_err(|_| Status::IO)
    }

    fn doorbell(&self) -> Option<BorrowedFd<'_>> {
        self.doorbell_fd()
    }

    fn make(&mut self, params: &StartParams) -> Result<()> {
        let _ = self.stop();
        let doorbell = self.doorbell.clone();
        let made = self.driving()?.stream_create(
            &StreamParams {
                buffers: params.buffers,
                buffer_bytes: params.size,
                frame_slots: params.frame_slots,
                job_slots: 8,
            },
            doorbell.as_deref().map(AsFd::as_fd),
        );
        let mut stream = made.map_err(|e| self.node_error(e))?;
        stream
            .add_marks(params.buffers, held_limit(params.buffers))
            .map_err(status)?;
        let embedded = if params.embedded_buffers > 0 {
            let made = self.driving()?.stream_create(
                &StreamParams {
                    buffers: params.embedded_buffers,
                    buffer_bytes: params.embedded_bytes,
                    frame_slots: params.embedded_frame_slots,
                    job_slots: 8,
                },
                doorbell.as_deref().map(AsFd::as_fd),
            );
            let mut embedded = made.map_err(|e| self.node_error(e))?;
            embedded
                .add_marks(params.embedded_buffers, held_limit(params.embedded_buffers))
                .map_err(status)?;
            Some(embedded)
        } else {
            None
        };
        self.running = Some((stream, *params));
        self.running_embedded = embedded;
        Ok(())
    }

    fn go(&mut self) -> Result<()> {
        let Some((stream, params)) = &self.running else {
            return Err(Status::NO_DEVICE);
        };
        let (stream_fd, params) = (stream.raw_fd(), *params);
        if let Some(embedded) = self.running_embedded.as_ref().map(Stream::raw_fd) {
            // Asked for before START: the module's embedded channel is set up with the image's.
            let asked = self.driving()?.embedded(&Embedded {
                stream_fd: embedded,
                bytes: params.embedded_bytes,
                reserved: [0; 2],
            });
            asked.map_err(|e| self.node_error(e))?;
        }
        let started = self.driving()?.start(&Start {
            stream_fd,
            lanes: params.lanes,
            mbps: params.mbps,
            vc: params.vc,
            dt: params.data_type,
            width: params.width,
            height: params.height,
            stride: params.stride,
            size: params.size,
            flags: if params.unpack16 { UNPACK16 } else { 0 },
            reserved: [0; 2],
        });
        started.map_err(|e| self.node_error(e))
    }

    fn stop(&mut self) -> Result<()> {
        // Only this file's claim can stop the block: without it there is nothing of ours to stop.
        let result = match &self.node {
            Some(node) if self.claimed => node.stop(),
            _ => Ok(()),
        };
        self.running = None;
        self.running_embedded = None;
        match result {
            Ok(()) => Ok(()),
            // Unbinding stopped the block: there's nothing left to stop.
            Err(e) if node_is_gone(&e) => {
                self.node = None;
                self.claimed = false;
                Ok(())
            }
            Err(e) => Err(status(e)),
        }
    }

    fn check(&mut self) -> Result<()> {
        let info = self.node()?.info().map_err(status)?;
        if info.flags & sys::INFO_WEDGED != 0 || info.streaming == 0 {
            return Err(Status::IO);
        }
        let Some((stream, _)) = &self.running else {
            return Err(Status::IO);
        };
        let state = stream.status().map_err(status)?;
        if state.state != sys::STATE_OPEN {
            return Err(Status::IO);
        }
        Ok(())
    }

    fn set_buffer(&mut self, channel: Channel, buffer: u32, memory: BorrowedFd<'_>) -> Result<Set> {
        let stream = self.stream_mut(channel)?;
        match stream.set_buffer(buffer, memory) {
            Ok(_) => Ok(Set::Done),
            Err(e) => match e.raw_os_error() {
                // The block has the buffer, or the dma-buf is another buffer's.
                Some(libc_errno::EBUSY) => Ok(Set::Busy),
                Some(libc_errno::EINVAL | libc_errno::EBADF) => Ok(Set::Refused),
                _ => Err(status(e)),
            },
        }
    }

    fn next_frame(&mut self, channel: Channel) -> Result<Option<Finished>> {
        let stream = self.stream_mut(channel)?;
        Ok(stream.next_frame().map_err(status)?.map(|f| Finished {
            buffer: f.buffer,
            bytes: f.bytes,
            sequence: f.sequence,
            timestamp_ns: f.timestamp_ns,
            fence: f.fence,
        }))
    }

    fn give_back(&mut self, channel: Channel, buffer: u32, fence: u32) -> Result<()> {
        // The fence is the frame's return token in the old ring; under the shm ring a release
        // needs only the buffer, so it is not passed on.
        let _ = fence;
        let stream = self.stream_mut(channel)?;
        stream.release(buffer).map_err(status)
    }

    fn handed_on(&mut self, channel: Channel, buffer: u32) -> Result<()> {
        let stream = self.stream_mut(channel)?;
        stream.pass_on(buffer).map_err(status)
    }

    fn counters(&mut self) -> Result<Counters> {
        let info = self.node()?.info().map_err(status)?;
        // Frames the block wrote that the driver's reader let go by (at its in-hand limit, or
        // because it was late and the module had moved on) reached no one either.
        let passed_by = self
            .running
            .as_ref()
            .map_or(0, |(stream, _)| stream.dropped());
        Ok(Counters {
            frames: info.written,
            dropped: info.dropped.saturating_add(passed_by),
            errors: info.errors,
        })
    }

    fn dma(&mut self) -> Result<Option<sys::Dma>> {
        let Ok(node) = self.node() else {
            return Ok(None);
        };
        match node.dma() {
            Ok(dma) => Ok(Some(dma)),
            Err(e) if e.raw_os_error() == Some(libc_errno::ENOTTY) => Ok(None),
            Err(e) => Err(self.node_error(e)),
        }
    }

    fn frame_starts(&mut self) -> Result<Option<FrameStarts>> {
        let read = self.node()?.frame_starts();
        let fs = match read {
            Ok(fs) => fs,
            // A module without the ioctl can't count its frame starts: that is the receiver's
            // fact, not a failed read.
            Err(e) if e.raw_os_error() == Some(libc_errno::ENOTTY) => {
                return Err(Status::NOT_SUPPORTED);
            }
            Err(e) => return Err(self.node_error(e)),
        };
        Ok((fs.valid != 0).then_some(FrameStarts {
            count: fs.frames,
            latest_ns: fs.latest_ns,
        }))
    }

    fn in_progress(&mut self) -> Result<Option<InProgress>> {
        let fs = match self.node()?.frame_starts() {
            Ok(fs) => fs,
            Err(e) if e.raw_os_error() == Some(libc_errno::ENOTTY) => return Ok(None),
            Err(e) => return Err(self.node_error(e)),
        };
        // A module from before the start word answers 0 in it, and so names no buffer.
        Ok((fs.frames > 0).then(|| InProgress {
            count: fs.frames,
            start_ns: fs.latest_ns,
            buffer: fs.start_buffer(),
        }))
    }
}

/// The errnos the module answers a buffer's memory with (`kernel/lemnos.h`).
mod libc_errno {
    pub const EBADF: i32 = 9;
    pub const EBUSY: i32 = 16;
    pub const ENODEV: i32 = 19;
    pub const EINVAL: i32 = 22;
    pub const ENOTTY: i32 = 25;
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{libc_errno, node_is_gone};

    #[test]
    fn only_enodev_means_the_node_is_gone() {
        assert!(node_is_gone(&io::Error::from_raw_os_error(
            libc_errno::ENODEV
        )));
        for errno in [libc_errno::EBUSY, libc_errno::EINVAL, libc_errno::EBADF, 5] {
            assert!(!node_is_gone(&io::Error::from_raw_os_error(errno)));
        }
        assert!(!node_is_gone(&io::ErrorKind::NotFound.into()));
    }
}
