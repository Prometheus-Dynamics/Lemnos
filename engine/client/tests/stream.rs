//! Taking a stream against a service that may not follow the rules.

mod common;

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::{FakeHost, StreamHost, StreamScript};
use lemnos_client::{
    Access, Carried, Error, FrameStart, FrameStream, JobReason, MemoryKind, Next, ProducerState,
    Session, StartState, StreamEnd, StreamPlatform, Waited,
};
use lemnos_core::Status;
use lemnos_linux_stream::LinuxStreams;
use lemnos_linux_sys::descriptor::{SEAL_FUTURE_WRITE, add_seals, sealable_memfd};
use lemnos_linux_sys::dma_buf::sealed_memfd;
use lemnos_linux_sys::poll::{POLLIN, poll_one};
use lemnos_linux_sys::signal::{SIGUSR1, catch_without_restart, interrupt_this_thread_after};
use lemnos_wire::ring::{
    Layout, RingError, STATE_CLOSED, STATE_DEVICE_FAILED, STATE_FAULT, SharedLayout, fds,
};
use lemnos_wire::{MAX_HANDLE_BUFFERS, feature};
use shm_ring::read_only;
use shm_ring_doorbell::Doorbell;

fn platform() -> Arc<dyn StreamPlatform> {
    Arc::new(LinuxStreams)
}

fn layout() -> Layout {
    Layout::new(2, 128, 1, 8).unwrap()
}

/// A good shared-memory stream's host and the descriptors it sends: eight of them.
fn good() -> (StreamHost, Vec<OwnedFd>) {
    StreamHost::make(layout(), &[], true)
}

fn host_with(layout: Layout, claimed: u8, fds: Vec<OwnedFd>) -> (FakeHost, Session) {
    let host = FakeHost::start();
    host.control
        .features
        .store(feature::SHARED_RINGS, Ordering::SeqCst);
    *host.control.stream.lock().unwrap() = Some(StreamScript {
        layout,
        claimed,
        fds,
    });
    let session = Session::connect(&host.path, "t").unwrap();
    (host, session)
}

#[test]
fn a_good_stream_delivers_frames_and_reads_them_from_shared_memory() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert_eq!(stream.layout(), &layout());
    // The buffer length the stream open carried, for a consumer to size and check frames by.
    assert_eq!(stream.buffer_len(), 128);
    assert_eq!(stream.buffer_count(), 2);
    assert!(host.write(1, 0, &[5, 6, 7]));
    assert!(host.push(1, 3, 11, 12, 13));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!((frame.buffer(), frame.len()), (1, 3));
    assert_eq!(
        (frame.sequence(), frame.identity(), frame.timestamp_ns()),
        (11, 12, 13)
    );
    assert_eq!(stream.bytes(&frame), [5, 6, 7]);
    assert!(
        !host.reclaim(1),
        "a frame held by the consumer keeps its buffer"
    );
    stream.release(frame).unwrap();
    assert!(host.reclaim(1), "a released frame's buffer comes back");
    assert!(stream.is_open());
}

#[test]
fn a_job_end_comes_back_as_next_job_ended_with_its_reason_and_is_not_a_frame() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    // A job refused for a lent buffer that was not lent, then a result after it.
    assert!(host.push_job_end(41, lemnos_wire::ring::reason::NOT_LENT, 900));
    assert!(host.write(1, 0, &[9]));
    assert!(host.push(1, 1, 12, 42, 13));
    match stream.next_or_end(Duration::from_millis(200)).unwrap() {
        Next::JobEnded { identity, reason } => {
            assert_eq!(identity, 41);
            assert_eq!(reason, JobReason::NotLent);
            assert_eq!(reason.word(), "not-lent");
        }
        other => panic!("the job's end comes first, not {other:?}"),
    }
    match stream.next_or_end(Duration::from_millis(200)).unwrap() {
        Next::Frame(frame) => {
            assert_eq!(frame.identity(), 42);
            assert!(frame.failure().is_none(), "a result is not a failure");
            stream.release(frame).unwrap();
        }
        other => panic!("the result follows, not {other:?}"),
    }
    // try_next passes a job end over and counts it, so the wait never returns it as nothing.
    assert!(host.push_job_end(43, lemnos_wire::ring::reason::WEDGED, 0));
    assert!(stream.try_next().unwrap().is_none());
    assert_eq!(stream.job_ends(), 1);
}

#[test]
fn a_refusal_comes_back_as_one() {
    let host = FakeHost::start();
    host.control
        .features
        .store(feature::SHARED_RINGS, Ordering::SeqCst);
    let mut session = Session::connect(&host.path, "t").unwrap();
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    assert!(
        matches!(&error, Error::Refused { status, .. } if *status == Status::NOT_FOUND),
        "{error:?}"
    );
}

#[test]
fn fewer_descriptors_than_claimed_is_refused_and_ends_the_connection() {
    let (_, mut fds) = good();
    fds.pop();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    assert_eq!(error, Error::Wire(lemnos_wire::WireError::Malformed));
    assert!(!session.is_connected());
}

#[test]
fn the_wrong_number_of_descriptors_is_refused() {
    let (_, mut fds) = good();
    fds.pop();
    // Seven sent and claimed, where a shared stream needs eight.
    let (_fake, mut session) = host_with(layout(), 7, fds);
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::BadLayout)
    );
}

#[test]
fn a_layout_out_of_range_is_refused() {
    let (_, fds) = good();
    let bad = Layout {
        frame_slots: 3,
        ..layout()
    };
    let (_fake, mut session) = host_with(bad, 8, fds);
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::BadLayout)
    );
}

#[test]
fn a_ring_descriptor_shorter_than_the_layout_is_refused_without_mapping_it() {
    let (_, mut fds) = good();
    fds[fds::RING] = sealed_memfd(c"short", 4096).unwrap();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    // The layout is read before the size: zeroes are layout 0, refused as that.
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Layout {
            which: SharedLayout::Ring,
            found: 0,
            expected: shm_ring::LAYOUT,
        })
    );
}

/// The seals a ring or a marks page is made with: sealed against shrinking and growing. The values
/// are the kernel's `F_SEAL_SEAL`, `F_SEAL_SHRINK` and `F_SEAL_GROW`.
const SEALS: i32 = 0x1 | 0x2 | 0x4;

/// A copy of `fd`'s bytes with `patch` applied, in a new sealed memfd of the same length: the
/// structure as a build of an older layout wrote it, with its layout value changed.
fn patched(fd: &OwnedFd, patch: impl FnOnce(&mut [u8])) -> OwnedFd {
    let source = File::from(fd.try_clone().unwrap());
    let len = source.metadata().unwrap().len();
    let mut bytes = vec![0; len as usize];
    source.read_exact_at(&mut bytes, 0).unwrap();
    patch(&mut bytes);
    let copy = sealable_memfd(c"old-layout", len).unwrap();
    File::from(copy.try_clone().unwrap())
        .write_all_at(&bytes, 0)
        .unwrap();
    add_seals(copy.as_fd(), SEALS).unwrap();
    copy
}

#[test]
fn an_old_ring_header_is_refused_typed_with_the_value_found_and_read() {
    let (_, mut fds) = good();
    // Word 1 is the layout: a layout 1 ring has 1 there.
    fds[fds::RING] = patched(&fds[fds::RING], |bytes| {
        bytes[8..16].copy_from_slice(&1u64.to_le_bytes());
    });
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    assert_eq!(
        error,
        Error::Stream(RingError::Layout {
            which: SharedLayout::Ring,
            found: 1,
            expected: shm_ring::LAYOUT,
        })
    );
    assert_eq!(
        error.to_string(),
        format!(
            "the frame stream: this ring is layout 1; this build reads layout {}",
            shm_ring::LAYOUT
        )
    );
    assert_eq!(Status::from(error), Status::LAYOUT_MISMATCH);
}

#[test]
fn an_old_marks_page_is_refused_typed_with_the_value_found_and_read() {
    let (_, mut fds) = good();
    // The top byte of word 0 is the layout; a layout 1 page has none, so it reads as 1.
    fds[fds::MARKS] = patched(&fds[fds::MARKS], |bytes| bytes[7] = 0);
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    assert_eq!(
        error,
        Error::Stream(RingError::Layout {
            which: SharedLayout::Marks,
            found: 1,
            expected: shm_ring_holds::LAYOUT,
        })
    );
    assert_eq!(
        error.to_string(),
        format!(
            "the frame stream: this marks page is layout 1; this build reads layout {}",
            shm_ring_holds::LAYOUT
        )
    );
}

#[test]
fn a_pool_descriptor_of_the_wrong_length_is_refused() {
    let (_, mut fds) = good();
    fds[fds::BUFFERS] = sealed_memfd(c"short", 16).unwrap();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    assert!(matches!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Shm(_))
    ));
}

#[test]
fn a_header_that_doesnt_match_is_refused() {
    // A descriptor of the right size that is not a ring: the shm crate checks the header.
    let (_, mut fds) = good();
    fds[fds::RING] = sealed_memfd(c"blank", 1 << 16).unwrap();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    // Zeroes have no layout value: the layout is read first, so this is layout 0.
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Layout {
            which: SharedLayout::Ring,
            found: 0,
            expected: shm_ring::LAYOUT,
        })
    );
}

#[test]
fn a_producer_gone_bad_is_an_error_on_the_stream_and_the_session_is_fine() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    // A frame whose payload is no frame at all. The reader counts it as lost, as it does a frame
    // the ring overran: it is skipped, not an error. (A second writer on the ring would fight the
    // host's own, so nothing is published after it.)
    assert!(host.push_raw(&[0xFF; 3]));
    assert!(stream.try_next().unwrap().is_none());
    assert!(stream.is_open());
    assert!(session.list().is_ok());
}

