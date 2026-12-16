//! The frames check of the uvc board run (`testing/board-runs/D12.md`, checks 5, 6 and 8).
//!
//! The check reads a camera's `frames` stream and counts what arrives: frames, sequence gaps,
//! damaged frames (an MJPEG frame must start with SOI `ff d8` and end with EOI `ff d9`), and the
//! bytes of each frame. It prints one `name value` line per count and a final `result ok` or
//! `result FAIL: reason`. The frame logic is over [`FrameSource`], so the tests drive it with
//! synthetic frames; [`ClientSource`] is the real stream, read through `lemnosd`'s socket.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_client::{Client, FrameStream, Next};
use lemnos_linux_stream::LinuxStreams;

/// One step of a stream: a frame, or the reason there is none this time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A whole frame, with the producer's sequence number.
    Frame { sequence: u64, bytes: Vec<u8> },
    /// Nothing within the wait; the stream is still running.
    Idle,
    /// The stream ended, with the reason as text.
    Ended(String),
}

/// Where frames come from: the real stream, or a test's synthetic frames.
pub trait FrameSource {
    /// The next event, waiting at most `wait`.
    fn next_event(&mut self, wait: Duration) -> Event;
}

/// What the check expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// Frames flow: at least one, no gaps, no damaged frame.
    Frames,
    /// No frame reaches the consumer (the frame is larger than the stream's buffer, so the driver
    /// drops it). Any frame at all is a failure.
    NoFrames,
}

/// The settings of one check.
#[derive(Debug, Clone)]
pub struct Options {
    /// How long to read.
    pub duration: Duration,
    /// What to expect.
    pub expect: Expect,
    /// The exact size every frame must have (a YUYV mode: width x height x 2), when known.
    pub frame_bytes: Option<usize>,
    /// Where the first frame is saved, as `sample.bin`, when set.
    pub sample_dir: Option<PathBuf>,
}

/// What the check counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Frames delivered.
    pub frames: u64,
    /// Missing sequence numbers between two frames.
    pub sequence_gaps: u64,
    /// Frames that are damaged: bad MJPEG markers, or a size other than `frame_bytes`.
    pub truncated: u64,
    /// The size of the first frame, in bytes.
    pub bytes_per_frame: Option<usize>,
    /// The reason the stream ended, if it ended within the check.
    pub ended: Option<String>,
    /// The verdict: `None` when it passed, else the reason.
    pub failure: Option<String>,
}

fn mjpeg_ok(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[..2] == [0xff, 0xd8] && bytes[bytes.len() - 2..] == [0xff, 0xd9]
}

/// Runs the check over `source` for `opts.duration`, and returns what it counted.
pub fn check(source: &mut dyn FrameSource, opts: &Options) -> (Report, Vec<u8>) {
    let mut report = Report::default();
    let mut previous: Option<u64> = None;
    let mut sample = Vec::new();
    let deadline = Instant::now() + opts.duration;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match source.next_event(left.min(Duration::from_millis(500))) {
            Event::Idle => {}
            Event::Ended(reason) => {
                report.ended = Some(reason);
                break;
            }
            Event::Frame { sequence, bytes } => {
                report.frames += 1;
                if let Some(prev) = previous.filter(|&prev| sequence > prev + 1) {
                    report.sequence_gaps += sequence - prev - 1;
                }
                previous = Some(sequence);
                if report.bytes_per_frame.is_none() {
                    report.bytes_per_frame = Some(bytes.len());
                    sample = bytes.clone();
                }
                let size_ok = opts.frame_bytes.is_none_or(|n| bytes.len() == n);
                let markers_ok = opts.frame_bytes.is_some() || mjpeg_ok(&bytes);
                if !size_ok || !markers_ok {
                    report.truncated += 1;
                }
            }
        }
    }
    if let Some(dir) = opts.sample_dir.as_ref().filter(|_| !sample.is_empty()) {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(dir.join("sample.bin"), &sample);
    }
    report.failure = verdict(&report, opts);
    (report, sample)
}

fn verdict(report: &Report, opts: &Options) -> Option<String> {
    match opts.expect {
        Expect::NoFrames => {
            if report.frames != 0 {
                Some(format!(
                    "{} frames reached the consumer; none should",
                    report.frames
                ))
            } else if report.truncated != 0 {
                Some(format!("{} truncated frames", report.truncated))
            } else {
                None
            }
        }
        Expect::Frames => {
            if report.frames == 0 {
                Some("no frame in the check's time".into())
            } else if report.sequence_gaps != 0 {
                Some(format!("{} sequence gaps", report.sequence_gaps))
            } else if report.truncated != 0 {
                Some(format!("{} damaged frames", report.truncated))
            } else {
                report
                    .ended
                    .as_ref()
                    .map(|end| format!("the stream ended during the check: {end}"))
            }
        }
    }
}

/// Prints the report as the board script reads it. Its output is the script's input, so it goes to
/// standard output by design.
#[allow(clippy::print_stdout)]
pub fn print(report: &Report) {
    println!("frames {}", report.frames);
    println!("sequence_gaps {}", report.sequence_gaps);
    println!("truncated {}", report.truncated);
    println!("bytes_per_frame {}", report.bytes_per_frame.unwrap_or(0));
    if let Some(end) = &report.ended {
        println!("ended {end}");
    }
    match &report.failure {
        None => println!("result ok"),
        Some(why) => println!("result FAIL: {why}"),
    }
}

/// The real stream: frames read through `lemnosd`'s socket.
pub struct ClientSource {
    stream: FrameStream,
}

