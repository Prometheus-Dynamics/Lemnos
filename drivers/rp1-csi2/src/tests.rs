//! The driver against a stand-in for the block: every expected value here is written out by hand.

use lemnos_core::CallerId;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Mutex};

use lemnos_contract_camera_receiver::{
    CameraReceiver, Counters, FrameLayout, FrameStarts, LinkConfig, MAX_STREAM_NAME, Packing,
};
use lemnos_core::{
    Config, ConfigError, ConfigValue, Health, Lifecycle, Result, Status, StreamHandle,
};
use lemnos_hal::mock::MockStream;
use lemnos_linux_sys::dma_buf::sealed_memfd;
use lemnos_measure::test_alloc::allocations;

use crate::hw::{Channel, Finished, Hardware, StartParams};
use crate::relay::Set;
use crate::{HELD_BOUND_NS, HELD_PERIODS, Rp1Csi2, backoff_ns, held_bound_ns, nominal_period_ns};
use lemnos_driver_rp1_csi2_sys as sys;

#[global_allocator]
static ALLOCATOR: lemnos_measure::test_alloc::Counting = lemnos_measure::test_alloc::Counting;

#[derive(Default)]
struct Mock {
    /// Streams made, and how many of them were then started.
    made: Vec<StartParams>,
    started: u32,
    stopped: u32,
    fail_start: Option<Status>,
    fail_check: Option<Status>,
    max_lanes: u8,
    counters: Counters,
    /// Buffers given memory on the stream now, in order; cleared when a stream is made.
    set: Vec<u32>,
    /// Buffers given memory before the block was started.
    set_before_go: usize,
    /// What the module says to the next memory offered for a buffer.
    answer: Option<(u32, Set)>,
    finished: Vec<Finished>,
    given_back: Vec<(u32, u32)>,
    /// Buffers taken by `next_frame` and not yet given back: the stream's holds, as the shm ring keeps them.
    held: Vec<u32>,
    /// Of `held`, the buffers whose frame was handed on to the consumer: not in the driver's hand.
    handed: Vec<u32>,
    /// Frames the ring let go by because the driver had its limit in hand.
    dropped_at_limit: u64,
    /// Whether the block is receiving, and the frame starts it has counted since it went.
    receiving: bool,
    starts: FrameStarts,
    /// What `in_progress` answers while receiving.
    in_progress: Option<crate::hw::InProgress>,
    /// The embedded stream's, the same way: its buffers given memory, what the module says to
    /// one, its finished lines, and what was given back.
    emb_set: Vec<u32>,
    emb_answer: Option<(u32, Set)>,
    emb_finished: Vec<Finished>,
    emb_given_back: Vec<(u32, u32)>,
    emb_held: Vec<u32>,
    emb_handed: Vec<u32>,
    /// The block's DMA as the kernel reports it: a stop it couldn't confirm leaves it wedged, and
    /// a wedged block refuses every start (EIO), as the kernel does, until its DMA is seen to stop.
    dma: sys::Dma,
}

impl Mock {
    /// The block raises a frame start at `at_ns`: counted while receiving. (The address-less case
    /// is the integration stand-in's, in `tests/frames.rs`.)
    fn frame_start(&mut self, at_ns: u64) {
        if self.receiving {
            self.starts.count += 1;
            self.starts.latest_ns = at_ns;
        }
    }
}

#[derive(Clone, Default)]
struct Hw(Arc<Mutex<Mock>>, Option<Arc<OwnedFd>>);

impl Hw {
    fn with<R>(&self, f: impl FnOnce(&mut Mock) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

impl Hardware for Hw {
    fn doorbell(&self) -> Option<BorrowedFd<'_>> {
        self.1.as_deref().map(AsFd::as_fd)
    }

    fn max_lanes(&mut self) -> Result<u8> {
        Ok(self.with(|m| m.max_lanes))
    }

    fn make(&mut self, params: &StartParams) -> Result<()> {
        self.with(|m| match m.fail_start {
            Some(status) => Err(status),
            None => {
                m.made.push(*params);
                m.set.clear();
                m.emb_set.clear();
                // A new module stream has a new marks page: nothing is held on it.
                m.held.clear();
                m.handed.clear();
                m.emb_held.clear();
                m.emb_handed.clear();
                Ok(())
            }
        })
    }

    fn go(&mut self) -> Result<()> {
        if self.with(|m| m.dma.csi2.state == sys::DMA_WEDGED || m.dma.fe.state == sys::DMA_WEDGED) {
            return Err(Status::IO);
        }
        self.with(|m| {
            m.started += 1;
            m.set_before_go = m.set.len();
            m.receiving = true;
            m.starts = FrameStarts::default();
        });
        Ok(())
    }

    fn set_buffer(
        &mut self,
        channel: Channel,
        buffer: u32,
        _memory: BorrowedFd<'_>,
    ) -> Result<Set> {
        Ok(self.with(|m| {
            let (answer, set) = match channel {
                Channel::Image => (m.answer, &mut m.set),
                Channel::Embedded => (m.emb_answer, &mut m.emb_set),
            };
            match answer {
                Some((b, answer)) if b == buffer => answer,
                _ => {
                    set.push(buffer);
                    Set::Done
                }
            }
        }))
    }

    fn next_frame(&mut self, channel: Channel) -> Result<Option<Finished>> {
        Ok(self.with(|m| {
            // The limit the real ring keeps (`LinuxHardware`: `max(B - 3, 1)` frames in hand, taken
            // and not handed on). At it nothing is taken: the frames go by and are counted.
            let buffers = m.made.last().map_or(0, |p| match channel {
                Channel::Image => p.buffers,
                Channel::Embedded => p.embedded_buffers,
            });
            let limit = buffers.saturating_sub(3).max(1) as usize;
            let (finished, held, handed) = match channel {
                Channel::Image => (&mut m.finished, &mut m.held, &m.handed),
                Channel::Embedded => (&mut m.emb_finished, &mut m.emb_held, &m.emb_handed),
            };
            if held.len() - handed.len() >= limit {
                m.dropped_at_limit += finished.len() as u64;
                finished.clear();
                return None;
            }
            if finished.is_empty() {
                None
            } else {
                let f = finished.remove(0);
                held.push(f.buffer);
                Some(f)
            }
        }))
    }

    /// Only a frame in hand can be handed on, as the real ring refuses any other.
    fn handed_on(&mut self, channel: Channel, buffer: u32) -> Result<()> {
        self.with(|m| {
            let (held, handed) = match channel {
                Channel::Image => (&m.held, &mut m.handed),
                Channel::Embedded => (&m.emb_held, &mut m.emb_handed),
            };
            if !held.contains(&buffer) || handed.contains(&buffer) {
                return Err(Status::INVALID_ARGUMENT);
            }
            handed.push(buffer);
            Ok(())
        })
    }

    /// A release of a buffer the channel does not hold is refused, as the real ring refuses it:
    /// a double release, or a buffer never taken.
    fn give_back(&mut self, channel: Channel, buffer: u32, fence: u32) -> Result<()> {
        self.with(|m| {
            let (held, handed, given) = match channel {
                Channel::Image => (&mut m.held, &mut m.handed, &mut m.given_back),
                Channel::Embedded => (&mut m.emb_held, &mut m.emb_handed, &mut m.emb_given_back),
            };
            let at = held
                .iter()
                .position(|&b| b == buffer)
                .ok_or(Status::INVALID_ARGUMENT)?;
            held.swap_remove(at);
            if let Some(at) = handed.iter().position(|&b| b == buffer) {
                handed.swap_remove(at);
            }
            given.push((buffer, fence));
            Ok(())
        })
    }

    fn stop(&mut self) -> Result<()> {
        self.with(|m| {
            m.stopped += 1;
            m.receiving = false;
        });
        Ok(())
    }

    fn frame_starts(&mut self) -> Result<Option<FrameStarts>> {
        Ok(self.with(|m| m.receiving.then_some(m.starts)))
    }

    fn in_progress(&mut self) -> Result<Option<crate::hw::InProgress>> {
        Ok(self.with(|m| m.in_progress.filter(|_| m.receiving)))
    }

    fn dma(&mut self) -> Result<Option<sys::Dma>> {
        Ok(Some(self.with(|m| m.dma)))
    }

    fn check(&mut self) -> Result<()> {
        self.with(|m| match m.fail_check.take() {
            Some(status) => Err(status),
            None => Ok(()),
        })
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.with(|m| m.counters))
    }
}

/// A `frames` stream of `buffers` buffers, each behind a handle as a dma-buf stream's are.
fn stream(buffers: u32) -> MockStream {
    let memory = (0..buffers).map(|_| sealed_memfd(c"frames", 4096).unwrap());
    MockStream::with_handles(memory.collect())
}