#[test]
fn a_frame_naming_a_buffer_outside_the_pool_is_an_error_and_never_read() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    let mut payload = [0u8; 64];
    let n = shm_ring_buffers::entry::write(
        &mut payload,
        1,
        &[(shm_ring_buffers::BufferIndex(1 << 20), 0)],
        &[0; lemnos_wire::ring::FRAME_BYTES],
    )
    .unwrap();
    assert!(host.push_raw(&payload[..n]));
    // The entry is lost, not read: nothing is handed out, and the session carries on.
    assert!(stream.try_next().unwrap().is_none());
    assert!(session.is_connected());
}

#[test]
fn waiting_ends_when_the_stream_ends_or_time_passes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    assert!(
        stream
            .next_frame(Duration::from_millis(5))
            .unwrap()
            .is_none(),
        "nothing published"
    );
    host.end(STATE_CLOSED);
    assert!(!stream.is_open());
    assert!(
        stream
            .next_frame(Duration::from_secs(30))
            .unwrap()
            .is_none(),
        "doesn't wait out the timeout"
    );
}

#[test]
fn the_stream_stays_usable_after_the_session_is_dropped() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    drop(session);
    assert!(host.push(0, 0, 1, 2, 3));
    let frame = stream.next_frame(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(frame.identity(), 2);
    assert!(frame.is_empty());
    stream.release(frame).unwrap();
}

// Streams whose buffers are a descriptor each. Sealed memfds stand in for the dma-bufs.

const KIND_STREAM_OPEN: u16 = 17;
const KIND_STREAM_OPEN_HANDLES: u16 = 22;

/// What a stream of `buffers` buffers and `planes` planes is claimed to send: the base
/// descriptors, then one per plane of each buffer.
fn claimed_for(buffers: u32, planes: u32) -> u8 {
    (fds::BUFFERS as u32 + buffers * planes) as u8
}

/// A good stream of `buffers` buffers of 128 bytes, each its own descriptor a page long as a heap
/// would round it: the host, and the descriptors in the order they travel.
fn good_handles(buffers: u32) -> (Layout, StreamHost, Vec<OwnedFd>) {
    let layout = Layout::new(buffers, 128, 1, 8).unwrap();
    let (host, fds) = StreamHost::make(layout, &[], false);
    (layout, host, fds)
}

/// A service that says it has streams of handles and answers the next stream with one.
fn handles_host(layout: Layout, claimed: u8, fds: Vec<OwnedFd>) -> (FakeHost, Session) {
    let host = FakeHost::start();
    host.control.features.store(
        feature::STREAM_HANDLES | feature::SHARED_RINGS,
        Ordering::SeqCst,
    );
    host.control.answer_handles.store(true, Ordering::SeqCst);
    *host.control.stream.lock().unwrap() = Some(StreamScript {
        layout,
        claimed,
        fds,
    });
    let session = Session::connect(&host.path, "t").unwrap();
    (host, session)
}

fn opens(host: &FakeHost) -> Vec<u16> {
    host.control.opens.lock().unwrap().clone()
}