impl ClientSource {
    /// Attaches to `device`'s `frames` stream through `client`.
    pub fn open(client: &Client, device: u32) -> Result<Self, String> {
        let platform = Arc::new(LinuxStreams);
        client
            .open_stream(device, "frames", platform)
            .map(|stream| Self { stream })
            .map_err(|e| format!("open frames: {e}"))
    }
}

impl FrameSource for ClientSource {
    fn next_event(&mut self, wait: Duration) -> Event {
        match self.stream.next_or_end(wait) {
            Ok(Next::Frame(frame)) => {
                let bytes = self.stream.bytes(&frame).to_vec();
                let sequence = frame.sequence();
                let _ = self.stream.release(frame);
                Event::Frame { sequence, bytes }
            }
            Ok(Next::Ended(end)) => Event::Ended(format!("{end:?}")),
            Ok(_) => Event::Idle,
            Err(e) => Event::Ended(format!("read: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Synthetic(VecDeque<Event>);

    impl FrameSource for Synthetic {
        fn next_event(&mut self, _wait: Duration) -> Event {
            // Once the queue is empty the stream is quiet, not ended: the check's time runs out.
            self.0.pop_front().unwrap_or(Event::Idle)
        }
    }

    fn jpeg(n: u8) -> Vec<u8> {
        vec![0xff, 0xd8, n, n, 0xff, 0xd9]
    }

    fn opts(expect: Expect) -> Options {
        Options {
            duration: Duration::from_millis(50),
            expect,
            frame_bytes: None,
            sample_dir: None,
        }
    }

    fn frame(sequence: u64, bytes: Vec<u8>) -> Event {
        Event::Frame { sequence, bytes }
    }

    #[test]
    fn consecutive_jpeg_frames_pass() {
        let mut s = Synthetic(VecDeque::from(vec![
            frame(1, jpeg(1)),
            Event::Idle,
            frame(2, jpeg(2)),
            frame(3, jpeg(3)),
        ]));
        let (r, _) = check(&mut s, &opts(Expect::Frames));
        assert_eq!(r.frames, 3);
        assert_eq!(r.sequence_gaps, 0);
        assert_eq!(r.truncated, 0);
        assert_eq!(r.failure, None);
    }

    #[test]
    fn a_missing_sequence_number_is_a_gap_and_fails() {
        let mut s = Synthetic(VecDeque::from(vec![frame(1, jpeg(1)), frame(4, jpeg(4))]));
        let (r, _) = check(&mut s, &opts(Expect::Frames));
        assert_eq!(r.sequence_gaps, 2);
        assert!(r.failure.as_deref().unwrap().contains("sequence gaps"));
    }

    #[test]
    fn an_mjpeg_frame_without_its_end_marker_is_damaged() {
        let mut s = Synthetic(VecDeque::from(vec![frame(1, vec![0xff, 0xd8, 1, 2, 3])]));
        let (r, _) = check(&mut s, &opts(Expect::Frames));
        assert_eq!(r.truncated, 1);
        assert!(r.failure.is_some());
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_damaged_when_the_size_is_known() {
        let mut o = opts(Expect::Frames);
        o.frame_bytes = Some(8);
        let mut s = Synthetic(VecDeque::from(vec![
            frame(1, vec![0; 8]),
            frame(2, vec![0; 6]),
        ]));
        let (r, _) = check(&mut s, &o);
        assert_eq!(r.truncated, 1);
        assert_eq!(r.bytes_per_frame, Some(8));
    }

    #[test]
    fn an_ended_stream_fails_the_frames_expectation() {
        let mut s = Synthetic(VecDeque::from(vec![
            frame(1, jpeg(1)),
            Event::Ended("Closed".into()),
        ]));
        let (r, _) = check(&mut s, &opts(Expect::Frames));
        assert_eq!(r.ended.as_deref(), Some("Closed"));
        assert!(r.failure.as_deref().unwrap().contains("ended"));
    }

    #[test]
    fn no_frames_in_the_time_fails_the_frames_expectation() {
        let mut s = Synthetic(VecDeque::new());
        let (r, _) = check(&mut s, &opts(Expect::Frames));
        assert_eq!(r.frames, 0);
        assert!(r.failure.is_some());
    }

    #[test]
    fn a_frame_reaching_the_consumer_fails_the_no_frames_expectation() {
        let mut s = Synthetic(VecDeque::from(vec![frame(1, jpeg(1))]));
        let (r, _) = check(&mut s, &opts(Expect::NoFrames));
        assert!(r.failure.as_deref().unwrap().contains("none should"));
    }

    #[test]
    fn no_frames_passes_the_no_frames_expectation() {
        let mut s = Synthetic(VecDeque::new());
        let (r, _) = check(&mut s, &opts(Expect::NoFrames));
        assert_eq!(r.failure, None);
    }

    #[test]
    fn the_first_frame_is_kept_as_the_sample() {
        let dir = std::env::temp_dir().join(format!("uvc-check-{}", std::process::id()));
        let mut o = opts(Expect::Frames);
        o.sample_dir = Some(dir.clone());
        let mut s = Synthetic(VecDeque::from(vec![frame(1, jpeg(7)), frame(2, jpeg(8))]));
        let (_, sample) = check(&mut s, &o);
        assert_eq!(sample, jpeg(7));
        assert_eq!(fs::read(dir.join("sample.bin")).unwrap(), jpeg(7));
        let _ = fs::remove_dir_all(dir);
    }
}