fn driver_on(frames: &MockStream) -> (Rp1Csi2, Hw) {
    let hw = Hw::default();
    hw.with(|m| {
        m.max_lanes = 2;
        m.finished.reserve(64);
        m.given_back.reserve(4096);
        m.set.reserve(4096);
        m.held.reserve(64);
        m.handed.reserve(64);
    });
    let frames: StreamHandle = lemnos_core::Held::boxed(Box::new(frames.clone()));
    let driver = Rp1Csi2::with_hardware(Box::new(hw.clone()), Some(frames));
    (driver, hw)
}

fn driver() -> (Rp1Csi2, Hw) {
    driver_on(&stream(8))
}

/// The same driver, with a doorbell: an eventfd-like descriptor the block's streams ring. The
/// peer end is kept by nothing, so the descriptor is only ever the driver's to wait on.
fn driver_with_bell(frames: &MockStream) -> (Rp1Csi2, Hw) {
    let (bell, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let hw = Hw(Arc::default(), Some(Arc::new(OwnedFd::from(bell))));
    hw.with(|m| {
        m.max_lanes = 2;
        m.finished.reserve(64);
        m.given_back.reserve(4096);
        m.set.reserve(4096);
        m.held.reserve(64);
        m.handed.reserve(64);
    });
    let frames: StreamHandle = lemnos_core::Held::boxed(Box::new(frames.clone()));
    let driver = Rp1Csi2::with_hardware(Box::new(hw.clone()), Some(frames));
    (driver, hw)
}

fn frame(buffer: u32, sequence: u64, fence: u32) -> Finished {
    Finished {
        buffer,
        bytes: 1_280_000,
        sequence,
        timestamp_ns: 1000 + sequence,
        fence,
    }
}

/// The sensor's mode on the board: 1280x800 RAW10 over 2 lanes at 800 Mbit/s each.
fn raw10() -> LinkConfig {
    LinkConfig {
        lanes: 2,
        virtual_channel: 0,
        data_type: 0x2b,
        bit_depth: 10,
        continuous_clock: false,
        width: 1280,
        height: 800,
        pixel_rate_hz: 80_000_000,
        link_rate_mbps: 800,
    }
}

#[test]
fn limits_come_from_the_block() {
    let (mut d, _hw) = driver();
    let limits = d.limits().unwrap();
    assert_eq!(limits.max_lanes, 2);
    assert_eq!(limits.max_link_rate_mbps, 1500);
    assert_eq!(limits.max_width, 65535);
    assert_eq!(limits.max_height, 65535);
}

#[test]
fn configure_works_out_the_layout_the_board_was_measured_at() {
    let (mut d, _hw) = driver();
    assert_eq!(
        d.configure(raw10(), Packing::Packed).unwrap(),
        FrameLayout {
            width: 1280,
            height: 800,
            bit_depth: 10,
            packing: Packing::Packed,
            stride: 1600,
            size: 1_280_000,
        }
    );
    assert_eq!(
        d.configure(raw10(), Packing::Unpacked16).unwrap(),
        FrameLayout {
            width: 1280,
            height: 800,
            bit_depth: 10,
            packing: Packing::Unpacked16,
            stride: 2560,
            size: 2_048_000,
        }
    );
    assert_eq!(d.link().unwrap(), Some(raw10()));
}

#[test]
fn configure_aligns_the_stride_to_sixteen() {
    let (mut d, _hw) = driver();
    let link = LinkConfig {
        width: 1001,
        height: 3,
        bit_depth: 8,
        data_type: 0x2a,
        ..raw10()
    };
    let got = d.configure(link, Packing::Packed).unwrap();
    assert_eq!((got.stride, got.size), (1008, 3024));
}

#[test]
fn configure_refuses_what_the_block_cannot_take() {
    let (mut d, _hw) = driver();
    let mut bad = |f: &dyn Fn(&mut LinkConfig), packing: Packing| {
        let mut link = raw10();
        f(&mut link);
        assert_eq!(
            d.configure(link, packing).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    };
    bad(&|l| l.lanes = 0, Packing::Packed);
    bad(&|l| l.lanes = 3, Packing::Packed); // two wired
    bad(&|l| l.virtual_channel = 4, Packing::Packed);
    bad(&|l| l.data_type = 0, Packing::Packed);
    bad(&|l| l.data_type = 64, Packing::Packed);
    bad(&|l| l.link_rate_mbps = 79, Packing::Packed);
    bad(&|l| l.link_rate_mbps = 1501, Packing::Packed);
    bad(&|l| l.width = 0, Packing::Packed);
    bad(&|l| l.width = 65536, Packing::Packed);
    bad(&|l| l.height = 0, Packing::Packed);
    bad(&|l| l.height = 65536, Packing::Packed);
    bad(&|l| l.bit_depth = 9, Packing::Packed);
    // RAW8 unpacked is something the block can't do; RAW10 is.
    bad(&|l| l.bit_depth = 8, Packing::Unpacked16);
}

#[test]
fn configure_refuses_a_frame_past_the_buffer_limit() {
    let (mut d, _hw) = driver();
    let link = LinkConfig {
        bit_depth: 16,
        data_type: 0x2b,
        width: 65535,
        height: 65535,
        ..raw10()
    };
    assert_eq!(
        d.configure(link, Packing::Packed).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
}

#[test]
fn start_requires_configure_and_passes_the_link_exactly() {
    let (mut d, hw) = driver();
    assert_eq!(d.start().unwrap_err(), Status::INVALID_ARGUMENT);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(
        hw.with(|m| m.made.clone()),
        vec![StartParams {
            lanes: 2,
            mbps: 800,
            vc: 0,
            data_type: 0x2b,
            width: 1280,
            height: 800,
            stride: 1600,
            size: 1_280_000,
            unpack16: false,
            buffers: 8,
            frame_slots: 8,
            embedded_buffers: 0,
            embedded_frame_slots: 0,
            embedded_bytes: 0,
        }]
    );
    assert_eq!(hw.with(|m| m.stopped), 1, "starts from nothing");
    assert_eq!(hw.with(|m| m.started), 1);
    assert_eq!(
        hw.with(|m| (m.set.clone(), m.set_before_go)),
        ((0..8).collect(), 8),
        "every buffer of the stream had its memory before the block was started"
    );
}

#[test]
fn unpacked16_asks_the_block_to_unpack() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Unpacked16).unwrap();
    d.start().unwrap();
    let params = hw.with(|m| m.made[0]);
    assert!(params.unpack16);
    assert_eq!((params.stride, params.size), (2560, 2_048_000));
}

#[test]
fn a_stream_cannot_be_configured_or_started_twice() {
    let (mut d, _hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(
        d.configure(raw10(), Packing::Packed).unwrap_err(),
        Status::BUSY
    );
    assert_eq!(d.start().unwrap_err(), Status::BUSY);
    d.stop().unwrap();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
}

#[test]
fn frame_stream_gives_the_configured_name_or_refuses_a_short_buffer() {
    let (mut d, _hw) = driver();
    let mut out = [0u8; MAX_STREAM_NAME];
    let n = d.frame_stream(&mut out).unwrap();
    assert_eq!(&out[..n], b"frames");
    let mut short = [0u8; 2];
    assert_eq!(
        d.frame_stream(&mut short).unwrap_err(),
        Status::BUFFER_TOO_SMALL
    );
}

#[test]
fn without_a_frames_stream_there_is_nothing_to_start() {
    let hw = Hw::default();
    hw.with(|m| m.max_lanes = 2);
    let mut d = Rp1Csi2::with_hardware(Box::new(hw.clone()), None);
    d.configure(raw10(), Packing::Packed).unwrap();
    assert_eq!(d.start().unwrap_err(), Status::NOT_FOUND);
    let mut out = [0u8; MAX_STREAM_NAME];
    assert_eq!(d.frame_stream(&mut out).unwrap_err(), Status::NOT_FOUND);
    assert_eq!(hw.with(|m| m.made.len()), 0, "the block was never touched");
    assert_eq!(d.tick(0), None);
}

#[test]
fn a_stream_whose_buffers_have_no_handles_is_refused() {
    // Plain shared memory: there is nothing to give the block.
    let frames = MockStream::with_bytes(4, 4096);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    let stopped = hw.with(|m| m.stopped);
    assert_eq!(d.start().unwrap_err(), Status::NOT_SUPPORTED);
    assert_eq!(hw.with(|m| (m.started, m.set.len())), (0, 0));
    assert_eq!(
        hw.with(|m| m.stopped),
        stopped,
        "nothing was made or touched"
    );
    assert_eq!(d.tick(0), None, "not streaming");
    assert!(frames.take_frame().is_none());
}

#[test]
fn memory_the_module_refuses_is_a_refused_start() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    hw.with(|m| m.answer = Some((2, Set::Refused)));
    d.configure(raw10(), Packing::Packed).unwrap();
    assert_eq!(d.start().unwrap_err(), Status::INVALID_ARGUMENT);
    assert_eq!(hw.with(|m| m.started), 0);
}

#[test]
fn with_a_doorbell_a_streaming_driver_ticks_at_the_fallback_period_not_each_millisecond() {
    let frames = stream(4);
    let (mut d, _hw) = driver_with_bell(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(
        d.tick(0).unwrap(),
        33_000_000,
        "one frame period: the bell wakes the driver for each frame"
    );
    assert_eq!(
        d.tick(5_000_000).unwrap(),
        38_000_000,
        "a wake in between is ticked at once; the next deadline is a period from it"
    );
    assert_eq!(d.lost_wakes(), 0);
}

#[test]
fn a_deadline_tick_that_finds_frames_counts_them_as_lost_wakes_and_a_wake_does_not() {
    let frames = stream(4);
    let (mut d, hw) = driver_with_bell(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(d.tick(0).unwrap(), 33_000_000);

    // The bell rang for this frame: a tick before the deadline finds it, and that is no lost wake.
    hw.with(|m| m.finished.push(frame(1, 0, 5)));
    assert_eq!(d.tick(4_000_000).unwrap(), 37_000_000);
    assert_eq!(d.lost_wakes(), 0, "a wake brought this tick");

    // Two frames arrive with no wake: the tick at the deadline finds them, and counts them.
    hw.with(|m| {
        m.finished.push(frame(2, 1, 6));
        m.finished.push(frame(3, 2, 7));
    });
    assert_eq!(d.tick(37_000_000).unwrap(), 70_000_000);
    assert_eq!(
        d.lost_wakes(),
        2,
        "the doorbell should have woken the driver for them"
    );
    assert_eq!(frames.take_frame().map(|f| f.sequence), Some(0));
}

#[test]
fn a_finished_frame_is_published_and_its_buffer_goes_back_when_returned() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| m.finished.push(frame(2, 7, 31)));
    let now = d.tick(0).unwrap();
    assert_eq!(now, 1_000_000, "frames are looked for every millisecond");
    let got = frames.take_frame().expect("the frame is on the stream");
    assert_eq!(
        (got.buffer, got.bytes, got.sequence, got.timestamp_ns),
        (2, 1_280_000, 7, 1007)
    );
    assert!(frames.take_frame().is_none());
    assert_eq!(
        hw.with(|m| m.given_back.clone()),
        [],
        "the consumer has it: the block doesn't"
    );

    frames
        .return_buffer(2)
        .expect("the consumer holds this buffer");
    d.tick(now).unwrap();
    assert_eq!(
        hw.with(|m| m.given_back.clone()),
        [(2, 31)],
        "back to the block, with the fence its frame carried"
    );
    assert_eq!(
        hw.with(|m| m.set.clone()),
        [0, 1, 2, 3, 2],
        "and only after the module was shown the memory behind it again"
    );
}

#[test]
fn a_buffer_the_block_is_writing_keeps_its_memory_until_its_frame_is_done() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    // The module won't take buffer 1's memory: the block has it.
    hw.with(|m| m.answer = Some((1, Set::Busy)));
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(hw.with(|m| m.set.clone()), [0, 2, 3]);

    // Its frame finishes, in memory that isn't the stream's: nobody may see it.
    hw.with(|m| {
        m.answer = None;
        m.finished.push(frame(1, 0, 5));
    });
    let now = d.tick(0).unwrap();
    assert!(frames.take_frame().is_none(), "not published");
    assert_eq!(
        hw.with(|m| (m.set.clone(), m.given_back.clone())),
        (vec![0, 2, 3, 1], vec![(1, 5)]),
        "the buffer got the stream's memory, and only then went back to the block"
    );
    assert_eq!(d.counters().unwrap().dropped, 1);

    // The next frame on it is the consumer's to read.
    hw.with(|m| m.finished.push(frame(1, 1, 6)));
    d.tick(now).unwrap();
    assert_eq!(
        frames.take_frame().map(|f| (f.buffer, f.sequence)),
        Some((1, 1))
    );
}