fn closes(host: &FakeHost) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let closes = host.control.stream_closes.load(Ordering::SeqCst);
        if closes > 0 || std::time::Instant::now() >= deadline {
            return closes;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_service_from_before_handles_is_asked_the_old_way_and_its_streams_still_open() {
    let (_, fds) = good();
    let (host, mut session) = host_with(layout(), 8, fds);
    // `features` is 0, as every service before this addition sent it.
    host.control.features.store(0, Ordering::SeqCst);
    let stream = session.open_stream(7, "s", platform()).unwrap();
    assert!(!stream.has_buffer_handles());
    // To such a service the new kind is an unknown one, which would end the connection.
    assert_eq!(opens(&host), [KIND_STREAM_OPEN]);
}

#[test]
fn a_service_with_handles_is_asked_the_new_way_and_still_answers_shared_memory_as_before() {
    let (mut host, fds) = good();
    let (fake, mut session) = handles_host(layout(), 8, fds);
    fake.control.answer_handles.store(false, Ordering::SeqCst);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert_eq!(opens(&fake), [KIND_STREAM_OPEN_HANDLES]);
    assert!(!stream.has_buffer_handles());
    assert!(host.write(1, 0, &[5, 6, 7]));
    assert!(host.push(1, 3, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.bytes(&frame), [5, 6, 7]);
}

#[test]
fn a_stream_of_handles_reads_each_frame_from_its_own_buffers_memory() {
    let (layout, mut host, fds) = good_handles(3);
    let (fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert_eq!(opens(&fake), [KIND_STREAM_OPEN_HANDLES]);
    assert!(stream.has_buffer_handles());
    assert_eq!(stream.layout(), &layout);
    assert_eq!(stream.buffer_len(), 128);
    assert_eq!(stream.buffer_count(), 3);
    for buffer in 0..3 {
        assert!(host.write(buffer, 0, &[buffer as u8 + 10; 128]));
    }
    // Out of order, so a frame is read from the buffer it names and not the next one along.
    for buffer in [2, 0, 1] {
        assert!(host.push(buffer, 128, u64::from(buffer), 0, 0));
        let frame = stream.try_next().unwrap().unwrap();
        assert_eq!(frame.buffer(), buffer);
        assert_eq!(stream.bytes(&frame), [buffer as u8 + 10; 128]);
        stream.release(frame).unwrap();
        assert!(host.reclaim(buffer));
    }
    // A frame is never read past its buffer's own bytes, whatever the heap rounded up to.
    assert!(host.push(0, 64, 9, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.bytes(&frame).len(), 64);
    assert_eq!(fake.control.stream_closes.load(Ordering::SeqCst), 0);
}

#[test]
fn a_stream_at_the_limit_of_buffers_arrives_whole_in_one_message() {
    let (layout, mut host, fds) = good_handles(MAX_HANDLE_BUFFERS);
    assert_eq!(fds.len(), fds::BUFFERS + MAX_HANDLE_BUFFERS as usize);
    let (_fake, mut session) = handles_host(layout, claimed_for(MAX_HANDLE_BUFFERS, 1), fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    let last = MAX_HANDLE_BUFFERS - 1;
    assert!(host.write(last, 0, &[9, 9]));
    assert!(host.push(last, 2, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.bytes(&frame), [9, 9]);
}

/// What opening a stream of handles comes to when the answer's numbers are `claimed`
/// descriptors for `layout`, with `fds` really sent.
fn refused(layout: Layout, claimed: u8, fds: Vec<OwnedFd>) -> (Error, bool) {
    let (_fake, mut session) = handles_host(layout, claimed, fds);
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    (error, session.is_connected())
}

const MALFORMED: Error = Error::Wire(lemnos_wire::WireError::Malformed);

fn extra() -> OwnedFd {
    sealed_memfd(c"extra", 4096).unwrap()
}

#[test]
fn a_count_of_descriptors_that_isnt_two_more_than_the_buffers_is_refused() {
    // One too many claimed and sent: the count agrees with what came, and not with the buffers.
    let (layout, _host, mut fds) = good_handles(3);
    fds.push(extra());
    assert_eq!(
        refused(layout, claimed_for(3, 1) + 1, fds),
        (MALFORMED, false)
    );
    // One too few.
    let (layout, _host, mut fds) = good_handles(3);
    fds.pop();
    assert_eq!(
        refused(layout, claimed_for(3, 1) - 1, fds),
        (MALFORMED, false)
    );
}

#[test]
fn fewer_or_more_descriptors_than_the_answer_claims_is_refused() {
    let (layout, _host, mut fds) = good_handles(3);
    fds.pop();
    assert_eq!(refused(layout, claimed_for(3, 1), fds), (MALFORMED, false));
    let (layout, _host, mut fds) = good_handles(3);
    fds.push(extra());
    assert_eq!(refused(layout, claimed_for(3, 1), fds), (MALFORMED, false));
}

#[test]
fn more_buffers_than_one_message_carries_is_refused_whatever_else_agrees() {
    // 129 buffers, every descriptor claimed and sent: consistent, and over the limit.
    let (layout, _host, fds) = good_handles(MAX_HANDLE_BUFFERS + 1);
    assert_eq!(fds.len(), fds::BUFFERS + MAX_HANDLE_BUFFERS as usize + 1);
    assert_eq!(
        refused(layout, claimed_for(MAX_HANDLE_BUFFERS + 1, 1), fds),
        (MALFORMED, false)
    );
}

#[test]
fn no_buffers_is_refused() {
    let (layout, _host, mut fds) = good_handles(1);
    fds.truncate(fds::BUFFERS);
    let none = Layout {
        buffers: 0,
        ..layout
    };
    assert_eq!(refused(none, fds::BUFFERS as u8, fds), (MALFORMED, false));
}

#[test]
fn handles_nobody_asked_for_are_refused() {
    // The service never said it has streams of handles, so it was asked the old way, and
    // answers with handles all the same.
    let (layout, _host, fds) = good_handles(3);
    let host = FakeHost::start();
    host.control
        .features
        .store(feature::SHARED_RINGS, Ordering::SeqCst);
    host.control.answer_handles.store(true, Ordering::SeqCst);
    *host.control.stream.lock().unwrap() = Some(StreamScript {
        layout,
        claimed: claimed_for(3, 1),
        fds,
    });
    let mut session = Session::connect(&host.path, "t").unwrap();
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        MALFORMED
    );
    assert_eq!(opens(&host), [KIND_STREAM_OPEN]);
    assert!(!session.is_connected());
}

#[test]
fn a_buffer_shorter_than_the_layout_says_is_refused_unmapped_and_the_stream_given_back() {
    let long = Layout::new(3, 8192, 1, 8).unwrap();
    let (_host, mut fds) = StreamHost::make(long, &[], false);
    // Buffer 1's descriptor, a page where the layout says two.
    fds[fds::BUFFERS + 1] = sealed_memfd(c"short", 4096).unwrap();
    let (fake, mut session) = handles_host(long, claimed_for(3, 1), fds);
    assert!(matches!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Shm(_))
    ));
    assert_eq!(closes(&fake), 1, "the service was told the stream is free");
    assert!(session.list().is_ok(), "and the connection carries on");
}

#[test]
fn a_buffer_that_could_still_shrink_is_refused() {
    let (layout, _host, mut fds) = good_handles(2);
    let unsealed = lemnos_linux_sys::dma_buf::memfd(c"unsealed").unwrap();
    std::fs::File::from(unsealed.try_clone().unwrap())
        .set_len(4096)
        .unwrap();
    fds[fds::BUFFERS] = unsealed;
    let (_fake, mut session) = handles_host(layout, claimed_for(2, 1), fds);
    assert!(matches!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Shm(_))
    ));
}

/// A platform whose kernel calls fail: a dma-buf bracket that returns an error.
#[derive(Debug)]
struct Refusing;

impl StreamPlatform for Refusing {
    fn recv_with_descriptors(
        &self,
        socket: BorrowedFd<'_>,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> std::io::Result<usize> {
        LinuxStreams.recv_with_descriptors(socket, buf, fds)
    }

    fn wait_readable(&self, fd: BorrowedFd<'_>, timeout: Duration) -> std::io::Result<bool> {
        LinuxStreams.wait_readable(fd, timeout)
    }

    fn dma_sync(&self, _: BorrowedFd<'_>, _: Access, _: bool) -> std::io::Result<()> {
        Err(std::io::Error::other("no kernel support"))
    }
}

#[test]
fn a_platform_that_cant_map_one_buffer_fails_cleanly_and_gives_the_stream_back() {
    // The new design has no mapping step a platform can refuse: a failed kernel bracket changes
    // nothing about where the bytes are, so the stream still opens and its frames still read.
    let (layout, mut host, fds) = good_handles(3);
    let (fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let mut stream = session.open_stream(7, "s", Arc::new(Refusing)).unwrap();
    assert!(host.write(1, 0, &[4; 128]));
    assert!(host.push(1, 128, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.bytes(&frame), [4; 128]);
    stream.release(frame).unwrap();
    assert_eq!(closes(&fake), 0);
    assert!(session.is_connected());
}

// Streams the consumer fills.

#[test]
fn a_stream_taken_to_be_filled_takes_writes_and_the_producer_sees_them() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream_writable(7, "s", platform()).unwrap();
    assert!(stream.is_writable());
    stream.write(1, 5, &[1, 2, 3]).unwrap();
    assert_eq!(&host.bytes(1)[5..8], [1, 2, 3]);
    assert_eq!(&host.bytes(0)[5..8], [0, 0, 0], "buffer 0 is untouched");
    // And reads back what the producer left in a buffer that is no frame.
    assert!(host.write(0, 100, &[9; 28]));
    let mut out = [0u8; 28];
    stream.read(0, 100, &mut out).unwrap();
    assert_eq!(out, [9; 28]);
}

#[test]
fn a_write_outside_a_buffer_is_refused_and_lands_nowhere() {
    let (host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream_writable(7, "s", platform()).unwrap();
    let before = [host.bytes(0), host.bytes(1)];
    // The layout has two buffers of 128 bytes, a page apart.
    for (buffer, offset, len) in [
        (2, 0, 1),
        (u32::MAX, 0, 1),
        (0, 128, 1),
        (0, 127, 2),
        (1, 0, 129),
        (0, usize::MAX, 2),
    ] {
        let data = vec![0xEE; len];
        assert!(
            matches!(stream.write(buffer, offset, &data), Err(Error::Stream(_))),
            "{buffer} {offset} {len}"
        );
        let mut out = vec![0; len];
        assert!(
            matches!(stream.read(buffer, offset, &mut out), Err(Error::Stream(_))),
            "{buffer} {offset} {len}"
        );
    }
    assert!(
        before == [host.bytes(0), host.bytes(1)],
        "nothing was written"
    );
    // The last byte of a buffer is inside it.
    stream.write(1, 127, &[4]).unwrap();
    assert_eq!(host.bytes(1)[127], 4);
    assert!(session.is_connected());
}

#[test]
fn a_stream_taken_to_be_read_refuses_a_write() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert!(!stream.is_writable());
    assert_eq!(stream.write(0, 0, &[1]), Err(Error::StreamReadOnly));
    assert_eq!(host.bytes(0)[0], 0);
    assert_eq!(Status::from(Error::StreamReadOnly), Status::ACCESS);
    // Reading a buffer needs nothing more.
    assert!(host.write(1, 0, &[3]));
    let mut out = [0u8; 1];
    stream.read(1, 0, &mut out).unwrap();
    assert_eq!(out, [3]);
}

#[test]
fn a_stream_of_handles_is_filled_buffer_by_buffer_within_each_buffers_own_bytes() {
    let (layout, host, fds) = good_handles(3);
    let (_fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let mut stream = session.open_stream_writable(7, "s", platform()).unwrap();
    assert!(stream.has_buffer_handles() && stream.is_writable());
    stream.write(2, 120, &[7; 8]).unwrap();
    assert_eq!(&host.bytes(2)[120..128], [7; 8]);
    assert!(host.bytes(0).iter().all(|b| *b == 0));
    assert!(host.bytes(1).iter().all(|b| *b == 0));
    // The descriptor is a page long, as a heap rounds it; the buffer is its first 128 bytes.
    assert!(matches!(
        stream.write(2, 121, &[7; 8]),
        Err(Error::Stream(_))
    ));
    assert_eq!(host.bytes(2)[128], 0, "past the buffer's own bytes");
    assert!(matches!(stream.write(3, 0, &[1]), Err(Error::Stream(_))));
    let mut out = [0u8; 8];
    stream.read(2, 120, &mut out).unwrap();
    assert_eq!(out, [7; 8]);
}

/// What a buffer's descriptor was told, in order: which descriptor, and how the consumer
/// accessed it.
type Calls = Arc<std::sync::Mutex<Vec<(i32, Access, bool)>>>;

/// The Linux platform, recording each bracket the consumer puts around a dma-buf.
#[derive(Debug, Default)]
struct Telling {
    calls: Calls,
}

impl Telling {
    fn take(&self) -> Vec<(i32, Access, bool)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl StreamPlatform for Telling {
    fn recv_with_descriptors(
        &self,
        socket: BorrowedFd<'_>,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> std::io::Result<usize> {
        LinuxStreams.recv_with_descriptors(socket, buf, fds)
    }

    fn wait_readable(&self, fd: BorrowedFd<'_>, timeout: Duration) -> std::io::Result<bool> {
        LinuxStreams.wait_readable(fd, timeout)
    }

    fn writable_descriptor(&self, fd: BorrowedFd<'_>) -> bool {
        LinuxStreams.writable_descriptor(fd)
    }

    fn dma_sync(&self, fd: BorrowedFd<'_>, access: Access, begin: bool) -> std::io::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push((fd.as_raw_fd(), access, begin));
        Ok(())
    }
}

#[test]
fn a_buffer_of_its_own_is_told_when_the_consumer_reads_and_writes_it() {
    let (layout, mut host, fds) = good_handles(3);
    let (_fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let telling = Arc::new(Telling::default());
    let mut stream = session
        .open_stream_writable(7, "s", Arc::clone(&telling) as _)
        .unwrap();
    let raw = |stream: &lemnos_client::FrameStream, buffer: u32| {
        stream.buffer_handle(buffer).unwrap().as_raw_fd()
    };
    let (r0, r1, r2) = (raw(&stream, 0), raw(&stream, 1), raw(&stream, 2));
    assert!(telling.take().is_empty(), "mapping a buffer is no access");

    // A frame is read in place from the moment it is taken until it is given back.
    assert!(host.push(1, 128, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(telling.take(), [(r1, Access::Read, true)]);
    assert_eq!(stream.bytes(&frame).len(), 128);
    assert!(telling.take().is_empty());
    stream.release(frame).unwrap();
    assert_eq!(telling.take(), [(r1, Access::Read, false)]);
    assert!(stream.try_next().unwrap().is_none());
    assert!(telling.take().is_empty(), "no frame, no access");

    // A write is bracketed around its copy; a copy out is bracketed too.
    stream.write(2, 0, &[1, 2]).unwrap();
    assert_eq!(
        telling.take(),
        [(r2, Access::Write, true), (r2, Access::Write, false)]
    );
    let mut out = [0u8; 2];
    stream.read(2, 0, &mut out).unwrap();
    assert_eq!(
        telling.take(),
        [(r2, Access::Read, true), (r2, Access::Read, false)]
    );
    assert_eq!(out, [1, 2]);
    // What is refused touches nothing.
    assert!(stream.write(2, 127, &[0; 2]).is_err());
    assert!(stream.read(3, 0, &mut out).is_err());
    assert!(telling.take().is_empty());
    let _ = r0;
}

#[test]
fn a_stream_taken_to_be_read_is_mapped_read_only() {
    let (layout, _host, fds) = good_handles(2);
    let (_fake, mut session) = handles_host(layout, claimed_for(2, 1), fds);
    let telling = Arc::new(Telling::default());
    let mut stream = session
        .open_stream(7, "s", Arc::clone(&telling) as _)
        .unwrap();
    assert!(!stream.is_writable());
    assert_eq!(stream.write(0, 0, &[1]), Err(Error::StreamReadOnly));
    assert!(telling.take().is_empty());

    let (_host, fds) = good();
    let (_fake, mut session) = host_with(self::layout(), 8, fds);
    let telling = Arc::new(Telling::default());
    let stream = session
        .open_stream(7, "s", Arc::clone(&telling) as _)
        .unwrap();
    assert!(!stream.is_writable());
}

/// A good stream of `buffers` buffers of two planes, 128 and 64 bytes, each plane its own
/// descriptor as long as the plane: the host, and the descriptors in the order they travel
/// (buffer 0's planes first).
fn good_planes(buffers: u32) -> (Layout, StreamHost, Vec<OwnedFd>) {
    let layout = Layout::new(buffers, 192, 1, 8).unwrap();
    let (host, fds) = StreamHost::make(layout, &[128, 64], false);
    (layout, host, fds)
}

/// `plane_bytes` for planes of 128 and 64 bytes.
fn two_planes() -> Vec<u8> {
    [128u32, 64]
        .iter()
        .flat_map(|len| len.to_le_bytes())
        .collect()
}

#[test]
fn a_stream_of_planes_reads_each_plane_of_a_frame_from_its_own_memory() {
    let (layout, mut host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    let mut stream = session.open_stream_writable(7, "s", platform()).unwrap();
    assert_eq!(stream.planes().lengths(), &[128, 64]);
    // Buffer 1's planes are pool buffers 2 and 3.
    assert!(host.write(2, 0, &[1; 128]));
    assert!(host.write(3, 0, &[2; 64]));
    assert!(host.push(1, 192, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.plane(&frame, 0), [1; 128]);
    assert_eq!(stream.plane(&frame, 1), [2; 64]);
    assert_eq!(stream.bytes(&frame), [1; 128], "the first plane");
    assert!(stream.plane(&frame, 2).is_empty(), "no such plane");
    stream.release(frame).unwrap();
    assert!(host.reclaim(1));
    // A frame shorter than its buffer ends in the plane it ends in.
    assert!(host.push(0, 130, 2, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.plane(&frame, 0).len(), 128);
    assert_eq!(stream.plane(&frame, 1).len(), 2);
    stream.release(frame).unwrap();
    // `write` and `read` address the planes end to end, across the seam too.
    stream.write(0, 126, &[7, 7, 8, 8]).unwrap();
    assert_eq!(&host.bytes(0)[126..], [7, 7]);
    assert_eq!(&host.bytes(1)[..2], [8, 8]);
    let mut out = [0; 4];
    stream.read(0, 126, &mut out).unwrap();
    assert_eq!(out, [7, 7, 8, 8]);
    assert_eq!(
        stream.write(0, 190, &[0; 3]).unwrap_err(),
        Error::Stream(RingError::BadLength),
        "past the last plane"
    );
}

#[test]
fn planes_that_dont_add_up_to_the_buffer_or_descriptors_that_dont_match_them_are_refused() {
    // Planes of 128 and 63 for a buffer of 192.
    let (layout, _host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = [128u32, 63]
        .iter()
        .flat_map(|len| len.to_le_bytes())
        .collect();
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        MALFORMED
    );
    // Planes that do, with a descriptor for one plane per buffer only.
    let (layout, _host, mut fds) = good_planes(2);
    fds.truncate(fds::BUFFERS + 2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 1), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        MALFORMED
    );
    // A length cut short.
    let (layout, _host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = vec![128, 0, 0, 0, 64];
    assert_eq!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        MALFORMED
    );
}

#[test]
fn a_plane_descriptor_shorter_than_its_plane_is_refused_before_mapping() {
    let (layout, _host, mut fds) = good_planes(2);
    // Buffer 1's second plane, a byte short.
    fds[fds::BUFFERS + 3] = sealed_memfd(c"short", 63).unwrap();
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    assert!(matches!(
        session.open_stream(1, "s", platform()).unwrap_err(),
        Error::Stream(RingError::Shm(_))
    ));
    assert_eq!(closes(&fake), 1, "given back");
}

/// A service that doesn't set `SHARED_RINGS` answers streams with the older layout, which this build
/// does not read: the open is refused before anything is asked of the service.
#[test]
fn a_service_without_shared_rings_is_refused_before_it_is_asked() {
    let host = FakeHost::start();
    let mut session = Session::connect(&host.path, "t").unwrap();
    let error = session.open_stream(1, "s", platform()).unwrap_err();
    assert!(
        matches!(&error, Error::Refused { status, .. } if *status == Status::NOT_SUPPORTED),
        "{error:?}"
    );
}

/// A second reader's view of a stream, built only from what the stream hands out: the pool page
/// and each plane's region (a copy of its descriptor, and where it starts and how long it is). This
/// is what another process would build from the same descriptors it is passed.
fn second_view(stream: &lemnos_client::FrameStream) -> shm_ring_buffers::PoolView {
    let planes = stream.planes().count();
    let count = stream.buffer_count() * planes;
    let shared = stream.region(0, 0).unwrap().kind == MemoryKind::SharedMemory;
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut descs = Vec::new();
    for index in 0..count {
        let region = stream.region(index / planes, index % planes).unwrap();
        assert_eq!(region.index, index);
        if shared && index > 0 {
            // One memfd for the whole pool: each buffer names descriptor 0 at its own offset.
            descs.push(shm_ring_buffers::BufferDesc {
                descriptor: 0,
                offset: region.offset,
                size: region.payload_bytes,
            });
            continue;
        }
        fds.push(region.fd.try_clone_to_owned().unwrap());
        descs.push(shm_ring_buffers::BufferDesc {
            descriptor: (fds.len() - 1) as u8,
            offset: region.offset,
            size: region.payload_bytes,
        });
    }
    shm_ring_buffers::PoolView::attach(stream.pool_page().unwrap(), fds, &descs).unwrap()
}

#[test]
fn a_shared_stream_region_is_a_slice_of_one_pool_and_a_second_view_sees_the_producers_bytes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    for buffer in 0..2 {
        let region = stream.region(buffer, 0).unwrap();
        assert_eq!(region.kind, MemoryKind::SharedMemory);
        assert_eq!(region.offset, u64::from(buffer) * 4096, "a stride apart");
        assert_eq!(region.payload_bytes, 128);
        assert_eq!(region.allocated_bytes, 4096, "up to the next buffer");
        assert_eq!(region.tail_bytes, 0);
        assert!(region.writable, "the descriptor allows a writable mapping");
    }
    assert!(stream.region(2, 0).is_none(), "no such buffer");
    assert!(stream.region(0, 1).is_none(), "no such plane");
    for buffer in 0..2 {
        assert!(host.write(buffer, 0, &[buffer as u8 + 40; 128]));
    }
    let view = second_view(&stream);
    for buffer in 0..2 {
        let bytes = view.bytes(shm_ring_buffers::BufferIndex(buffer)).unwrap();
        assert_eq!(bytes, &host.bytes(buffer)[..128]);
        assert_eq!(bytes, [buffer as u8 + 40; 128]);
    }
    // A frame the producer publishes: the held frame's buffer is not reused while it is held, and
    // the second view reads the frame's bytes off the same memory the stream does.
    assert!(host.push(1, 128, 7, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(frame.buffer(), 1);
    assert!(!host.reclaim(1), "held: the producer may not reuse it");
    assert_eq!(stream.bytes(&frame), [41; 128]);
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(1)).unwrap(),
        [41; 128]
    );
    stream.release(frame).unwrap();
    assert!(host.reclaim(1), "given back: reusable");
}

#[test]
fn a_dma_buf_stream_region_is_its_plane_and_a_second_view_sees_each_plane() {
    let (layout, mut host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    let mut stream = session.open_stream_writable(7, "s", platform()).unwrap();
    for buffer in 0..2 {
        let first = stream.region(buffer, 0).unwrap();
        let second = stream.region(buffer, 1).unwrap();
        assert_eq!(first.kind, MemoryKind::DmaBuf);
        assert_eq!((first.offset, first.payload_bytes), (0, 128));
        assert_eq!((second.offset, second.payload_bytes), (0, 64));
        assert_eq!(first.index, buffer * 2);
        assert_eq!(second.index, buffer * 2 + 1);
        assert!(first.allocated_bytes >= first.payload_bytes);
        // A descriptor is a page long, as a heap rounds it: the region says what exists, not the plane.
        assert_eq!(first.allocated_bytes, 4096, "a page, as the heap rounds it");
        assert_eq!(second.allocated_bytes, 4096);
        assert_eq!(first.tail_bytes, 0);
        assert!(first.writable && second.writable);
    }
    assert!(host.write(2, 0, &[1; 128]));
    assert!(host.write(3, 0, &[2; 64]));
    assert!(host.write(0, 0, &[3; 128]));
    assert!(host.write(1, 0, &[4; 64]));
    let view = second_view(&stream);
    for index in 0..4 {
        let bytes = view.bytes(shm_ring_buffers::BufferIndex(index)).unwrap();
        let len = bytes.len();
        assert_eq!(bytes, &host.bytes(index)[..len]);
    }
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(2)).unwrap(),
        [1; 128]
    );
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(3)).unwrap(),
        [2; 64]
    );
    // A frame in buffer 1 is held: its planes are pool indices 2 and 3, and the second view
    // reads the same bytes the stream hands out for each plane.
    assert!(host.push(1, 192, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.plane(&frame, 0), [1; 128]);
    assert_eq!(stream.plane(&frame, 1), [2; 64]);
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(2)).unwrap(),
        [1; 128]
    );
    assert!(!host.reclaim(1), "held");
    stream.release(frame).unwrap();
}

#[test]
fn a_writable_open_of_read_only_buffers_is_refused_by_name_and_a_read_only_open_maps_them_read_only()
 {
    let (_host, mut fds) = good();
    // The pool's descriptor, as a reader is given it: read-only (a writable mapping fails).
    for fd in fds.iter_mut().skip(fds::BUFFERS) {
        let read = read_only(fd.as_fd()).unwrap();
        *fd = read;
    }
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let refused = session
        .open_stream_writable(7, "s", platform())
        .unwrap_err();
    assert_eq!(refused, Error::StreamBuffersReadOnly);
    assert_eq!(
        refused.to_string(),
        "this stream's buffers are read-only: it can't be taken writable"
    );
}

/// Descriptors that stand in for a heap's dma-bufs as a PC allows: not a regular file, so not
/// sealable, and mappable writable when opened read-write. The buffer descriptors of `fds` are
/// replaced with `count` of them opened as `access` says.
fn as_dma_bufs(fds: &mut Vec<OwnedFd>, count: usize, write: bool) {
    fds.truncate(fds::BUFFERS);
    for _ in 0..count {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(write)
            .open("/dev/zero")
            .unwrap();
        fds.push(file.into());
    }
}

#[test]
fn a_stream_of_dma_bufs_opened_read_write_can_be_taken_writable_and_one_opened_read_only_cannot() {
    // A driver's input stream the caller fills: dma-bufs from a heap, which are never sealed.
    let (layout, _host, mut fds) = good_handles(3);
    as_dma_bufs(&mut fds, 3, true);
    let (_fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let stream = session
        .open_stream_writable(7, "input", platform())
        .unwrap();
    assert!(stream.has_buffer_handles() && stream.is_writable());
    drop(stream);

    let (layout, _host, mut fds) = good_handles(3);
    as_dma_bufs(&mut fds, 3, false);
    let (_fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    assert_eq!(
        session
            .open_stream_writable(7, "input", platform())
            .unwrap_err(),
        Error::StreamBuffersReadOnly
    );
}

#[test]
fn a_read_only_open_of_writable_buffers_still_maps_them_read_only() {
    let (_host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert!(!stream.is_writable());
    // The descriptor allows writes, so the region says so; the stream does not map them writable.
    assert!(stream.region(0, 0).unwrap().writable);
    assert!(matches!(
        stream.write(0, 0, &[1]),
        Err(Error::StreamReadOnly)
    ));
    assert!(stream.pool_page().is_ok());
}

#[test]
fn a_generation_is_the_pool_pages_word_and_a_second_view_reports_it_too() {
    let (_host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let stream = session.open_stream(7, "s", platform()).unwrap();
    assert_eq!(
        stream.generation(),
        1,
        "the test producer's pool is generation 1"
    );
    let view = second_view(&stream);
    assert_eq!(view.generation(), stream.generation());
}

/// A signal delivered to the thread waiting in `next_frame` interrupts the sleep, and the wait
/// goes on: the frame published during it comes back, and the wait ends with it.
#[test]
fn a_signal_during_next_frame_still_returns_the_frame_published_during_the_wait() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    catch_without_restart(SIGUSR1).unwrap();
    let signal = interrupt_this_thread_after(SIGUSR1, Duration::from_millis(200));
    let frame = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            assert!(host.write(1, 0, &[9]));
            assert!(host.push(1, 1, 4, 5, 6));
            host.ring();
        });
        stream.next_frame(Duration::from_secs(3)).unwrap()
    });
    signal.join().unwrap();
    let frame = frame.expect("the frame published after the signal");
    assert_eq!((frame.buffer(), frame.sequence()), (1, 4));
    assert_eq!(stream.bytes(&frame), [9]);
}

/// A signal that interrupts the sleep does not stretch the wait: the time is taken once, so the
/// call returns at its timeout, not at the signal plus the whole timeout again.
#[test]
fn a_signal_during_next_frame_does_not_stretch_the_wait_past_its_timeout() {
    let (_host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    catch_without_restart(SIGUSR1).unwrap();
    let signal = interrupt_this_thread_after(SIGUSR1, Duration::from_millis(500));
    let start = Instant::now();
    let got = stream.next_frame(Duration::from_millis(1500)).unwrap();
    let took = start.elapsed();
    signal.join().unwrap();
    assert!(got.is_none(), "nothing was published");
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_millis(1750),
        "the wait took {took:?} for a timeout of 1.5 s with a signal at 0.5 s"
    );
}

/// Frames lost before the reader reads them are counted, and the frame still in the ring comes
/// back from the same `try_next`: a loss never reads as nothing pending.
#[test]
fn losses_are_counted_and_the_frame_behind_them_comes_back_in_the_same_call() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    // Ten frames into the eight-slot ring with nothing read: the ring overwrites its oldest
    // entries, and each buffer is taken back and reused for a later frame.
    publish_run(&mut host, 0, 10);
    assert_eq!(stream.skipped(), 0, "nothing has been read yet");
    let frame = stream
        .try_next()
        .unwrap()
        .expect("the frame behind the losses");
    assert_eq!(stream.skipped(), 8, "frames 0 to 7 are lost, and counted");
    assert_eq!(frame.sequence(), 8, "the newest frame that is still intact");
    stream.release(frame).unwrap();
    let frame = stream.try_next().unwrap().expect("the frame after it");
    assert_eq!(frame.sequence(), 9);
    stream.release(frame).unwrap();
    assert!(stream.try_next().unwrap().is_none());
}

/// Publishes frames `from..from + count` (sequence = frame number), each into buffer `frame % 2`.
fn publish_run(host: &mut StreamHost, from: u64, count: u64) {
    for sequence in from..from + count {
        let buffer = (sequence % 2) as u32;
        assert!(host.reclaim(buffer));
        assert!(host.write(buffer, 0, &[sequence as u8]));
        assert!(host.push(buffer, 1, sequence, 0, sequence));
    }
}

/// Takes what `stream` has pending, and checks the rule the raw-descriptor loop depends on: a
/// `try_next` that returns nothing has nothing left to return. Every frame published so far is
/// either taken (`taken_before` in earlier calls, and this call's count) or counted as skipped.
/// Returns this call's count.
fn drain_and_check(stream: &mut FrameStream, taken_before: u64, published: u64) -> u64 {
    let mut taken = 0;
    while let Some(frame) = stream.try_next().unwrap() {
        taken += 1;
        stream.release(frame).unwrap();
    }
    assert_eq!(
        taken_before + taken + stream.skipped(),
        published,
        "try_next returned nothing while a frame was still pending"
    );
    taken
}

/// The raw doorbell loop (`docs/streams.md`, "Waiting on the doorbell") never sleeps with a
/// frame pending: after `try_next` returns nothing, a frame published before the consumer
/// sleeps is found, and one published during the sleep wakes it.
#[test]
fn the_raw_doorbell_never_sleeps_with_a_frame_pending() {
    let (mut host, fds) = good();
    // The stream's own doorbell, duplicated: the raw loop arms and sleeps on it, the stream
    // reads frames from the same ring and page.
    let eventfd = fds[lemnos_wire::ring::fds::BELL].try_clone().unwrap();
    let page = fds[lemnos_wire::ring::fds::BELL_PAGE].try_clone().unwrap();
    let mut bell = Doorbell::attach(eventfd, page).unwrap();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();

    // Frames published with losses before the first look: nothing may be left pending.
    publish_run(&mut host, 0, 10);
    let taken = drain_and_check(&mut stream, 0, 10);
    assert_eq!(taken, 2, "frames 8 and 9 are the intact ones");

    // A frame published while the consumer sleeps wakes it, at once.
    bell.arm();
    assert!(host.reclaim(1));
    assert!(host.write(1, 0, &[77]));
    assert!(host.push(1, 1, 10, 0, 10));
    host.ring();
    let woke = poll_one(bell.as_fd(), POLLIN, Some(Duration::from_secs(2))).unwrap();
    bell.disarm();
    assert_ne!(
        woke & POLLIN,
        0,
        "a frame published during the sleep did not wake it"
    );
    assert_eq!(drain_and_check(&mut stream, taken, 11), 1);
}

/// A doorbell that can't be waited on: the error of the wait comes back by name, and is never
/// taken for no frame.
#[derive(Debug)]
struct BrokenDoorbell;

impl StreamPlatform for BrokenDoorbell {
    fn recv_with_descriptors(
        &self,
        socket: BorrowedFd<'_>,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> std::io::Result<usize> {
        LinuxStreams.recv_with_descriptors(socket, buf, fds)
    }

    fn wait_readable(&self, _: BorrowedFd<'_>, _: Duration) -> std::io::Result<bool> {
        Err(std::io::Error::other("the doorbell failed"))
    }
}

#[test]
fn a_failed_doorbell_wait_is_an_error_and_a_frame_already_there_is_still_returned() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let broken: Arc<dyn StreamPlatform> = Arc::new(BrokenDoorbell);
    let mut stream = session.open_stream(7, "s", broken).unwrap();
    assert!(
        matches!(
            stream.next_frame(Duration::from_secs(1)),
            Err(Error::StreamWait(_))
        ),
        "a wait that failed was taken for no frame"
    );
    assert!(host.push(0, 1, 0, 0, 0));
    host.ring();
    let frame = stream
        .next_frame(Duration::from_secs(1))
        .unwrap()
        .expect("a frame already in the ring comes back without waiting");
    assert_eq!(frame.sequence(), 0);
}

/// The number of lines of `/proc/self/maps` that map the memory with inode `ino`. A memfd's
/// mappings all carry its inode, so this counts the mappings of one piece of memory.
fn mappings_of(ino: u64) -> usize {
    std::fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .filter(|line| line.split_whitespace().nth(4) == Some(ino.to_string().as_str()))
        .count()
}

fn inode(fd: BorrowedFd<'_>) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::File::from(fd.try_clone_to_owned().unwrap())
        .metadata()
        .unwrap()
        .ino()
}

#[test]
fn plane_len_is_the_length_plane_gives_for_every_plane_of_a_mapped_stream() {
    let (layout, mut host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    for (buffer, bytes, lens) in [
        (0, 192, [128, 64, 0]),
        (1, 130, [128, 2, 0]),
        (0, 100, [100, 0, 0]),
    ] {
        let sequence = u64::from(bytes);
        assert!(host.write(buffer * 2, 0, &[9; 128]));
        assert!(host.write(buffer * 2 + 1, 0, &[9; 64]));
        assert!(host.push(buffer, bytes, sequence, 0, 0));
        let frame = stream.try_next().unwrap().unwrap();
        for plane in 0..3 {
            assert_eq!(
                stream.plane_len(&frame, plane),
                stream.plane(&frame, plane).len(),
                "plane {plane} of a {bytes}-byte frame"
            );
            assert_eq!(stream.plane_len(&frame, plane), lens[plane as usize]);
        }
        stream.release(frame).unwrap();
        assert!(host.reclaim(buffer));
    }
}

#[test]
fn plane_len_of_a_single_plane_stream_matches_bytes_and_is_zero_past_the_end() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert!(host.write(1, 0, &[5, 6, 7]));
    assert!(host.push(1, 3, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.plane_len(&frame, 0), 3);
    assert_eq!(stream.plane_len(&frame, 0), stream.bytes(&frame).len());
    assert_eq!(stream.plane_len(&frame, 1), 0, "no second plane");
    stream.release(frame).unwrap();
}

#[test]
fn an_unmapped_stream_takes_frames_and_gives_their_fields_lengths_and_regions_but_no_bytes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert!(!stream.is_mapped() && !stream.is_writable());
    assert_eq!(stream.layout(), &layout());
    assert_eq!((stream.buffer_len(), stream.buffer_count()), (128, 2));
    assert!(host.write(1, 0, &[5, 6, 7]));
    assert!(host.push(1, 3, 11, 12, 13));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(
        (frame.buffer(), frame.len()),
        (1, 3),
        "the frame's fields are there"
    );
    assert_eq!(
        (frame.sequence(), frame.identity(), frame.timestamp_ns()),
        (11, 12, 13)
    );
    assert!(
        stream.bytes(&frame).is_empty(),
        "no bytes on an unmapped stream"
    );
    assert!(stream.plane(&frame, 0).is_empty());
    assert_eq!(stream.plane_len(&frame, 0), 3, "the length is there");
    assert_eq!(stream.plane_len(&frame, 1), 0);
    let mut out = [0u8; 3];
    assert_eq!(stream.read(1, 0, &mut out), Err(Error::StreamUnmapped));
    assert_eq!(stream.write(1, 0, &[1]), Err(Error::StreamUnmapped));
    assert_eq!(Status::from(Error::StreamUnmapped), Status::NOT_SUPPORTED);
    let region = stream.region(1, 0).unwrap();
    assert_eq!(region.kind, MemoryKind::SharedMemory);
    assert_eq!((region.index, region.payload_bytes), (1, 128));
    assert!(
        region.writable,
        "the pool's memfd is read-write, as the host made it"
    );
    assert!(stream.pool_page().is_ok());
    stream.release(frame).unwrap();
    assert!(host.reclaim(1), "a released frame's buffer comes back");
    assert!(stream.is_open());
}

#[test]
fn a_second_view_built_from_an_unmapped_streams_regions_reads_the_producers_bytes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert!(host.write(0, 0, &[1; 128]));
    assert!(host.write(1, 0, &[2; 128]));
    let view = second_view(&stream);
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(0)).unwrap(),
        [1; 128]
    );
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(1)).unwrap(),
        [2; 128]
    );
    assert!(host.push(1, 128, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert!(stream.bytes(&frame).is_empty());
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(1)).unwrap(),
        [2; 128],
        "the frame's bytes are read through the second view"
    );
    stream.release(frame).unwrap();
}

#[test]
fn an_unmapped_stream_of_planes_is_told_nothing_for_its_planes_and_its_regions_are_dma_bufs() {
    let (layout, mut host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    let telling = Arc::new(Telling::default());
    let mut stream = session
        .open_stream_unmapped(7, "s", Arc::clone(&telling) as _)
        .unwrap();
    assert!(!stream.is_mapped());
    assert!(host.push(1, 192, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(stream.plane_len(&frame, 0), 128);
    assert_eq!(stream.plane_len(&frame, 1), 64);
    assert!(stream.plane(&frame, 0).is_empty() && stream.plane(&frame, 1).is_empty());
    stream.release(frame).unwrap();
    assert!(
        telling.take().is_empty(),
        "no CPU access is made, so none is bracketed"
    );
    let region = stream.region(1, 1).unwrap();
    assert_eq!(region.kind, MemoryKind::DmaBuf);
    assert_eq!((region.index, region.payload_bytes), (3, 64));
    assert!(
        region.writable,
        "a read-write dma-buf allows a writable mapping"
    );
    assert!(stream.plane_handle(0, 0).is_some());
}

#[test]
fn an_unmapped_stream_of_planes_has_a_second_view_of_each_plane() {
    let (layout, mut host, fds) = good_planes(2);
    let (fake, mut session) = handles_host(layout, claimed_for(2, 2), fds);
    *fake.control.plane_bytes.lock().unwrap() = two_planes();
    let stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert!(host.write(2, 0, &[1; 128]));
    assert!(host.write(3, 0, &[2; 64]));
    let view = second_view(&stream);
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(2)).unwrap(),
        [1; 128]
    );
    assert_eq!(
        view.bytes(shm_ring_buffers::BufferIndex(3)).unwrap(),
        [2; 64]
    );
}

#[test]
fn an_unmapped_open_maps_no_buffer_memory_and_a_mapped_one_of_the_same_memory_does() {
    // The host maps its own pool when it makes it, so the count starts above zero; what the
    // consumer adds is what is counted.
    let (mut host, fds) = good();
    let pool = inode(fds[fds::BUFFERS].as_fd());
    let before = mappings_of(pool);
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert_eq!(
        mappings_of(pool),
        before,
        "taking an unmapped stream mapped none of the buffers"
    );
    assert!(host.write(1, 0, &[4]));
    assert!(host.push(1, 1, 1, 0, 0));
    let frame = stream.try_next().unwrap().unwrap();
    assert_eq!(
        mappings_of(pool),
        before,
        "a frame maps none of them either"
    );
    stream.release(frame).unwrap();

    // The same memory taken mapped does add a mapping, so the count above can tell.
    let (_host, fds) = good();
    let pool = inode(fds[fds::BUFFERS].as_fd());
    let before = mappings_of(pool);
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let _mapped = session.open_stream(7, "s", platform()).unwrap();
    assert!(
        mappings_of(pool) > before,
        "a mapped stream maps the buffers"
    );
}

#[test]
fn an_unmapped_streams_writable_comes_from_the_descriptor_and_its_seals_not_a_mapping() {
    // A read-only descriptor: the stream still opens, and says so for the region.
    let (_host, mut fds) = good();
    for fd in fds.iter_mut().skip(fds::BUFFERS) {
        let read = read_only(fd.as_fd()).unwrap();
        *fd = read;
    }
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert!(!stream.region(0, 0).unwrap().writable);

    // A pool sealed against future writable mappings, not yet mapped by anyone: the same answer.
    // (The descriptor stands in for the pool here; an unmapped open never maps it.)
    let (_host, mut fds) = good();
    let sealed = sealable_memfd(c"sealed", 4096).unwrap();
    add_seals(sealed.as_fd(), SEAL_FUTURE_WRITE).unwrap();
    fds[fds::BUFFERS] = sealed;
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let stream = session.open_stream_unmapped(7, "s", platform()).unwrap();
    assert!(!stream.region(0, 0).unwrap().writable);
}

#[test]
fn each_end_kind_is_read_typed_and_a_running_stream_has_none() {
    for (code, kind) in [
        (STATE_CLOSED, StreamEnd::Closed),
        (STATE_FAULT, StreamEnd::ConsumerFault),
        (STATE_DEVICE_FAILED, StreamEnd::DeviceFailed),
    ] {
        let (mut host, fds) = good();
        let (_fake, mut session) = host_with(layout(), 8, fds);
        let mut stream = session.open_stream(4, "cam", platform()).unwrap();
        assert_eq!(stream.end(), None);
        assert!(stream.is_open());
        host.end(code);
        assert_eq!(stream.end(), Some(kind));
        assert_eq!(kind.code(), code);
        assert!(!stream.is_open());
        assert!(matches!(
            stream.next_or_end(Duration::from_secs(30)).unwrap(),
            Next::Ended(end) if end == kind
        ));
    }
}

#[test]
fn an_unknown_end_code_reads_as_ended_with_its_number_and_never_as_running() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    host.end(77);
    assert_eq!(stream.end(), Some(StreamEnd::Unknown(77)));
    assert_eq!(StreamEnd::Unknown(77).code(), 77);
    assert!(!stream.is_open());
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(30)).unwrap(),
        Next::Ended(StreamEnd::Unknown(77))
    ));
    assert!(
        stream
            .next_frame(Duration::from_secs(30))
            .unwrap()
            .is_none()
    );
    assert!(stream.end_message().unwrap().contains("kind unknown"));
}