#[test]
fn frame_starts_is_unknown_until_started_then_counts_the_blocks_starts() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    assert_eq!(
        d.frame_starts().unwrap(),
        None,
        "before START nothing is counted: unknown, not zero"
    );
    d.start().unwrap();
    assert_eq!(
        d.frame_starts().unwrap(),
        Some(FrameStarts {
            count: 0,
            latest_ns: 0,
        }),
        "started: an empty count, no start yet"
    );
    hw.with(|m| {
        m.frame_start(5_000);
        m.frame_start(9_000);
    });
    assert_eq!(
        d.frame_starts().unwrap(),
        Some(FrameStarts {
            count: 2,
            latest_ns: 9_000,
        }),
        "two starts counted, the latest at its own time"
    );
    d.stop().unwrap();
    assert_eq!(
        d.frame_starts().unwrap(),
        None,
        "stopped: unknown again, whatever the block last counted"
    );
}

#[test]
fn frames_lost_before_a_start_are_not_counted_after_it() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    hw.with(|m| m.answer = Some((1, Set::Busy)));
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| {
        m.answer = None;
        m.finished.push(frame(1, 0, 5));
    });
    d.tick(0).unwrap();
    assert_eq!(d.counters().unwrap().dropped, 1);

    d.stop().unwrap();
    d.start().unwrap();
    assert_eq!(
        d.counters().unwrap().dropped,
        0,
        "counted since the last start, as the block's own are"
    );
}

#[test]
fn a_consumer_that_leaves_gets_nothing_more_and_the_next_one_gets_its_own_memory() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| m.finished.push(frame(0, 0, 1)));
    let mut now = d.tick(0).unwrap();
    assert_eq!(frames.take_frame().map(|f| f.buffer), Some(0));

    // The consumer goes with buffer 0 out and the block writing buffer 1.
    frames.change_consumer();
    hw.with(|m| {
        m.set.clear();
        m.answer = Some((1, Set::Busy));
    });
    now = d.tick(now).unwrap();
    // Every hold was on the old consumer's memory: given up, taken again, and the module
    // shown the new memory. Buffer 0 came back with the consumer, so it also goes back to the
    // block.
    assert_eq!(hw.with(|m| m.set.clone()), [0, 2, 3]);
    assert_eq!(hw.with(|m| m.given_back.clone()), [(0, 1)]);
    assert!(frames.take_frame().is_none());

    // The frame the block was writing finishes in the old memory: dropped, and swapped.
    hw.with(|m| {
        m.answer = None;
        m.finished.push(frame(1, 1, 9));
    });
    now = d.tick(now).unwrap();
    assert!(
        frames.take_frame().is_none(),
        "the new consumer never sees it"
    );
    assert_eq!(hw.with(|m| m.set.clone()), [0, 2, 3, 1]);
    assert_eq!(hw.with(|m| m.given_back.clone()), [(0, 1), (1, 9)]);
    assert_eq!(d.counters().unwrap().dropped, 1);

    hw.with(|m| m.finished.push(frame(1, 2, 10)));
    d.tick(now).unwrap();
    assert_eq!(
        frames.take_frame().map(|f| (f.buffer, f.sequence)),
        Some((1, 2))
    );
    assert_eq!(
        hw.with(|m| (m.made.len(), m.stopped)),
        (1, 1),
        "the block was never stopped"
    );
}

#[test]
fn counters_are_the_blocks() {
    let (mut d, hw) = driver();
    let counters = Counters {
        frames: 7,
        dropped: 2,
        errors: 1,
    };
    hw.with(|m| m.counters = counters);
    assert_eq!(d.counters().unwrap(), counters);
}

#[test]
fn a_block_that_stops_is_restarted_with_capped_backoff() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(d.health(), Health::Ok);

    // A tick takes the clock; the block is checked a second later.
    assert_eq!(d.tick(0).unwrap(), 1_000_000);
    hw.with(|m| m.fail_check = Some(Status::IO));
    assert_eq!(d.tick(999_999_999).unwrap(), 1_000_000_000, "not yet");
    assert_eq!(d.health(), Health::Ok);
    let mut now = 1_000_000_000u64;
    // It failed: recovery starts, with its first delay.
    let at = d.tick(now).unwrap();
    assert_eq!(at, now + 250_000_000);
    assert!(matches!(d.health(), Health::Failed(_)));
    assert_eq!(d.start().unwrap_err(), Status::BUSY, "while recovering");

    hw.with(|m| m.fail_start = Some(Status::IO));
    let mut expected = [
        500_000_000u64,
        1_000_000_000,
        2_000_000_000,
        4_000_000_000,
        8_000_000_000,
        8_000_000_000,
        8_000_000_000,
    ]
    .into_iter();
    now = at;
    for delay in &mut expected {
        let at = d.tick(now).unwrap();
        assert_eq!(at - now, delay, "backoff capped at 8 s");
        now = at;
    }
    // Forever: it never gives up and never turns itself off.
    for _ in 0..100 {
        let at = d.tick(now).unwrap();
        assert_eq!(at - now, 8_000_000_000);
        now = at;
        assert!(matches!(d.health(), Health::Failed(_)));
    }

    // And it clears when an attempt works.
    hw.with(|m| m.fail_start = None);
    let at = d.tick(now).unwrap();
    assert_eq!(at, now + 1_000_000);
    assert_eq!(d.health(), Health::Ok);
}