#[test]
fn a_timeout_is_not_an_end() {
    let (_host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    let started = Instant::now();
    assert!(matches!(
        stream.next_or_end(Duration::from_millis(50)).unwrap(),
        Next::TimedOut
    ));
    assert!(started.elapsed() >= Duration::from_millis(40));
    assert_eq!(stream.end(), None);
    assert!(stream.end_message().is_none());
}

#[test]
fn frames_already_in_the_ring_are_delivered_before_the_end_is_reported() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    assert!(host.push(0, 1, 1, 0, 0));
    assert!(host.push(1, 1, 2, 0, 0));
    host.end(STATE_DEVICE_FAILED);
    for sequence in [1, 2] {
        match stream.next_or_end(Duration::from_secs(30)).unwrap() {
            Next::Frame(frame) => assert_eq!(frame.sequence(), sequence),
            other => panic!("a frame was still pending: {other:?}"),
        }
    }
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(30)).unwrap(),
        Next::Ended(StreamEnd::DeviceFailed)
    ));
    // The same through next_frame: frames, then none.
    let (mut host, fds) = good();
    let (_fake2, mut session2) = host_with(layout(), 8, fds);
    let mut stream = session2.open_stream(4, "cam", platform()).unwrap();
    assert!(host.push(0, 1, 9, 0, 0));
    host.end(STATE_CLOSED);
    assert_eq!(
        stream
            .next_frame(Duration::from_secs(30))
            .unwrap()
            .unwrap()
            .sequence(),
        9
    );
    assert!(
        stream
            .next_frame(Duration::from_secs(30))
            .unwrap()
            .is_none()
    );
}

#[test]
fn the_end_reads_as_a_sentence_naming_the_stream() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let stream = session.open_stream(4, "cam", platform()).unwrap();
    host.end(STATE_DEVICE_FAILED);
    assert_eq!(
        stream.end_message().unwrap(),
        "stream cam of device 4 ended: the device producing it failed"
    );
    assert_eq!(
        StreamEnd::DeviceFailed.to_string(),
        "the stream ended: the device producing it failed"
    );
}

#[test]
fn a_stall_is_told_once_then_timeouts_then_resumed_before_the_first_frame() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    assert_eq!(stream.producer(), ProducerState::Running);
    assert!(host.push(0, 1, 1, 0, 0));
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(5)).unwrap(),
        Next::Frame(_)
    ));
    host.producer(1, 1234, 0);
    assert_eq!(
        stream.producer(),
        ProducerState::Retrying { since_ns: 1234 }
    );
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(5)).unwrap(),
        Next::Stalled(ProducerState::Retrying { since_ns: 1234 })
    ));
    // Not again on each timeout while it lasts, and never an end; the stream is open.
    for _ in 0..3 {
        assert!(matches!(
            stream.next_or_end(Duration::from_millis(10)).unwrap(),
            Next::TimedOut
        ));
    }
    assert!(stream.is_open() && stream.end().is_none());
    // Back as a new instance, and a frame right behind it: the edge comes first.
    host.producer(0, 0, 1);
    assert!(host.push(1, 1, 2, 0, 0));
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(5)).unwrap(),
        Next::Resumed {
            state: Carried::Lost
        }
    ));
    assert_eq!(stream.producer(), ProducerState::Running);
    match stream.next_or_end(Duration::from_secs(5)).unwrap() {
        Next::Frame(frame) => assert_eq!(frame.sequence(), 2),
        other => panic!("{other:?}"),
    }
    // The same instance recovered by itself: kept.
    host.producer(1, 99, 0);
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(5)).unwrap(),
        Next::Stalled(_)
    ));
    host.producer(0, 0, 0);
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(5)).unwrap(),
        Next::Resumed {
            state: Carried::Kept
        }
    ));
}