/// No frame has ever come, so no period is measured and the bound is the first-frame allowance,
/// `max(4 x the nominal period, 3 s)`: 3 s for raw10 (1280 x 800 at 80 MHz). The one-second check
/// past it judges the stop. (Was 200 ms before the bound followed the measured period; that
/// expectation changed with the rule.)
#[test]
fn a_frame_that_does_not_come_within_the_bound_restarts_the_receiver_with_a_named_reason() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(
        d.tick(0).unwrap(),
        1_000_000,
        "the first tick takes the clock"
    );
    assert_eq!(d.health(), Health::Ok);

    // Within the 3 s first-frame allowance: the checks run, and it is no stop.
    d.tick(2_000_000_000).unwrap();
    assert_eq!(
        d.health(),
        Health::Ok,
        "2 s with no frame is inside the 3 s allowance"
    );
    // Armed, and no frame moved past the allowance: the one-second check judges a stop.
    let at = d.tick(3_000_000_001).unwrap();
    assert_eq!(at, 3_000_000_001 + 250_000_000, "the first recovery delay");
    match d.health() {
        Health::Failed(reason) => assert!(
            reason.contains("no frame arrived within the bound"),
            "the reason names the stop: {reason}"
        ),
        other => panic!("a frame stop is a failure, not {other:?}"),
    }
    // It is a restart, not a stop: recovery goes on and the stream comes back.
    hw.with(|m| m.fail_start = None);
    let at = d.tick(at).unwrap();
    assert_eq!(
        at,
        3_250_000_001 + 1_000_000,
        "back to streaming on the first poll"
    );
    assert_eq!(d.health(), Health::Ok);
}

/// With no buffer armed the block makes no frame start, so no frame is expected: the count is
/// `None`, and that is no stop.
#[test]
fn no_frame_stop_is_judged_while_no_buffer_is_armed() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    hw.with(|m| m.receiving = false);
    d.tick(1_000_000_000).unwrap();
    assert_eq!(d.health(), Health::Ok);
}

/// Ticks every 10 ms from `from` to `to` (exclusive of `from`), with a frame whenever `frame_at`
/// says so. Each frame is pushed with its start time and published, read and returned. Returns the
/// last time ticked. The 10 ms steps put the module's one-second checks on ticks with no frame, as
/// a real stream does.
fn stream_frames_every(
    d: &mut Rp1Csi2,
    hw: &Hw,
    frames: &MockStream,
    from: u64,
    to: u64,
    period_ns: u64,
    first_sequence: u64,
) -> u64 {
    let mut sequence = first_sequence;
    let mut t = from;
    while t < to {
        t += 10_000_000;
        let frame_due = t.is_multiple_of(period_ns);
        if frame_due {
            let buffer = (sequence % 4) as u32;
            hw.with(|m| {
                m.finished.push(Finished {
                    timestamp_ns: t,
                    ..frame(buffer, sequence, sequence as u32)
                })
            });
            d.tick(t).unwrap();
            let got = frames.take_frame().expect("published");
            assert_eq!(got.sequence, sequence);
            frames
                .return_buffer(buffer)
                .expect("the consumer holds this buffer");
            sequence += 1;
        } else {
            d.tick(t).unwrap();
        }
    }
    t
}

/// A long exposure stretches the frame: 350 ms frames, where the mode's nominal period is 12.8 ms
/// (1280 x 800 at 80 MHz). The bound follows the frame period the block reports, so a stream at
/// its real period is not a stop. Fails on the nominal bound (200 ms): the one-second check at 1.0 s
/// finds the last frame 300 ms before, and that is a stop.
#[test]
fn a_long_exposure_frame_period_does_not_restart_the_receiver() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    let end = stream_frames_every(&mut d, &hw, &frames, 0, 3_000_000_000, 350_000_000, 1);
    assert_eq!(end, 3_000_000_000);
    assert_eq!(
        d.health(),
        Health::Ok,
        "a stream at its 350 ms period is healthy"
    );
}

/// After a long exposure, a real stop is still judged: the bound is four of the measured 300 ms
/// period, 1.2 s. No frame for 1.1 s is inside it; no frame for 2.3 s is past it and a one-second
/// check has run since.
#[test]
fn a_stop_at_a_long_exposure_period_is_judged_at_its_own_bound() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    let last = stream_frames_every(&mut d, &hw, &frames, 0, 900_000_000, 300_000_000, 1);
    assert_eq!(last, 900_000_000);
    // Frames stop: no frame at 1.1 s after the last, so the bound (1.2 s) has not passed.
    stream_frames_every(
        &mut d,
        &hw,
        &frames,
        last,
        last + 1_100_000_000,
        u64::MAX,
        4,
    );
    assert_eq!(
        d.health(),
        Health::Ok,
        "1.1 s with no frame is inside the 1.2 s bound"
    );
    stream_frames_every(
        &mut d,
        &hw,
        &frames,
        last + 1_100_000_000,
        last + 2_300_000_000,
        u64::MAX,
        4,
    );
    assert!(
        matches!(d.health(), Health::Failed(reason) if reason.contains("no frame arrived")),
        "2.3 s with no frame is a stop: {:?}",
        d.health()
    );
}

#[test]
fn stop_ends_recovery() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    hw.with(|m| m.fail_check = Some(Status::IO));
    let _ = d.tick(1_000_000_000);
    assert!(matches!(d.health(), Health::Failed(_)));
    d.stop().unwrap();
    assert_eq!(d.tick(u64::MAX), None, "stopped: nothing is due");
    assert_eq!(d.health(), Health::Ok);
}

#[test]
fn a_failed_start_is_reported_and_retried_by_its_caller() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    hw.with(|m| m.fail_start = Some(Status::NO_DEVICE));
    assert_eq!(d.start().unwrap_err(), Status::NO_DEVICE);
    assert_eq!(
        d.tick(0),
        None,
        "no background retries of a start not begun"
    );
    assert_eq!(d.health(), Health::Ok);
    hw.with(|m| m.fail_start = None);
    d.start().unwrap();
}

#[test]
fn backoff_doubles_and_caps() {
    assert_eq!(backoff_ns(0), 250_000_000);
    assert_eq!(backoff_ns(1), 500_000_000);
    assert_eq!(backoff_ns(5), 8_000_000_000);
    assert_eq!(backoff_ns(100), 8_000_000_000);
}

#[test]
fn the_steady_state_allocates_nothing() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    let mut now = d.tick(0).unwrap();
    let mut sequence = 0u64;
    // A frame finished, published, read, returned and given back to the block, every tick; the
    // module's state read every second of them.
    let mut cycle = |d: &mut Rp1Csi2, now: &mut u64| {
        let buffer = (sequence % 4) as u32;
        // The frame's start time is the cycle's time, so the receiver measures a 500 ms frame period.
        let at = *now;
        hw.with(|m| {
            m.counters.frames += 1;
            m.finished.push(Finished {
                timestamp_ns: at,
                ..frame(buffer, sequence, sequence as u32)
            });
            m.set.clear();
            m.given_back.clear();
        });
        *now = d.tick(*now).unwrap();
        let got = frames.take_frame().expect("published");
        assert_eq!((got.buffer, got.sequence), (buffer, sequence));
        frames
            .return_buffer(buffer)
            .expect("the consumer holds this buffer");
        // The cycle's frame period is 500 ms, which the receiver measures. With no frame for 500 ms
        // the stop bound is `max(4 x 500 ms, 200 ms)` = 2 s, so the gap is not a stop: the bound
        // follows the period the frames show. The original test expectation (500 ms) is restored.
        *now = d.tick(*now + 500_000_000).unwrap();
        assert_eq!(d.counters().unwrap().dropped, 0);
        sequence += 1;
    };
    for _ in 0..16 {
        cycle(&mut d, &mut now);
    }
    let ((), allocated) = allocations(|| {
        for _ in 0..1000 {
            cycle(&mut d, &mut now);
        }
    });
    assert_eq!(
        allocated, 0,
        "frames, returns, counters and the health check"
    );
}

#[test]
fn no_isp_takes_the_frames_in_hardware() {
    let frames = MockStream::with_bytes(4, 4096);
    let (mut d, _hw) = driver_on(&frames);
    let mut name = [0xAAu8; 64];
    assert_eq!(CameraReceiver::feeds(&mut d, &mut name), Ok(0));
    assert_eq!(CameraReceiver::feeds(&mut d, &mut []), Ok(0));
}

#[test]
fn the_module_does_not_know_the_sensor_so_the_link_is_unknown() {
    let frames = MockStream::with_bytes(4, 4096);
    let (mut d, _hw) = driver_on(&frames);
    let mut name = [0u8; 64];
    assert_eq!(
        CameraReceiver::source(&mut d, &mut name),
        Err(Status::NOT_SUPPORTED)
    );
}