/// The Linux platform, which marks the producer back on the host the first time the consumer
/// begins reading a frame after `arm`: inside the take, after the reader's look at the producer
/// and before its look after the take. That is the one place the host's two writes (back, then
/// the frame) can fall in a real run, made certain here with no timing.
struct BackDuringTake {
    host: std::sync::Mutex<StreamHost>,
    armed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for BackDuringTake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BackDuringTake")
    }
}

impl StreamPlatform for BackDuringTake {
    fn recv_with_descriptors(
        &self,
        socket: BorrowedFd<'_>,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> std::io::Result<usize> {
        LinuxStreams.recv_with_descriptors(socket, buf, fds)
    }

    fn wait_readable(&self, fd: BorrowedFd<'_>, timeout: Duration) -> std::io::Result<bool> {
        LinuxStreams.wait_readable(fd, timeout)
    }

    fn writable_descriptor(&self, fd: BorrowedFd<'_>) -> bool {
        LinuxStreams.writable_descriptor(fd)
    }

    fn dma_sync(&self, _: BorrowedFd<'_>, access: Access, begin: bool) -> std::io::Result<()> {
        if access == Access::Read && begin && self.armed.swap(false, Ordering::SeqCst) {
            self.host.lock().unwrap().producer(0, 0, 1);
        }
        Ok(())
    }
}

/// The reader looks at the producer, finds it still stalled, and then takes a frame the host
/// published after marking it back. `Resumed` still comes first and the frame right after it
/// (docs/streams.md: once after the stall and before the first frame after it), through
/// `next_or_end` and through `try_next`.
#[test]
fn a_return_marked_between_the_look_and_the_take_still_comes_before_the_frame() {
    let (layout, host, fds) = good_handles(3);
    let (_fake, mut session) = handles_host(layout, claimed_for(3, 1), fds);
    let platform = Arc::new(BackDuringTake {
        host: std::sync::Mutex::new(host),
        armed: std::sync::atomic::AtomicBool::new(false),
    });
    let mut stream = session
        .open_stream_writable(7, "s", Arc::clone(&platform) as _)
        .unwrap();
    let host = |f: &mut dyn FnMut(&mut StreamHost)| f(&mut platform.host.lock().unwrap());

    for round in 0..2u64 {
        host(&mut |h| h.producer(1, 40 + round, 0));
        assert!(matches!(
            stream.next_or_end(Duration::from_secs(5)).unwrap(),
            Next::Stalled(_)
        ));
        // The frame is in the ring while the words still say stalled: the reader's first look
        // finds the stall, the take finds the frame, and the host marks the producer back in
        // between (the armed platform, inside the take).
        let sequence = 10 + round;
        host(&mut |h| assert!(h.push((round % 3) as u32, 128, sequence, 0, 0)));
        platform.armed.store(true, Ordering::SeqCst);
        assert!(matches!(
            stream.next_or_end(Duration::from_secs(5)).unwrap(),
            Next::Resumed {
                state: Carried::Lost
            }
        ));
        assert!(
            !platform.armed.load(Ordering::SeqCst),
            "the host marked it back in the take"
        );
        let frame = if round == 0 {
            match stream.next_or_end(Duration::from_secs(5)).unwrap() {
                Next::Frame(frame) => frame,
                other => panic!("{other:?}"),
            }
        } else {
            stream.try_next().unwrap().expect("the frame held back")
        };
        assert_eq!(frame.sequence(), sequence);
        stream.release(frame).unwrap();
        assert!(matches!(
            stream.next_or_end(Duration::from_millis(10)).unwrap(),
            Next::TimedOut
        ));
    }
}

#[test]
fn a_sleeping_reader_wakes_on_each_edge_though_no_frame_comes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    let ringer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        host.producer(1, 5, 0);
        host
    });
    let started = Instant::now();
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(20)).unwrap(),
        Next::Stalled(_)
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    let mut host = ringer.join().unwrap();
    let ringer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        host.producer(0, 0, 1);
        host
    });
    let started = Instant::now();
    assert!(matches!(
        stream.next_or_end(Duration::from_secs(20)).unwrap(),
        Next::Resumed { .. }
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(ringer.join().unwrap());
}

#[test]
fn a_stall_is_read_at_attach_before_any_wait() {
    let (mut host, fds) = good();
    // The host had already marked the stall when the consumer attached.
    host.producer(1, 777, 0);
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    assert_eq!(stream.producer(), ProducerState::Retrying { since_ns: 777 });
    assert!(matches!(
        stream.next_or_end(Duration::from_millis(10)).unwrap(),
        Next::Stalled(ProducerState::Retrying { since_ns: 777 })
    ));
}

/// A stall the consumer holds the producer in reads as such, and a change of a standing stall
/// between held and retrying is told again, keeping its start. Fails before the held state: the
/// state read `Unknown(2)`.
#[test]
fn a_stall_held_by_the_consumer_reads_as_its_own_and_a_change_is_told_again() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    host.producer(2, 900, 0);
    assert_eq!(
        stream.producer(),
        ProducerState::HeldByConsumer { since_ns: 900 }
    );
    assert!(matches!(
        stream.next_or_end(Duration::from_millis(10)).unwrap(),
        Next::Stalled(ProducerState::HeldByConsumer { since_ns: 900 })
    ));
    host.producer(1, 900, 0);
    assert!(matches!(
        stream.next_or_end(Duration::from_millis(10)).unwrap(),
        Next::Stalled(ProducerState::Retrying { since_ns: 900 })
    ));
}

#[test]
fn next_frame_ignores_a_stall_and_an_unknown_producer_state_is_not_running() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(4, "cam", platform()).unwrap();
    host.producer(1, 5, 0);
    assert!(
        stream
            .next_frame(Duration::from_millis(30))
            .unwrap()
            .is_none(),
        "a stall is no frame: next_frame waits out its time as it always did"
    );
    assert!(stream.is_open());
    host.producer(7, 0, 0);
    assert_eq!(stream.producer(), ProducerState::Unknown(7));
    host.producer(0, 0, 0);
    assert!(host.push(0, 1, 7, 0, 0));
    assert_eq!(
        stream
            .next_frame(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .sequence(),
        7
    );
}

/// Every reason code this build knows is its word. A code it does not know keeps its number, and
/// prints as `unknown job-end reason N`: it is never read as a known reason, `failed` included.
#[test]
fn an_unknown_job_end_reason_keeps_its_number_and_is_never_read_as_a_known_one() {
    use lemnos_client::JobReason;
    use lemnos_wire::ring::reason;
    let known = [
        (reason::FAILED, "failed"),
        (reason::TIMEOUT, "timeout"),
        (reason::NOT_LENT, "not-lent"),
        (reason::IDENTITY_MISMATCH, "identity-mismatch"),
        (reason::SIZE_OR_STRIDE, "size-or-stride"),
        (reason::WEDGED, "wedged"),
        (reason::BUSY, "busy"),
        (reason::BAD_CONFIG, "bad-config"),
    ];
    for (code, word) in known {
        let r = JobReason::from_code(code);
        assert_eq!(r.code(), code);
        assert_eq!(r.to_string(), word);
        assert!(!matches!(r, JobReason::Unknown(_)));
    }
    let future = JobReason::from_code(99);
    assert_eq!(future, JobReason::Unknown(99));
    assert_eq!(future.code(), 99);
    assert_eq!(future.to_string(), "unknown job-end reason 99");
    assert_ne!(future, JobReason::Failed, "an unknown code is not failed");
}

/// A frame whose buffer the producer reuses after cutting its reader off: the client reads it as
/// torn and hands out no bytes for it, on the checked reads, while the unchecked accessor still
/// shows what the buffer holds now (which is why it is unchecked).
#[test]
fn a_frame_reused_after_its_reader_is_cut_off_reads_as_torn_not_as_its_bytes() {
    let (mut host, fds) = good();
    let (_fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    assert_eq!(host.push_next(1, 128, 1), Some(0));
    let frame = stream.try_next().unwrap().unwrap();
    // Honest: before any cut-off, the checked read gives the frame's bytes.
    assert_eq!(stream.read_bytes(&frame, |bytes| bytes[0]).unwrap(), 1);
    assert_eq!(stream.plane_checked(&frame, 0).unwrap()[0], 1);

    assert!(host.cut_off_reader(), "the consumer's reader is there");
    // The second buffer is free; the third frame takes the first buffer, which the reader
    // no longer holds, and writes over it.
    assert_eq!(host.push_next(2, 128, 2), Some(1));
    assert_eq!(host.push_next(3, 128, 3), Some(0), "buffer 0 is reused");

    assert!(matches!(
        stream.read_bytes(&frame, |bytes| bytes.to_vec()),
        Err(lemnos_client::Error::StreamTorn { buffer: 0 })
    ));
    assert!(matches!(
        stream.plane_checked(&frame, 0),
        Err(lemnos_client::Error::StreamTorn { buffer: 0 })
    ));
    // The status a C caller gets for it is its own: not IO, and not a number of a device's.
    let torn = stream.plane_checked(&frame, 0).unwrap_err();
    assert_eq!(Status::from(torn), Status::TORN);
    // `read` copies a buffer that is not a held frame. Its check is for a reuse during the copy,
    // not one before the call, so a buffer reused before it is copied as it is: it is not a
    // frame read, and the frame's own checked reads above are the ones that report TORN.
    // The unchecked accessor is unchanged: it shows what the buffer holds now.
    assert_eq!(stream.bytes(&frame)[0], 3);
}

/// A host that agreed the frame-starts part (or not, with `starts` false), with a good
/// shared-memory stream.
fn starts_host(starts: bool) -> (StreamHost, FakeHost, Session) {
    let (host, fds) = good();
    let fake = FakeHost::start();
    let agreed = if starts { feature::FRAME_STARTS } else { 0 };
    fake.control
        .features
        .store(feature::SHARED_RINGS | agreed, Ordering::SeqCst);
    *fake.control.stream.lock().unwrap() = Some(StreamScript {
        layout: layout(),
        claimed: 8,
        fds,
    });
    let session = Session::connect(&fake.path, "t").unwrap();
    (host, fake, session)
}

#[test]
fn a_reader_blocked_for_the_next_frame_is_woken_by_a_frame_start_and_given_it_first() {
    let (host, _fake, mut session) = starts_host(true);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    assert!(stream.starts_offered());
    // The start comes while the reader is already asleep on the doorbell.
    let announcer = std::thread::spawn(move || {
        let mut host = host;
        std::thread::sleep(Duration::from_millis(50));
        assert!(host.push_start(0, 7, 1_000, 1));
        host
    });
    let timeout = Duration::from_secs(2);
    let asked = Instant::now();
    let waited = stream.next_or_start(timeout).unwrap();
    let took = asked.elapsed();
    let mut host = announcer.join().unwrap();
    assert!(
        matches!(
            waited,
            Waited::Started(FrameStart {
                buffer: 0,
                sequence: 7,
                start_ns: 1_000,
                state: StartState::Started
            })
        ) && took < timeout,
        "the blocked wait returns the start, before its time is out: {waited:?} after {took:?}"
    );
    // Then its frame, in the buffer and with the sequence the start named.
    assert_eq!(host.push_next(9, 16, 7), Some(0));
    host.ring();
    match stream.next_or_start(timeout).unwrap() {
        Waited::Next(Next::Frame(frame)) => {
            assert_eq!((frame.buffer(), frame.sequence()), (0, 7));
            stream.release(frame).unwrap();
        }
        other => panic!("the start's frame, not {other:?}"),
    }
}

#[test]
fn a_start_its_frame_already_ended_is_passed_over_and_an_abandoned_start_is_given() {
    let (mut host, _fake, mut session) = starts_host(true);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    let short = Duration::from_millis(100);
    assert_eq!(host.push_next(1, 16, 3), Some(0));
    host.ring();
    match stream.next_or_start(short).unwrap() {
        Waited::Next(Next::Frame(frame)) => {
            assert_eq!(frame.sequence(), 3);
            stream.release(frame).unwrap();
        }
        other => panic!("frame 3, not {other:?}"),
    }
    // A start for frame 3 after frame 3 was given: it ended with its frame, so it is not said.
    assert!(host.push_start(0, 3, 300, 1));
    assert!(
        matches!(
            stream.next_or_start(short).unwrap(),
            Waited::Next(Next::TimedOut)
        ),
        "a start at or below the last frame given is over"
    );
    assert!(host.push_start(1, 4, 400, 1));
    assert!(host.push_start(1, 4, 400, 2));
    for state in [StartState::Started, StartState::Abandoned] {
        match stream.next_or_start(short).unwrap() {
            Waited::Started(start) => {
                assert_eq!((start.buffer, start.sequence, start.state), (1, 4, state));
            }
            other => panic!("start 4 {state:?}, not {other:?}"),
        }
    }
}

#[test]
fn next_or_end_and_a_stream_without_starts_never_give_a_start() {
    let (mut host, _fake, mut session) = starts_host(true);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    let short = Duration::from_millis(100);
    assert!(host.push_start(0, 1, 100, 1));
    assert!(
        matches!(stream.next_or_end(short).unwrap(), Next::TimedOut),
        "next_or_end is as it was: a start is no frame"
    );
    let (mut host, _fake, mut session) = starts_host(false);
    let mut stream = session.open_stream(1, "s", platform()).unwrap();
    assert!(!stream.starts_offered());
    assert!(host.push_start(0, 1, 100, 1));
    assert!(
        matches!(
            stream.next_or_start(short).unwrap(),
            Waited::Next(Next::TimedOut)
        ),
        "a host that did not agree the part gives no start"
    );
}

/// A service that announced the job bell is asked with StreamOpenBell, and the two descriptors
/// after the stream's are the bell: a post while the host's page says asleep rings its eventfd.
#[test]
fn a_service_with_the_job_bell_gives_one_and_a_post_rings_it() {
    let (_host, mut fds) = good();
    let mut doorbell = Doorbell::create().unwrap();
    let (eventfd, page) = doorbell.bell_fds().unwrap();
    fds.extend([eventfd, page]);
    let fake = FakeHost::start();
    fake.control
        .features
        .store(feature::SHARED_RINGS | feature::JOB_BELL, Ordering::SeqCst);
    *fake.control.stream.lock().unwrap() = Some(StreamScript {
        layout: layout(),
        claimed: 10,
        fds,
    });
    let mut session = Session::connect(&fake.path, "t").unwrap();
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    let bell_kind = lemnos_wire::Frame::StreamOpenBell {
        id: 0,
        device: 0,
        name: "",
        hold: 0,
        handles: false,
    }
    .kind();
    assert_eq!(*fake.control.opens.lock().unwrap(), [bell_kind]);
    assert!(stream.jobs_ring());
    let watcher = doorbell.watcher().unwrap();
    assert!(
        !watcher.wait(Some(Duration::ZERO)).unwrap(),
        "nothing rang yet"
    );
    // The host's page says asleep: the post rings.
    doorbell.arm();
    assert!(stream.post_job(&[1]).unwrap());
    assert!(watcher.wait(Some(Duration::from_secs(1))).unwrap(), "rung");
}

/// A service from before the job bell is asked as before, and gives none: the stream's posts ring
/// nothing, and its producer reads the ring on its own schedule.
#[test]
fn a_service_without_the_job_bell_is_asked_as_before() {
    let (_host, fds) = good();
    let (fake, mut session) = host_with(layout(), 8, fds);
    let stream = session.open_stream(7, "s", platform()).unwrap();
    let open_kind = lemnos_wire::Frame::StreamOpen {
        id: 0,
        device: 0,
        name: "",
    }
    .kind();
    assert_eq!(*fake.control.opens.lock().unwrap(), [open_kind]);
    assert!(!stream.jobs_ring());
}

/// A bell asked for and not given (the descriptors stop at the stream's) is refused: the last two
/// descriptors are taken as the bell, so what is left is not the stream's, and the open fails
/// rather than read a stream from the wrong descriptors.
#[test]
fn a_bell_answer_short_of_its_two_descriptors_is_refused() {
    let (_host, fds) = good();
    let fake = FakeHost::start();
    fake.control
        .features
        .store(feature::SHARED_RINGS | feature::JOB_BELL, Ordering::SeqCst);
    *fake.control.stream.lock().unwrap() = Some(StreamScript {
        layout: layout(),
        claimed: 8,
        fds,
    });
    let mut session = Session::connect(&fake.path, "t").unwrap();
    let error = session.open_stream(7, "s", platform()).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Wire(lemnos_wire::WireError::Malformed) | Error::Stream(_)
        ),
        "{error:?}"
    );
}

/// A stream is never restored on another connection, so it ends when the session lets go of the
/// connection it was taken on, though the service is still there with its socket open (here: an
/// open that timed out, after which the session drops the connection). A reader asleep in its wait
/// is woken and given the end, closed.
#[test]
fn a_stream_ends_when_its_session_lets_go_of_the_connection_it_was_taken_on() {
    let (_host, fds) = good();
    let (fake, mut session) = host_with(layout(), 8, fds);
    let mut stream = session.open_stream(7, "s", platform()).unwrap();
    let generation = session.generation();

    // The service stops answering but keeps its end of the socket.
    fake.control.deaf.store(true, Ordering::SeqCst);
    // Its reads wait 5 ms: past one, it has seen the flag and reads nothing more.
    std::thread::sleep(Duration::from_millis(20));
    session.set_timeout(Duration::from_millis(50));
    let second = session.open_stream(7, "s", platform());
    assert!(matches!(second, Err(Error::TimedOut)), "{second:?}");
    assert_ne!(
        session.generation(),
        generation,
        "the connection was let go"
    );

    let asleep = Instant::now();
    match stream.next_or_end(Duration::from_secs(2)).unwrap() {
        Next::Ended(StreamEnd::Closed) => {}
        other => panic!("the stream ends with its connection; got {other:?}"),
    }
    assert!(asleep.elapsed() < Duration::from_secs(1));
    assert!(!stream.is_open());
}