#[test]
fn layout_is_what_configure_set_and_nothing_before() {
    let frames = MockStream::with_bytes(4, 4096);
    let (mut d, _hw) = driver_on(&frames);
    assert_eq!(CameraReceiver::layout(&mut d), Ok(None));
    let set = d.configure(raw10(), Packing::Packed).unwrap();
    assert_eq!(CameraReceiver::layout(&mut d), Ok(Some(set)));
}

/// The embedded data stream: four buffers of its own, a line of 256 bytes each.
fn embedded_on(frames: &MockStream, embedded: &MockStream, bytes: u32) -> (Rp1Csi2, Hw) {
    let (driver, hw) = driver_on(frames);
    let embedded: StreamHandle = lemnos_core::Held::boxed(Box::new(embedded.clone()));
    (driver.with_embedded(embedded, bytes), hw)
}

#[test]
fn the_embedded_stream_is_named_only_when_the_board_declares_one() {
    let (mut plain, _) = driver();
    let mut name = [0u8; 16];
    assert_eq!(plain.embedded_stream(&mut name), Ok(0));

    let (mut d, _) = embedded_on(&stream(8), &stream(4), 256);
    let n = d.embedded_stream(&mut name).unwrap();
    assert_eq!(&name[..n], b"embedded");
    assert_eq!(
        d.embedded_stream(&mut name[..3]),
        Err(Status::BUFFER_TOO_SMALL)
    );
}

#[test]
fn start_makes_the_embedded_stream_and_gives_its_buffers_memory() {
    let frames = stream(8);
    let embedded = stream(4);
    let (mut d, hw) = embedded_on(&frames, &embedded, 256);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    assert_eq!(
        hw.with(|m| {
            let p = m.made[0];
            (p.embedded_buffers, p.embedded_frame_slots, p.embedded_bytes)
        }),
        (4, 4, 256),
        "the module makes the embedded stream with the board's buffers and the line's bytes"
    );
    assert_eq!(
        hw.with(|m| m.emb_set.clone()),
        [0, 1, 2, 3],
        "every embedded buffer has its memory before the block starts"
    );
}

#[test]
fn an_embedded_line_is_published_on_its_own_stream_with_its_frames_sequence() {
    let frames = stream(8);
    let embedded = stream(4);
    let (mut d, hw) = embedded_on(&frames, &embedded, 256);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| {
        m.emb_finished.push(Finished {
            buffer: 1,
            bytes: 256,
            sequence: 5,
            timestamp_ns: 2000,
            fence: 9,
        });
    });
    d.tick(0).unwrap();
    let got = embedded
        .take_frame()
        .expect("the line is on the embedded stream");
    assert_eq!((got.buffer, got.bytes, got.sequence), (1, 256, 5));
    assert!(
        frames.take_frame().is_none(),
        "the image stream got nothing"
    );
    assert!(embedded.take_frame().is_none());
}

#[test]
fn an_embedded_line_is_refused_without_a_length_the_channel_takes() {
    for bytes in [0, 24, sys::EMBEDDED_MAX + 16] {
        let (mut d, _) = embedded_on(&stream(8), &stream(4), bytes);
        d.configure(raw10(), Packing::Packed).unwrap();
        assert_eq!(
            d.start().unwrap_err(),
            Status::INVALID_ARGUMENT,
            "bytes {bytes}"
        );
    }
}

/// A client that starts the receiver and goes away leaves nothing running: the owner's going away
/// stops the block; another caller's leaves it running.
#[test]
fn a_caller_going_away_stops_the_receiver_it_started() {
    let (mut d, hw) = driver();
    d.configure(raw10(), Packing::Packed).unwrap();
    Lifecycle::caller(&mut d, CallerId(7));
    d.start().unwrap();
    let before = hw.with(|m| m.stopped);

    Lifecycle::caller_gone(&mut d, CallerId(8));
    assert_eq!(
        hw.with(|m| m.stopped),
        before,
        "another caller's going away leaves it running"
    );
    Lifecycle::caller_gone(&mut d, CallerId(7));
    assert_eq!(
        hw.with(|m| m.stopped),
        before + 1,
        "the owner's going away stops the block"
    );
    Lifecycle::caller_gone(&mut d, CallerId(7));
    assert_eq!(
        hw.with(|m| m.stopped),
        before + 1,
        "and nothing more once it is stopped"
    );
}

#[test]
fn check_config_names_the_bad_setting() {
    fn check(
        entries: &'static [(&'static str, ConfigValue<'static>)],
    ) -> core::result::Result<(), ConfigError<'static>> {
        <crate::Rp1Csi2 as Lifecycle>::check_config(&Config::new(entries))
    }
    assert!(check(&[]).is_ok());
    assert!(
        check(&[
            ("device", ConfigValue::Str("csi0")),
            ("embedded_bytes", ConfigValue::Int(4096))
        ])
        .is_ok()
    );
    assert!(check(&[("embedded_bytes", ConfigValue::Int(4_294_967_295))]).is_ok());

    let bogus = check(&[("bogus", ConfigValue::Int(1))]).unwrap_err();
    assert_eq!(bogus.key, "bogus");
    let near = check(&[("devce", ConfigValue::Str("csi0"))]).unwrap_err();
    assert_eq!((near.key, near.suggestion), ("devce", Some("device")));
    assert_eq!(
        check(&[("device", ConfigValue::Int(0))]).unwrap_err().key,
        "device"
    );
    for bad in ["", "a/b", "a\0b"] {
        let entries: &[(&str, ConfigValue)] = &[("device", ConfigValue::Str(bad))];
        let error = <crate::Rp1Csi2 as Lifecycle>::check_config(&Config::new(entries)).unwrap_err();
        assert_eq!(error.key, "device", "{bad:?}");
    }
    assert_eq!(
        check(&[("embedded_bytes", ConfigValue::Int(-1))])
            .unwrap_err()
            .key,
        "embedded_bytes"
    );
    assert_eq!(
        check(&[("embedded_bytes", ConfigValue::Int(4_294_967_296))])
            .unwrap_err()
            .key,
        "embedded_bytes"
    );
}

#[test]
fn a_receiver_with_no_node_is_refused_at_bind_as_absent_and_names_the_node() {
    // The real block, not a stand-in: a device name no board has, so no node exists to open. The
    // bind is refused with its reason and kind, before it could report running with nothing behind it.
    let reasons = std::sync::Mutex::new(Vec::new());
    let sink = |kind: lemnos_core::RefusalKind, args: core::fmt::Arguments<'_>| {
        reasons.lock().unwrap().push((kind, args.to_string()));
    };
    let entries: &[(&str, ConfigValue)] =
        &[("device", ConfigValue::Str("lemnos-test-absent-node"))];
    let cfg = Config::new(entries).with_refusals(lemnos_core::RefusalSink::new(&sink));
    let needs = crate::Rp1Csi2Needs {
        frames: None,
        embedded: None,
        _isp: None,
    };
    let bound = <crate::Rp1Csi2 as Lifecycle>::start(needs, &cfg);
    assert!(bound.is_err(), "a bind with no node must be refused");
    assert_eq!(
        reasons.lock().unwrap().as_slice(),
        [(
            lemnos_core::RefusalKind::Absent,
            "no receiver node /dev/lemnos-rp1-csi2-lemnos-test-absent-node".to_string()
        )]
    );
}

#[test]
fn a_streaming_receiver_resumes_streaming_with_its_link_packing_owner_and_numbering() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Unpacked16).unwrap();
    Lifecycle::caller(&mut d, CallerId(7));
    d.start().unwrap();
    hw.with(|m| m.finished.push(frame(0, 0, 1)));
    d.tick(0).unwrap();
    hw.with(|m| m.finished.push(frame(1, 1, 2)));
    d.tick(1_000_000).unwrap();
    assert_eq!(frames.take_frame().map(|f| f.sequence), Some(0));
    assert_eq!(frames.take_frame().map(|f| f.sequence), Some(1));
    // The consumer gives its two frames back: the stream's buffers are its own again.
    frames
        .return_buffer(0)
        .expect("the consumer holds this buffer");
    frames
        .return_buffer(1)
        .expect("the consumer holds this buffer");
    let record = Lifecycle::resume_record(&d).expect("a receiver keeps a record");
    drop(d);

    // A new instance on the same frames stream: the block is started again from nothing, so its
    // own count begins at zero, and the frame numbering carries on from the record.
    let (mut fresh, hw2) = driver_on(&frames);
    assert!(
        Lifecycle::resume(&mut fresh, &record),
        "the receiver resumes"
    );
    assert_eq!(
        fresh.link,
        Some(raw10()),
        "the link is configured as it was"
    );
    assert_eq!(fresh.packing, Packing::Unpacked16);
    assert_eq!(fresh.state, crate::State::Streaming { next_check: None });
    assert_eq!(fresh.owner, Some(CallerId(7)), "the owner the record names");
    assert_eq!(hw2.with(|m| m.started), 1, "the block was started again");
    // The block's own count restarted at zero: this is its first frame, on a buffer the resumed
    // receiver holds (the consumer gave buffers 0 and 1 back before the rebind).
    hw2.with(|m| m.finished.push(frame(0, 0, 3)));
    fresh.tick(2_000_000).unwrap();
    assert_eq!(
        frames.take_frame().map(|f| f.sequence),
        Some(2),
        "the first frame after the resume carries on from the record: not 0 again"
    );
}

#[test]
fn a_block_that_refuses_to_start_on_resume_is_a_fresh_start_and_numbering_starts_again() {
    // The real case: the block is not running when the rebind comes back, so its start is refused.
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| m.finished.push(frame(0, 0, 1)));
    d.tick(0).unwrap();
    let record = Lifecycle::resume_record(&d).expect("a record");
    drop(d);

    let (mut fresh, hw2) = driver_on(&frames);
    hw2.with(|m| m.fail_start = Some(Status::IO));
    assert!(
        !Lifecycle::resume(&mut fresh, &record),
        "a refused start is not resumed"
    );
    assert_eq!((fresh.state, fresh.link), (crate::State::Stopped, None));
    assert_eq!(
        fresh.relay.next_sequence(),
        0,
        "nothing is carried over from the record"
    );

    // A consumer's own configure and start work once the block answers again.
    hw2.with(|m| m.fail_start = None);
    fresh.configure(raw10(), Packing::Packed).unwrap();
    fresh.start().unwrap();
    assert_eq!(fresh.state, crate::State::Streaming { next_check: None });
}

#[test]
fn a_stopped_receiver_keeps_its_link_and_does_not_start_the_block() {
    let frames = stream(4);
    let (mut d, _hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    let record = Lifecycle::resume_record(&d).expect("a record");

    let (mut fresh, hw2) = driver_on(&frames);
    assert!(Lifecycle::resume(&mut fresh, &record));
    assert_eq!(fresh.link, Some(raw10()));
    assert_eq!(fresh.state, crate::State::Stopped);
    assert_eq!(
        hw2.with(|m| m.started),
        0,
        "a receiver that was not started is not started"
    );
}

#[test]
fn a_record_that_does_not_decode_is_not_restored() {
    let frames = stream(4);
    let (mut d, _hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    let good = Lifecycle::resume_record(&d).expect("a record");
    let short = lemnos_core::ResumeRecord::new(&good.bytes()[..20]).unwrap();
    let mut other_version = good.bytes().to_vec();
    other_version[0] = 2;
    let other_version = lemnos_core::ResumeRecord::new(&other_version).unwrap();
    let mut bad_packing = good.bytes().to_vec();
    bad_packing[43] = 7;
    let bad_packing = lemnos_core::ResumeRecord::new(&bad_packing).unwrap();
    for record in [short, other_version, bad_packing] {
        let (mut fresh, _) = driver_on(&frames);
        assert!(!Lifecycle::resume(&mut fresh, &record));
        assert_eq!(
            fresh.link, None,
            "nothing is restored from a record it refuses"
        );
    }
}
/// A finished frame of `buffer`, as the block publishes one.
fn finished(buffer: u32) -> Finished {
    Finished {
        buffer,
        bytes: 1,
        sequence: 0,
        timestamp_ns: 0,
        fence: 1,
    }
}

#[test]
fn a_taken_frame_is_held_until_it_is_given_back_once() {
    let hw = Hw::default();
    let mut h = hw.clone();
    hw.with(|m| m.finished.push(finished(3)));
    assert!(h.next_frame(Channel::Image).unwrap().is_some());
    assert_eq!(
        hw.with(|m| m.held.clone()),
        [3],
        "taking a frame holds its buffer"
    );
    h.give_back(Channel::Image, 3, 1).unwrap();
    assert_eq!(
        hw.with(|m| (m.held.len(), m.given_back.clone())),
        (0, vec![(3, 1)])
    );
}

#[test]
fn a_double_release_and_a_release_of_a_buffer_never_taken_are_refused() {
    let hw = Hw::default();
    let mut h = hw.clone();
    hw.with(|m| m.finished.push(finished(5)));
    h.next_frame(Channel::Image).unwrap();
    h.give_back(Channel::Image, 5, 1).unwrap();
    assert_eq!(
        h.give_back(Channel::Image, 5, 1).unwrap_err(),
        Status::INVALID_ARGUMENT,
        "a second release of the same buffer is refused, as the shm ring refuses it"
    );
    assert_eq!(
        h.give_back(Channel::Image, 6, 1).unwrap_err(),
        Status::INVALID_ARGUMENT,
        "a release of a buffer the stream never took is refused"
    );
    assert_eq!(
        hw.with(|m| m.given_back.len()),
        1,
        "only the valid release reached the block"
    );
}

#[test]
fn a_frame_whose_buffer_wait_ends_after_a_newer_frame_is_dropped_not_published_late() {
    use crate::relay::Relay;
    // Five buffers: the driver may have two frames in hand (`max(B - 3, 1)`), which this needs:
    // frame 5 waits in hand while frame 6 is taken. On a smaller pool the ring takes no second
    // frame while one waits, so the order cannot turn.
    let mut frames = stream(5);
    let hw = Hw::default();
    let mut h = hw.clone();
    h.make(&StartParams {
        lanes: 2,
        mbps: 800,
        vc: 0,
        data_type: 0x2b,
        width: 1280,
        height: 800,
        stride: 1600,
        size: 1_280_000,
        unpack16: false,
        buffers: 5,
        frame_slots: 8,
        embedded_buffers: 0,
        embedded_frame_slots: 0,
        embedded_bytes: 0,
    })
    .unwrap();
    // Buffer 0 is the block's until its wait ends; buffer 1 settles at once.
    hw.with(|m| m.answer = Some((0, Set::Busy)));
    let mut relay = Relay::new(Channel::Image);
    relay.restart(5);
    relay.take(&mut frames, &mut h).unwrap();
    let frame = |buffer, sequence| Finished {
        buffer,
        bytes: 1,
        sequence,
        timestamp_ns: 0,
        fence: 1,
    };
    // Each finished frame is taken from the block's stream first, as the driver takes it.
    let taken = |h: &mut Hw, f: Finished| {
        h.with(|m| m.finished.push(f));
        h.next_frame(Channel::Image).unwrap().unwrap()
    };
    let f5 = taken(&mut h, frame(0, 5));
    assert!(
        !relay.finished(&f5, &mut frames, &mut h).unwrap(),
        "frame 5's buffer is still the block's, so it waits"
    );
    let f6 = taken(&mut h, frame(1, 6));
    assert!(
        relay.finished(&f6, &mut frames, &mut h).unwrap(),
        "frame 6 is ready and published first"
    );
    hw.with(|m| m.answer = Some((0, Set::Done)));
    relay.settle(0, &mut frames, &mut h).unwrap();
    assert!(
        !relay.finished(&f5, &mut frames, &mut h).unwrap(),
        "frame 5 finished after frame 6 was published: dropped, never published late"
    );
    let published: Vec<u64> = std::iter::from_fn(|| frames.take_frame())
        .map(|f| f.sequence)
        .collect();
    assert_eq!(
        published,
        [6],
        "published sequence numbers never go backwards"
    );
    assert_eq!(
        relay.lost(),
        2,
        "each finish that reaches no one is counted: frame 5's first finish, and its late one"
    );
}

/// Ticks every 10 ms from `from` (exclusive) to `to` (inclusive). Returns the last time ticked.
fn tick_to(d: &mut Rp1Csi2, from: u64, to: u64) -> u64 {
    let mut t = from;
    while t < to {
        t += 10_000_000;
        d.tick(t).unwrap();
    }
    t
}

/// A stream of four buffers, started and ticked once, with four frames taken and kept: the
/// consumer holds every buffer. Returns the driver, the block and the stream, and the time after
/// the last frame's tick.
fn started_with_every_buffer_held() -> (Rp1Csi2, Hw, MockStream, u64) {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    let mut now = 0;
    for sequence in 0..4 {
        hw.with(|m| {
            m.finished
                .push(frame(sequence as u32, sequence, sequence as u32))
        });
        now += 1_000_000;
        d.tick(now).unwrap();
        assert_eq!(
            frames.take_frame().map(|f| f.sequence),
            Some(sequence),
            "the consumer takes frame {sequence} and keeps it"
        );
    }
    (d, hw, frames, now)
}

/// A consumer that holds every buffer past the frame-stop bound is no frame stop, and health says
/// the producer is waiting on what the consumer holds, with the count. Fails before the starvation
/// rule: the stop was judged on a buffer the block could take again, after the bound.
#[test]
fn a_consumer_holding_every_buffer_past_the_bound_is_no_stop_and_health_names_the_count() {
    let (mut d, hw, _frames, now) = started_with_every_buffer_held();
    tick_to(&mut d, now, 900_000_000);
    assert_eq!(
        hw.with(|m| m.made.len()),
        1,
        "the holds are no stop: the stream is not restarted"
    );
    match d.health() {
        Health::Degraded(reason) => assert!(
            reason.contains("waiting") && reason.contains("(4 held)"),
            "the reason names the wait and the count: {reason}"
        ),
        other => panic!("a producer waiting on the consumer says so: {other:?}"),
    }
}

/// A consumer that has held every buffer for longer than `HELD_BOUND_NS` (the frames are far
/// shorter than a quarter of it) stalls the stream, and the stall is the consumer's: health held
/// with the count, figures with the count and how long, and no restart (a restart cannot take back
/// what the consumer holds). A buffer given back ends it. Fails before the held stall: health
/// stayed degraded, so the stream never stalled and its consumer was never told.
#[test]
fn a_consumer_holding_every_buffer_past_one_second_stalls_the_stream_as_its_own() {
    let (mut d, hw, frames, now) = started_with_every_buffer_held();
    let now = tick_to(&mut d, now, 1_000_000_000);
    assert!(
        matches!(d.health(), Health::Degraded(_)),
        "inside the bound the holds are no stall: {:?}",
        d.health()
    );
    let now = tick_to(&mut d, now, 1_100_000_000);
    match d.health() {
        Health::Held(reason) => assert!(
            reason.contains("consumer holds every buffer") && reason.contains("(4 held)"),
            "the reason names the consumer and the count: {reason}"
        ),
        other => panic!("past the bound the holds stall the stream: {other:?}"),
    }
    let figures = lemnos_core::Lifecycle::figures(&d);
    let figure = |name: &str| figures.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
    assert_eq!(figure("consumer_held"), Some(4), "{figures:?}");
    assert_eq!(figure("buffers"), Some(4), "{figures:?}");
    assert!(
        figure("held_ms").is_some_and(|ms| ms > 1_000),
        "{figures:?}"
    );
    assert_eq!(
        hw.with(|m| m.made.len()),
        1,
        "and the receiver is not restarted"
    );
    frames.return_buffer(0).unwrap();
    d.tick(now + 1_000_000).unwrap();
    assert_eq!(d.health(), Health::Ok, "a buffer back ends the stall");
}

/// As [`started_with_every_buffer_held`], with the block's frames `period_ns` apart, so the
/// receiver measures that period.
fn every_buffer_held_at(period_ns: u64) -> (Rp1Csi2, MockStream, u64) {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    let mut now = 0;
    for sequence in 0..4u64 {
        now += period_ns;
        hw.with(|m| {
            m.finished.push(Finished {
                timestamp_ns: 1_000 + sequence * period_ns,
                ..frame(sequence as u32, sequence, sequence as u32)
            });
        });
        d.tick(now).unwrap();
        assert_eq!(frames.take_frame().map(|f| f.sequence), Some(sequence));
    }
    (d, frames, now)
}

/// A slow mode (or a long exposure) is not taken for a hold: with frames 400 ms apart the bound is
/// four of them, 1.6 s, not 1 s. Held 1.2 s, the device is not held; held 1.7 s, it is. Fails with
/// a fixed 1 s bound: held at 1.2 s.
#[test]
fn the_held_bound_is_four_measured_frame_periods_when_that_is_longer_than_one_second() {
    let (mut d, _frames, now) = every_buffer_held_at(400_000_000);
    let then = tick_to(&mut d, now, now + 1_200_000_000);
    assert!(
        matches!(d.health(), Health::Degraded(_)),
        "1.2 s inside four 400 ms frames is no hold: {:?}",
        d.health()
    );
    tick_to(&mut d, then, now + 1_700_000_000);
    assert!(
        matches!(d.health(), Health::Held(_)),
        "past 1.6 s it is: {:?}",
        d.health()
    );
}

/// The bound: the larger of 1 s and four frame periods, measured, or the mode's nominal one before
/// two frames; 1 s with neither.
#[test]
fn the_held_bound_takes_the_measured_period_then_the_nominal_then_one_second() {
    assert_eq!(held_bound_ns(None, None), HELD_BOUND_NS);
    assert_eq!(held_bound_ns(None, Some(8_333_333)), HELD_BOUND_NS);
    assert_eq!(held_bound_ns(None, Some(400_000_000)), 1_600_000_000);
    let link = raw10();
    let nominal = nominal_period_ns(&link).unwrap();
    assert_eq!(
        held_bound_ns(Some(&link), None),
        (nominal * HELD_PERIODS).max(HELD_BOUND_NS)
    );
    assert_eq!(
        held_bound_ns(Some(&link), Some(400_000_000)),
        1_600_000_000,
        "a measured period comes before the nominal"
    );
}

/// A stall that begins while buffers are held is judged one bound after a buffer comes back, not at
/// the first check after the last frame. The release is one tick before a check, so a judgement on
/// the old clock would be at that check (5 s); the new one waits for the bound and the check at 6 s.
/// Fails before the starvation rule: the restart was judged at 5 s, and health was failed then.
#[test]
fn a_stall_that_begins_while_buffers_are_held_is_judged_one_bound_after_one_is_released() {
    let (mut d, hw, frames, now) = started_with_every_buffer_held();
    let now = tick_to(&mut d, now, 4_990_000_000);
    frames.return_buffer(0).unwrap();
    d.tick(now + 10_000_000).unwrap();
    assert_eq!(
        d.health(),
        Health::Ok,
        "the check at 5 s is inside the bound from the release"
    );
    tick_to(&mut d, now + 10_000_000, 6_000_000_000);
    assert!(
        matches!(d.health(), Health::Failed(reason) if reason.contains("no frame arrived within the bound")),
        "a real stall with a buffer free is judged at the 6 s check: {:?}",
        d.health()
    );
    tick_to(&mut d, 6_000_000_000, 6_500_000_000);
    assert_eq!(
        hw.with(|m| m.made.len()),
        2,
        "and the receiver is restarted"
    );
    assert_eq!(d.health(), Health::Ok);
}

/// A real stall with buffers free is still detected at the first check past the bound, while the
/// consumer holds some of the buffers (the producer keeps the rest).
#[test]
fn a_real_stall_with_a_buffer_free_is_still_judged_while_the_consumer_holds_others() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    for sequence in 0..2 {
        hw.with(|m| {
            m.finished
                .push(frame(sequence as u32, sequence, sequence as u32))
        });
        d.tick(0).unwrap();
        assert!(
            frames.take_frame().is_some(),
            "the consumer keeps frame {sequence}"
        );
    }
    tick_to(&mut d, 0, 1_000_000_000);
    assert!(
        matches!(d.health(), Health::Failed(reason) if reason.contains("no frame arrived within the bound")),
        "two buffers are free, no frame came: a stall, {:?}",
        d.health()
    );
}

/// A forced real stall and a recovery restart: the next frame's sequence is above the last one
/// delivered, because the new module stream's numbering from zero is carried on from where the
/// stream was. Fails before the carry: the first frame after the restart was numbered 0 again.
#[test]
fn a_recovery_restart_carries_the_frame_sequence_on() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    d.tick(0).unwrap();
    for sequence in 0..3u64 {
        hw.with(|m| {
            m.finished
                .push(frame(sequence as u32, sequence, sequence as u32))
        });
        d.tick(0).unwrap();
        let got = frames.take_frame().expect("published");
        assert_eq!(got.sequence, sequence);
        frames.return_buffer(got.buffer).unwrap();
    }
    // No frame comes with every buffer free: judged at the first check past the bound, restarted
    // after the backoff.
    let now = tick_to(&mut d, 0, 1_000_000_000);
    assert!(matches!(d.health(), Health::Failed(_)));
    let now = tick_to(&mut d, now, 1_300_000_000);
    assert_eq!(hw.with(|m| m.made.len()), 2, "the receiver was restarted");
    hw.with(|m| m.finished.push(frame(0, 0, 7)));
    d.tick(now).unwrap();
    let got = frames.take_frame().expect("published after the restart");
    assert_eq!(
        got.sequence, 3,
        "the new stream's first frame is numbered on from the last delivered one (2)"
    );
}

/// The kernel holds the block wedged after a stop it couldn't confirm: health says so, a start is
/// refused with the kernel's counts in words, and the driver keeps looking on its backoff until the
/// kernel has seen the DMA stop. Then health is back and the receiver starts.
#[test]
fn a_wedged_block_fails_health_refuses_start_with_words_and_recovers_when_the_kernel_does() {
    let frames = stream(4);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    let wedge = sys::DmaPart {
        state: sys::DMA_WEDGED,
        stop: sys::STOP_UNCONFIRMED,
        stop_us: 266_000,
        bound_us: 266_000,
        pinned: 9,
        reserved: 0,
        pinned_bytes: 11_538_432,
    };
    hw.with(|m| m.dma.csi2 = wedge);
    d.stop().unwrap();
    assert!(matches!(d.health(), Health::Failed(why) if why.contains("not confirmed")));

    assert_eq!(
        d.start(),
        Err(Status::IO),
        "the kernel refuses START while wedged"
    );
    let why = d.why.clone().expect("words for the refusal");
    assert!(
        why.contains("266000 us") && why.contains("9 buffers (11538432 bytes)"),
        "the refusal names the bound and the pinned pool: {why}"
    );
    d.stop().unwrap();

    // Stopped and wedged: the driver looks again on its backoff, and is still failed.
    let first = d.tick(0).expect("a look is due while wedged");
    assert_eq!(first, backoff_ns(0));
    assert_eq!(d.tick(first), Some(first + backoff_ns(1)));
    assert!(matches!(d.health(), Health::Failed(_)));

    // The kernel saw the late frame end: the next look finds it, and the wedge is over.
    hw.with(|m| {
        m.dma.csi2 = sys::DmaPart {
            state: sys::DMA_IDLE,
            stop: sys::STOP_LATE,
            ..wedge
        }
    });
    assert_eq!(
        d.tick(first + backoff_ns(1)),
        None,
        "nothing more to look for"
    );
    assert_eq!(d.health(), Health::Ok);
    d.start().unwrap();
    assert_eq!(d.state, crate::State::Streaming { next_check: None });
}

/// A relay over a stream of `buffers` buffers, every one taken and settled, as the driver has them
/// after a start: each is the driver's on the consumer's memory.
fn settled_relay(buffers: u32) -> (crate::relay::Relay, MockStream, Hw) {
    let frames = stream(buffers);
    let mut hw = Hw::default();
    hw.make(&StartParams {
        lanes: 2,
        mbps: 800,
        vc: 0,
        data_type: 0x2b,
        width: 64,
        height: 32,
        stride: 80,
        size: 2560,
        unpack16: false,
        buffers,
        frame_slots: 8,
        embedded_buffers: 0,
        embedded_frame_slots: 0,
        embedded_bytes: 0,
    })
    .unwrap();
    let mut relay = crate::relay::Relay::new(Channel::Image);
    relay.restart(buffers);
    let mut endpoint = frames.clone();
    relay.take(&mut endpoint, &mut hw).unwrap();
    (relay, frames, hw)
}

fn begun(count: u64, buffer: Option<u32>) -> crate::hw::InProgress {
    crate::hw::InProgress {
        count,
        start_ns: 7_000 + count,
        buffer,
    }
}

/// A finished frame of `buffer` with its sequence and length, stamped from the start time.
fn finished_at(buffer: u32, sequence: u64, bytes: u32) -> Finished {
    Finished {
        buffer,
        bytes,
        sequence,
        timestamp_ns: 7_001 + sequence,
        fence: 1,
    }
}

/// Moves `f` through the block's stand-in ring to the relay, as the pump does.
fn finish(relay: &mut crate::relay::Relay, frames: &MockStream, hw: &mut Hw, f: Finished) -> bool {
    hw.with(|m| m.finished.push(f));
    let taken = hw.next_frame(Channel::Image).unwrap().unwrap();
    let mut endpoint = frames.clone();
    relay.finished(&taken, &mut endpoint, hw).unwrap()
}

fn starts_said(frames: &MockStream) -> Vec<(u32, u64, lemnos_hal::StartState)> {
    std::iter::from_fn(|| frames.take_start())
        .map(|s| (s.buffer, s.sequence, s.state))
        .collect()
}

#[test]
fn a_frame_start_is_said_once_with_its_buffer_and_sequence_and_ends_with_its_frame() {
    use lemnos_hal::StartState::Started;
    let (mut relay, frames, mut hw) = settled_relay(4);
    let mut endpoint = frames.clone();
    relay.started(&begun(1, Some(2)), &mut endpoint);
    let said: Vec<_> = std::iter::from_fn(|| frames.take_start()).collect();
    assert_eq!(
        said,
        [lemnos_hal::StreamStart {
            buffer: 2,
            sequence: 0,
            start_ns: 7_001,
            state: Started
        }]
    );
    // Read again before the frame ends: the same start, not said again.
    relay.started(&begun(1, Some(2)), &mut endpoint);
    assert!(starts_said(&frames).is_empty(), "a start is said once");
    assert!(finish(
        &mut relay,
        &frames,
        &mut hw,
        finished_at(2, 0, 2560)
    ));
    let frame = frames.take_frame().expect("the frame");
    assert_eq!((frame.buffer, frame.sequence), (2, 0));
    assert!(
        starts_said(&frames).is_empty(),
        "the published frame ends its start: nothing more is said"
    );
    // A start read after its frame finished is not said: the frame was.
    relay.started(&begun(1, Some(2)), &mut endpoint);
    assert!(starts_said(&frames).is_empty());
}

#[test]
fn a_start_with_no_buffer_or_one_the_driver_does_not_hold_is_not_said() {
    let (mut relay, frames, mut hw) = settled_relay(4);
    let mut endpoint = frames.clone();
    relay.started(&begun(1, None), &mut endpoint);
    assert!(
        starts_said(&frames).is_empty(),
        "a start with no buffer is a drop: nothing to say"
    );
    // Frame 1 is published into buffer 3 and the consumer keeps it: a start naming buffer 3 now
    // could not be the consumer's frame.
    assert!(finish(
        &mut relay,
        &frames,
        &mut hw,
        finished_at(3, 1, 2560)
    ));
    assert!(frames.take_frame().is_some());
    relay.started(&begun(3, Some(3)), &mut endpoint);
    assert!(
        starts_said(&frames).is_empty(),
        "the driver does not hold buffer 3"
    );
}

#[test]
fn a_start_whose_frame_is_not_published_is_said_abandoned() {
    use lemnos_hal::StartState::{Abandoned, Started};
    // Five buffers, so the ring lets the driver have two frames in hand.
    let (mut relay, frames, mut hw) = settled_relay(5);
    let mut endpoint = frames.clone();
    // Frame 0 starts into buffer 1; the consumer leaves while the block writes it, so its frame
    // reaches no one.
    relay.started(&begun(1, Some(1)), &mut endpoint);
    frames.change_consumer();
    assert!(!finish(
        &mut relay,
        &frames,
        &mut hw,
        finished_at(1, 0, 2560)
    ));
    assert_eq!(starts_said(&frames), [(1, 0, Started), (1, 0, Abandoned)]);
}

#[test]
fn a_newer_frame_ends_every_older_start_and_a_stop_ends_the_rest() {
    use lemnos_hal::StartState::{Abandoned, Started};
    let (mut relay, frames, mut hw) = settled_relay(5);
    let mut endpoint = frames.clone();
    relay.started(&begun(1, Some(0)), &mut endpoint);
    relay.started(&begun(2, Some(1)), &mut endpoint);
    assert_eq!(starts_said(&frames), [(0, 0, Started), (1, 1, Started)]);
    // Frame 1 finishes and frame 0's finish never came: frames go out in rising sequence, so
    // frame 0 will not be published, and its start ends.
    assert!(finish(
        &mut relay,
        &frames,
        &mut hw,
        finished_at(1, 1, 2560)
    ));
    assert_eq!(starts_said(&frames), [(0, 0, Abandoned)]);
    assert_eq!(frames.take_frame().map(|f| f.sequence), Some(1));
    relay.started(&begun(3, Some(2)), &mut endpoint);
    relay.started(&begun(4, Some(3)), &mut endpoint);
    assert_eq!(starts_said(&frames), [(2, 2, Started), (3, 3, Started)]);
    relay.abandon_open(&mut endpoint);
    assert_eq!(
        starts_said(&frames),
        [(2, 2, Abandoned), (3, 3, Abandoned)],
        "a stop ends every open start, oldest first"
    );
    relay.abandon_open(&mut endpoint);
    assert!(starts_said(&frames).is_empty(), "and each once");
}

#[test]
fn a_full_table_of_open_starts_ends_its_oldest() {
    use lemnos_hal::StartState::{Abandoned, Started};
    let (mut relay, frames, _hw) = settled_relay(8);
    let mut endpoint = frames.clone();
    for count in 1..=5u64 {
        relay.started(&begun(count, Some(count as u32)), &mut endpoint);
    }
    let said = starts_said(&frames);
    assert_eq!(
        said,
        [
            (1, 0, Started),
            (2, 1, Started),
            (3, 2, Started),
            (4, 3, Started),
            (1, 0, Abandoned),
            (5, 4, Started)
        ],
        "four starts open at most: the fifth ends the oldest first"
    );
}

#[test]
fn the_driver_says_each_start_from_its_pump_and_ends_open_ones_at_stop() {
    use lemnos_hal::StartState::{Abandoned, Started};
    let frames = stream(8);
    let (mut d, hw) = driver_on(&frames);
    d.configure(raw10(), Packing::Packed).unwrap();
    d.start().unwrap();
    hw.with(|m| m.in_progress = Some(begun(1, Some(0))));
    d.tick(1).unwrap();
    assert_eq!(starts_said(&frames), [(0, 0, Started)]);
    // Steady state allocates nothing: a pump that reads the same start says nothing more.
    let ((), allocated) = allocations(|| {
        d.tick(2).unwrap();
    });
    assert_eq!(allocated, 0, "a pump that reads a start allocates nothing");
    d.stop().unwrap();
    assert_eq!(starts_said(&frames), [(0, 0, Abandoned)]);
}
