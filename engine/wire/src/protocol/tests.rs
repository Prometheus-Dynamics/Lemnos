use std::collections::BTreeMap;

use super::*;

fn roundtrip(frame: Frame<'_>) {
    let mut buf = [0; 256];
    let n = encode(&frame, &mut buf).unwrap();
    let (back, used) = decode(&buf[..n]).unwrap().unwrap();
    assert_eq!(back, frame);
    assert_eq!(used, n);
}

/// Every frame in the specification, with the values its vector uses.
fn vectors() -> BTreeMap<&'static str, Frame<'static>> {
    BTreeMap::from([
        (
            "hello",
            Frame::Hello {
                core: CORE_HASH,
                parts: Tail(&PART_BYTES),
                lemnos: LemnosName("1.0.0"),
                version: 1,
                name: "tool",
                events: true,
                knows: Tail(knows::HELD),
            },
        ),
        (
            "welcome",
            Frame::Welcome {
                core: CORE_HASH,
                parts: Tail(&PART_BYTES),
                lemnos: LemnosName("1.0.0"),
                version: 1,
                features: 0,
                host: "h",
            },
        ),
        ("list", Frame::List { id: 1 }),
        (
            "call-job",
            Frame::CallJob {
                id: 15,
                device: 3,
                contract: 0,
                method: 4,
                args: &[0xaa],
            },
        ),
        (
            "job-started",
            Frame::JobStarted {
                id: 15,
                job: 0x1_0000_0002,
            },
        ),
        (
            "job-progress",
            Frame::JobProgress {
                job: 0x1_0000_0002,
                done: 5,
                total: 10,
            },
        ),
        (
            "job-done",
            Frame::JobDone {
                job: 0x1_0000_0002,
                status: 0,
                bytes: &[7],
            },
        ),
        (
            "job-cancel",
            Frame::JobCancel {
                id: 16,
                job: 0x1_0000_0002,
            },
        ),
        (
            "device",
            Frame::Device {
                id: 1,
                device: 2,
                name: "a",
                driver: "b",
                tags: "c/1",
                state: state::BACKOFF,
                health: health::FAILED,
                reason: "r",
                link: Tail("d"),
                jobs: Tail("1a:3/4"),
                refusal: Tail(0),
                stall: Tail(stall::ENDED),
                stall_since: Tail(5),
                stall_ended: Tail(9),
                stall_reason: Tail("s"),
            },
        ),
        ("list-done", Frame::ListDone { id: 1 }),
        ("packages", Frame::Packages { id: 14 }),
        (
            "package",
            Frame::Package {
                id: 14,
                path: "/p",
                driver: "d",
                reason: "",
            },
        ),
        (
            "packages-done",
            Frame::PackagesDone {
                id: 14,
                mode: package_mode::SIGNED,
                note: "",
            },
        ),
        (
            "open",
            Frame::Open {
                id: 2,
                device: "",
                tag: "c/1",
            },
        ),
        (
            "opened",
            Frame::Opened {
                id: 2,
                device: 3,
                contract: 1,
            },
        ),
        ("describe", Frame::Describe { id: 3, device: 3 }),
        ("description", Frame::Description { id: 3, bytes: &[9] }),
        (
            "call",
            Frame::Call {
                id: 7,
                device: 3,
                contract: 1,
                method: 2,
                reply_capacity: 16,
                args: &[0xaa, 0xbb],
            },
        ),
        ("reply", Frame::Reply { id: 7, bytes: &[1] }),
        (
            "subscribe",
            Frame::Subscribe {
                id: 8,
                device: 3,
                contract: 0,
                method: 1,
                period_us: 5000,
                only_changes: true,
            },
        ),
        (
            "subscribed",
            Frame::Subscribed {
                id: 8,
                subscription: 4,
                period_us: 5000,
            },
        ),
        (
            "unsubscribe",
            Frame::Unsubscribe {
                id: 9,
                subscription: 4,
            },
        ),
        (
            "value",
            Frame::Value {
                subscription: 4,
                stamp_ns: 1000,
                bytes: &[5, 6],
            },
        ),
        (
            "set-power",
            Frame::SetPower {
                id: 10,
                device: 3,
                on: false,
            },
        ),
        (
            "stream-open",
            Frame::StreamOpen {
                id: 11,
                device: 3,
                name: "s",
            },
        ),
        (
            "stream-rings",
            Frame::StreamRings {
                id: 11,
                buffers: 4,
                descriptors: 8,
                buffer_bytes: 256,
                frame_slots: 4,
                job_slots: 2,
                job_bytes: 8,
                working: Tail(1),
                kind: Tail(0),
            },
        ),
        (
            "stream-close",
            Frame::StreamClose {
                id: 12,
                device: 3,
                name: "s",
            },
        ),
        (
            "stream-open-handles",
            Frame::StreamOpenHandles {
                id: 13,
                device: 3,
                name: "s",
            },
        ),
        (
            "stream-open-bell",
            Frame::StreamOpenBell {
                id: 14,
                device: 3,
                name: "s",
                hold: 2,
                handles: true,
            },
        ),
        (
            "stream-ring-handles",
            Frame::StreamRingHandles {
                id: 13,
                buffers: 4,
                descriptors: 11,
                buffer_bytes: 256,
                frame_slots: 4,
                job_slots: 2,
                job_bytes: 8,
                plane_bytes: &[],
                working: Tail(1),
                kind: Tail(0),
            },
        ),
        (
            "stream-ring-handles-planes",
            Frame::StreamRingHandles {
                id: 14,
                buffers: 2,
                descriptors: 11,
                buffer_bytes: 256,
                frame_slots: 2,
                job_slots: 1,
                job_bytes: 0,
                plane_bytes: &[0xc0, 0, 0, 0, 0x40, 0, 0, 0],
                working: Tail(0),
                kind: Tail(0),
            },
        ),
        (
            "event",
            Frame::Event {
                device: 3,
                state: state::RUNNING,
                health: health::OK,
                reason: "",
                refusal: Tail(0),
            },
        ),
        (
            "refusal",
            Frame::Refusal {
                id: 12,
                status: -2,
                text: "no",
            },
        ),
        ("endpoints-open", Frame::EndpointsOpen { id: 17, device: 3 }),
        ("endpoints", Frame::Endpoints { id: 17 }),
        (
            "endpoints-open-end",
            Frame::EndpointsOpenEnd { id: 17, device: 3 },
        ),
        ("endpoints-end", Frame::EndpointsEnd { id: 17 }),
        (
            "endpoints-close",
            Frame::EndpointsClose { id: 18, device: 3 },
        ),
        (
            "call-token",
            Frame::CallToken {
                id: 21,
                device: 3,
                contract: 1,
                method: 2,
                reply_capacity: 8,
                token: 0x0102_0304_0506_0708,
                args: &[9, 10],
            },
        ),
        (
            "call-outcome",
            Frame::CallOutcome {
                id: 22,
                token: 0x0102_0304_0506_0708,
            },
        ),
        (
            "outcome-is",
            Frame::OutcomeIs {
                id: 22,
                state: outcome::APPLIED,
                status: 0,
            },
        ),
        ("health", Frame::Health { id: 23 }),
        (
            "health-is",
            Frame::HealthIs {
                id: 23,
                alive: true,
                total: 5,
                running: 3,
                degraded: 1,
                failed: 1,
                retrying: 1,
                off: 1,
                held: Tail(2),
            },
        ),
    ])
}

/// Pulls `name -> hex` out of `docs/wire.md`.
fn spec() -> BTreeMap<String, Vec<u8>> {
    let text = include_str!("../../../../docs/wire.md");
    let mut out = BTreeMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some(name) = line
            .strip_prefix("<!-- vector: ")
            .and_then(|l| l.strip_suffix(" -->"))
        else {
            continue;
        };
        lines.next();
        let hex = lines.next().unwrap();
        let bytes = hex
            .split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect();
        out.insert(name.to_string(), bytes);
    }
    out
}

#[test]
fn every_vector_in_the_spec_matches_byte_for_byte() {
    let spec = spec();
    let vectors = vectors();
    assert_eq!(
        spec.keys().map(String::as_str).collect::<Vec<_>>(),
        vectors.keys().copied().collect::<Vec<_>>(),
        "the spec and this table list different frames"
    );
    for (name, frame) in vectors {
        let mut buf = [0; 256];
        let n = encode(&frame, &mut buf).unwrap();
        assert_eq!(&buf[..n], spec[name].as_slice(), "encoding {name}");
        let (back, used) = decode(&spec[name]).unwrap().unwrap();
        assert_eq!(back, frame, "decoding {name}");
        assert_eq!(used, spec[name].len());
    }
}

#[test]
fn a_stream_of_handles_has_seven_descriptors_more_than_buffers_and_at_most_128_buffers() {
    assert_eq!(handle_descriptors(0, 1), None);
    assert_eq!(handle_descriptors(1, 1), Some(8));
    assert_eq!(handle_descriptors(MAX_HANDLE_BUFFERS, 1), Some(135));
    assert_eq!(handle_descriptors(MAX_HANDLE_BUFFERS + 1, 1), None);
    assert_eq!(handle_descriptors(u32::MAX, 1), None);
    // A descriptor per plane: the same limit over every plane of every buffer.
    assert_eq!(handle_descriptors(4, 2), Some(15));
    assert_eq!(handle_descriptors(MAX_HANDLE_BUFFERS / 2, 2), Some(135));
    assert_eq!(handle_descriptors(MAX_HANDLE_BUFFERS / 2 + 1, 2), None);
    assert_eq!(handle_descriptors(1, 0), None);
    assert_eq!(handle_descriptors(1, MAX_PLANES + 1), None);
    assert_eq!(handle_descriptors(u32::MAX, u32::MAX), None);
}

#[test]
fn planes_are_checked_against_the_buffer_and_travel_as_lengths() {
    let planes = Planes::new(&[192, 64], 256).unwrap();
    assert_eq!(planes.count(), 2);
    assert_eq!(planes.offset(0), Some(0));
    assert_eq!(planes.offset(1), Some(192));
    assert_eq!(planes.offset(2), None);
    assert_eq!(planes.locate(0), Some((0, 0, 192)));
    assert_eq!(planes.locate(191), Some((0, 191, 1)));
    assert_eq!(planes.locate(192), Some((1, 0, 64)));
    assert_eq!(planes.locate(256), None);
    let mut out = [0; PLANE_LENGTH_BYTES * MAX_PLANES as usize];
    let n = planes.encode(&mut out);
    assert_eq!(&out[..n], &[0xc0, 0, 0, 0, 0x40, 0, 0, 0]);
    assert_eq!(Planes::decode(&out[..n], 256), Some(planes));
    // One plane travels as nothing, and nothing reads back as one plane.
    assert_eq!(Planes::one(256).encode(&mut out), 0);
    assert_eq!(Planes::decode(&[], 256), Some(Planes::one(256)));
    assert_eq!(Planes::decode(&[], 0), None);
    for (bytes, total) in [
        (&[0xc0, 0, 0, 0, 0x40, 0, 0, 0][..], 255),
        (&[0xc0, 0, 0, 0, 0x40, 0, 0][..], 256),
        (&[0, 0, 0, 0, 0, 1, 0, 0][..], 256),
        (&[0xff, 0xff, 0xff, 0xff, 1, 1, 0, 0][..], 256),
        (&[1, 0, 0, 0][..].repeat(9)[..], 9),
    ] {
        assert_eq!(Planes::decode(bytes, total), None, "{bytes:?} of {total}");
    }
    assert_eq!(Planes::new(&[], 0), None);
    assert_eq!(Planes::new(&[1; 9], 9), None);
}

#[test]
fn a_partial_frame_needs_more_bytes() {
    let mut buf = [0; 64];
    let n = encode(&Frame::List { id: 1 }, &mut buf).unwrap();
    for cut in 0..n {
        assert_eq!(decode(&buf[..cut]), Ok(None), "cut at {cut}");
    }
}

#[test]
fn two_frames_in_one_read_come_out_in_order() {
    let mut out = Vec::new();
    append(&Frame::List { id: 1 }, &mut out).unwrap();
    append(&Frame::ListDone { id: 2 }, &mut out).unwrap();
    let (first, used) = decode(&out).unwrap().unwrap();
    assert_eq!(first, Frame::List { id: 1 });
    let (second, _) = decode(&out[used..]).unwrap().unwrap();
    assert_eq!(second, Frame::ListDone { id: 2 });
}

#[test]
fn an_oversized_length_is_refused_before_it_is_read() {
    let header = (MAX_FRAME as u32).to_le_bytes();
    assert!(matches!(decode(&header), Err(WireError::FrameTooLarge(_))));
}

#[test]
fn a_frame_too_short_for_its_kind_is_refused() {
    assert_eq!(decode(&[1, 0, 0, 0, 9]), Err(WireError::Malformed));
}

#[test]
fn an_unknown_kind_is_refused() {
    assert_eq!(
        decode(&[2, 0, 0, 0, 0xff, 0xff]),
        Err(WireError::UnknownKind(0xffff))
    );
}

#[test]
fn a_truncated_field_is_refused_not_guessed() {
    // A `List` whose id is cut short.
    assert_eq!(decode(&[4, 0, 0, 0, 3, 0, 1, 0]), Err(WireError::Malformed));
}

#[test]
fn a_bool_other_than_0_or_1_is_refused() {
    let mut buf = [0; 64];
    let n = encode(
        &Frame::SetPower {
            id: 1,
            device: 1,
            on: true,
        },
        &mut buf,
    )
    .unwrap();
    buf[n - 1] = 2;
    assert_eq!(decode(&buf[..n]), Err(WireError::Malformed));
}

#[test]
fn bad_utf8_is_refused_not_cut() {
    let mut buf = [0; 64];
    let n = encode(
        &Frame::Refusal {
            id: 1,
            status: 0,
            text: "ab",
        },
        &mut buf,
    )
    .unwrap();
    buf[n - 1] = 0xff;
    assert_eq!(decode(&buf[..n]), Err(WireError::Malformed));
}

#[test]
fn appended_fields_are_skipped() {
    let mut buf = [0; 64];
    let n = encode(&Frame::List { id: 5 }, &mut buf).unwrap();
    buf[n] = 0xee;
    let grown = (n - 4 + 1) as u32;
    buf[..4].copy_from_slice(&grown.to_le_bytes());
    let (frame, used) = decode(&buf[..n + 1]).unwrap().unwrap();
    assert_eq!(frame, Frame::List { id: 5 });
    assert_eq!(used, n + 1);
}

#[test]
fn a_device_from_before_its_link_reads_as_having_none() {
    let with = Frame::Device {
        id: 1,
        device: 2,
        name: "a",
        driver: "b",
        tags: "c/1",
        state: state::BACKOFF,
        health: health::FAILED,
        reason: "r",
        link: Tail("d"),
        jobs: Tail("1a:3/4"),
        refusal: Tail(0),
        stall: Tail(0),
        stall_since: Tail(0),
        stall_ended: Tail(0),
        stall_reason: Tail(""),
    };
    let mut buf = [0; 128];
    let full = encode(&with, &mut buf).unwrap();
    // The fields after the refusal byte: the stall's state, its two times and its empty reason.
    let n = full - STALL_BYTES;
    // What an older host sends: the same frame, ending after `reason` (the refusal byte is last).
    let older = n - 1 - 5 - 10;
    buf[..4].copy_from_slice(&((older - 4) as u32).to_le_bytes());
    let (frame, used) = decode(&buf[..older]).unwrap().unwrap();
    assert_eq!(used, older);
    let Frame::Device {
        link, jobs, reason, ..
    } = frame
    else {
        panic!("{frame:?}");
    };
    assert_eq!((reason, link, jobs), ("r", Tail(""), Tail("")));
    // A host from between the two sends the link and no jobs: none are running as far as the
    // reader can tell.
    let between = n - 1 - 10;
    buf[..4].copy_from_slice(&((between - 4) as u32).to_le_bytes());
    let (frame, _) = decode(&buf[..between]).unwrap().unwrap();
    let Frame::Device { link, jobs, .. } = frame else {
        panic!("{frame:?}");
    };
    assert_eq!((link, jobs), (Tail("d"), Tail("")));
    // A reader from before the field gets the whole frame and ignores the trailing bytes: the
    // current frame, read by taking only the fields up to `link`, is the same up to there.
    buf[..4].copy_from_slice(&((n - 4) as u32).to_le_bytes());
    let (frame, used) = decode(&buf[..n]).unwrap().unwrap();
    assert_eq!(used, n);
    let Frame::Device { jobs, .. } = frame else {
        panic!("{frame:?}");
    };
    assert_eq!(jobs, Tail("1a:3/4"));
    // A link that is there but cut short is malformed, not empty.
    buf[..4].copy_from_slice(&((older - 4 + 2) as u32).to_le_bytes());
    assert_eq!(decode(&buf[..older + 2]), Err(WireError::Malformed));
}

#[test]
fn a_frame_over_the_limit_is_not_built() {
    let args = vec![0; MAX_FRAME];
    let frame = Frame::Call {
        id: 1,
        device: 1,
        contract: 0,
        method: 0,
        reply_capacity: 0,
        args: &args,
    };
    let mut out = vec![7];
    assert_eq!(append(&frame, &mut out), Err(WireError::TooLarge));
    assert_eq!(out, [7]);
}

#[test]
fn a_buffer_too_small_is_an_error_and_writes_no_length() {
    let mut buf = [0xee; 8];
    assert_eq!(
        encode(
            &Frame::Refusal {
                id: 1,
                status: 0,
                text: "long text"
            },
            &mut buf
        ),
        Err(WireError::TooLarge)
    );
}

#[test]
fn append_grows_for_a_large_frame() {
    let args = vec![1; 10_000];
    let frame = Frame::Reply {
        id: 1,
        bytes: &args,
    };
    let mut out = Vec::new();
    append(&frame, &mut out).unwrap();
    assert_eq!(decode(&out).unwrap().unwrap().0, frame);
}

#[test]
fn frames_round_trip() {
    for frame in vectors().into_values() {
        roundtrip(frame);
    }
}

mod description {
    use lemnos_core::{
        ContractInfo, Description, Field, Item, Manifest, MethodId, MethodInfo, Param, Reading,
        Shape, Tag, Unit,
    };

    use super::{
        Identity, MAX_RUNNING_JOBS, OwnedShape, RunningJob, StreamLayout, StreamStandby,
        decode_description, encode_description, parse_running_jobs, parse_stream_layouts,
        parse_stream_standby, running_jobs_text, stream_layout_text, stream_standby_text,
    };

    const CONTRACT: ContractInfo = ContractInfo {
        tag: Tag::new("example.thing/1"),
        kind: "sensor",
        methods: &[
            MethodInfo {
                id: 3,
                name: "read",
                params: &[Param {
                    name: "n",
                    shape: Shape::Option(&Shape::U16),
                }],
                returns: Shape::Record(&[Field {
                    name: "x",
                    shape: Shape::Array(&Shape::F32, 2),
                    added: false,
                }]),
                has_out_buffer: true,
                job: false,
                stall_secs: 0,
                reads: false,
                reading: None,
                added: false,
                samples: false,
            },
            MethodInfo {
                id: 5,
                name: "rebuild",
                params: &[],
                returns: Shape::U32,
                has_out_buffer: false,
                job: true,
                stall_secs: 60,
                reads: false,
                reading: Some(Reading::Switch),
                added: false,
                samples: false,
            },
        ],
    };

    fn identity() -> Identity<'static> {
        Identity {
            label: "front",
            bus: "i2c-1",
            state: crate::state::BACKOFF,
            reason: "bus error",
            not_live: false,
            jobs: "",
            streams: "",
            refusal: crate::refusal::Refusal::NONE,
            stream_layouts: "",
            driven_by: "",
        }
    }

    /// The refusal number rides in the identity: each number round-trips as it was sent, and a
    /// number this build does not name is kept as it came (it is never read as none).
    #[test]
    fn the_refusal_number_round_trips_as_sent() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[],
        };
        let mut buf = [0; 512];
        use crate::refusal::Refusal;
        let mut at = |refusal: Refusal| {
            let identity = Identity {
                refusal,
                ..identity()
            };
            let n =
                encode_description(&manifest, &Description::new(), &identity, &mut buf).unwrap();
            decode_description(&buf[..n]).unwrap().refusal
        };
        assert_eq!(at(Refusal::NONE), Refusal::NONE);
        assert_eq!(at(Refusal::ABSENT), Refusal::ABSENT);
        assert_eq!(at(Refusal::FAILED), Refusal::FAILED);
        assert_eq!(at(Refusal::from_code(7)).code(), 7);
    }

    #[test]
    fn a_description_round_trips() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let method = MethodId {
            contract: 0,
            method: 3,
        };
        let mut description = Description::new();
        description.add(
            Item::value("level", method)
                .unit(Unit::Volt, -3)
                .range(-1, 1)
                .step(1)
                .warn_below(-1)
                .warn_above(1)
                .group("pair")
                .field("x"),
        );
        description.add(Item::value("on", method).field("x"));
        description.set_address(0x40);
        description.set_location("/sys/class/hwmon/hwmon2");
        let mut buf = [0; 512];
        let n = encode_description(&manifest, &description, &identity(), &mut buf).unwrap();
        let back = decode_description(&buf[..n]).unwrap();

        assert_eq!(
            (back.label.as_str(), back.bus.as_str(), back.kind.as_str()),
            ("front", "i2c-1", "sensor")
        );
        assert_eq!((back.state, back.reason.as_str()), (Some(1), "bus error"));
        assert_eq!(back.address, Some(0x40));
        assert_eq!(back.location, "/sys/class/hwmon/hwmon2");

        let m = &back.contracts[0].methods[0];
        assert_eq!(back.contracts[0].tag, "example.thing/1");
        assert_eq!(back.contracts[0].kind, "sensor");
        assert_eq!((m.id, m.name.as_str(), m.has_out_buffer), (3, "read", true));
        assert_eq!(
            m.params[0].shape,
            OwnedShape::Option(Box::new(OwnedShape::U16))
        );
        assert_eq!(
            m.returns,
            OwnedShape::Record(vec![(
                "x".to_string(),
                OwnedShape::Array(Box::new(OwnedShape::F32), 2)
            )])
        );
        let item = &back.items[0];
        assert_eq!(item.unit, "V");
        assert_eq!((item.exponent, item.min, item.max), (-3, Some(-1), Some(1)));
        assert_eq!((item.contract, item.method), (0, 3));
        assert_eq!(item.field.as_deref(), Some("x"));
        // The item's own reading, else its method's, else one its shape suggests: a number here.
        assert_eq!(item.reading, Some(Reading::Number));
        assert_eq!(
            (item.step, item.warn_low, item.warn_high),
            (Some(1), Some(-1), Some(1))
        );
        assert_eq!(item.group.as_deref(), Some("pair"));
        assert_eq!(back.items[1].reading, Some(Reading::Number));
        assert_eq!(back.items[1].group, None);
        let jobs: Vec<_> = back.contracts[0]
            .methods
            .iter()
            .map(|m| (m.id, m.job))
            .collect();
        assert_eq!(jobs, [(3, false), (5, true)]);
    }

    /// The running jobs ride in the identity block: they come back, none reads as none, and a
    /// description from a host that never wrote them (the identity block without the field) reads
    /// as none too. The text form holds at most `MAX_RUNNING_JOBS`.
    #[test]
    fn the_streams_standby_and_held_bytes_round_trip_and_their_absence_reads_as_none() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[],
        };
        let mut buf = [0; 512];
        let mut at = |streams: &str| {
            let identity = Identity {
                streams,
                ..identity()
            };
            let n =
                encode_description(&manifest, &Description::new(), &identity, &mut buf).unwrap();
            decode_description(&buf[..n]).unwrap().streams
        };
        assert_eq!(at(""), []);
        let text = stream_standby_text(&[("frames", 256, 0), ("plain", 0, 64)]);
        assert_eq!(text, "frames 256 0 plain 0 64");
        assert_eq!(
            at(&text),
            [
                StreamStandby {
                    name: "frames".to_string(),
                    standby: 256,
                    held: 0
                },
                StreamStandby {
                    name: "plain".to_string(),
                    standby: 0,
                    held: 64
                },
            ]
        );
        // An entry missing a number is skipped, and so is a garbled one.
        assert_eq!(parse_stream_standby("frames x 1 plain 4"), []);
    }

    /// Each stream's buffer count and size ride in the identity beside the standby text, which
    /// reads as it did: a reader of the standby text from before the layouts sees no change.
    #[test]
    fn the_stream_layouts_round_trip_beside_the_standby_text() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[],
        };
        let mut buf = [0; 512];
        let standby = stream_standby_text(&[("frames", 0, 0)]);
        let mut at = |stream_layouts: &str| {
            let identity = Identity {
                streams: &standby,
                stream_layouts,
                ..identity()
            };
            let n =
                encode_description(&manifest, &Description::new(), &identity, &mut buf).unwrap();
            decode_description(&buf[..n]).unwrap()
        };
        assert_eq!(at("").stream_layouts, []);
        let text = stream_layout_text(&[("frames", 6, 4096), ("stats", 2, 64)]);
        assert_eq!(text, "frames 6 4096 stats 2 64");
        let read = at(&text);
        assert_eq!(
            read.stream_layout("frames"),
            Some(&StreamLayout {
                name: "frames".to_string(),
                buffers: 6,
                buffer_bytes: 4096
            })
        );
        assert_eq!(read.stream_layout("stats").map(|l| l.buffers), Some(2));
        assert_eq!(read.stream_layout("none"), None);
        // The standby text is read as before, with the layouts beside it.
        assert_eq!(read.streams.len(), 1);
        assert_eq!(read.streams[0].name, "frames");
        assert_eq!(parse_stream_layouts("frames x 1 stats 2"), []);
    }

    #[test]
    fn the_running_jobs_round_trip_and_their_absence_reads_as_none() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[],
        };
        let mut buf = [0; 512];
        let mut at = |jobs: &str| {
            let identity = Identity { jobs, ..identity() };
            let n =
                encode_description(&manifest, &Description::new(), &identity, &mut buf).unwrap();
            decode_description(&buf[..n]).unwrap().jobs
        };
        assert_eq!(at(""), []);
        let jobs = vec![
            RunningJob {
                id: 0x6a1b_0000_0001,
                done: 40,
                total: 100,
            },
            RunningJob {
                id: 2,
                done: 0,
                total: 0,
            },
        ];
        assert_eq!(at(&running_jobs_text(&jobs)), jobs);
        assert_eq!(jobs[0].percent(), Some(40));
        assert_eq!(jobs[1].percent(), None);
        assert_eq!(jobs[0].words(), "job 0x6a1b00000001 running 40%");
        assert_eq!(jobs[1].words(), "job 0x2 running");
        // Over the bound is cut at the bound, never longer.
        let many = vec![jobs[1]; MAX_RUNNING_JOBS + 5];
        assert_eq!(
            parse_running_jobs(&running_jobs_text(&many)).len(),
            MAX_RUNNING_JOBS
        );
        // An entry that is not one is skipped.
        assert_eq!(
            parse_running_jobs("zz 1:2/3 :/ 4"),
            [RunningJob {
                id: 1,
                done: 2,
                total: 3
            }]
        );
    }

    /// The old-description compatibility: a description encoded in the layout a host from before
    /// the unit state and the real ranges sends (the encoder's own layout, with those fields left
    /// out) must decode, and each item's state is then decided by its unit string. Built by the
    /// encoder, never by patching bytes.
    #[test]
    fn each_unit_state_round_trips_and_an_old_description_decides_by_the_unit() {
        use super::super::description::Layout;
        use lemnos_core::UnitState;
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let method = MethodId {
            contract: 0,
            method: 3,
        };
        // The three states, each round-tripped.
        let mut description = Description::new();
        description.add(Item::value("volts", method).unit(Unit::Volt, 0));
        description.add(Item::value("count", method).dimensionless());
        description.add(Item::value("mystery", method));
        let mut buf = [0; 512];
        let n = encode_description(&manifest, &description, &identity(), &mut buf).unwrap();
        let back = decode_description(&buf[..n]).unwrap();
        let states: Vec<_> = back.items.iter().map(|item| item.unit_state).collect();
        assert_eq!(
            states,
            [
                UnitState::Known,
                UnitState::Dimensionless,
                UnitState::Unknown
            ]
        );

        // The same items, shaped, as a host from before the state encodes them.
        let mut shaped = Description::new();
        shaped.add(
            Item::value("volts", method)
                .unit(Unit::Volt, 0)
                .step(7)
                .group("pair"),
        );
        shaped.add(
            Item::value("count", method)
                .dimensionless()
                .step(3)
                .warn_below(-1),
        );
        shaped.add(Item::value("mystery", method).warn_above(9));
        let mut old = [0; 512];
        let n = super::super::description::encode_as(
            &manifest,
            &shaped,
            &identity(),
            &mut old,
            Layout::BeforeUnitState,
        )
        .unwrap();
        let mut current = [0; 512];
        let m = encode_description(&manifest, &shaped, &identity(), &mut current).unwrap();
        // The layouts differ by the state's two bytes and the two real-range options' presence
        // bytes per item (absent here): the old one is strictly shorter.
        assert!(m > n);
        let back = decode_description(&old[..n])
            .expect("a description from before the unit state still decodes");
        assert_eq!(back.items.len(), 3);
        assert_eq!(back.items[0].unit, "V");
        assert_eq!(back.items[0].unit_state, UnitState::Known);
        assert_eq!(back.items[1].unit, "");
        assert_eq!(back.items[1].unit_state, UnitState::Unknown);
        assert_eq!(back.items[2].unit_state, UnitState::Unknown);
        // The fields read from the right bytes.
        assert_eq!(back.items[0].step, Some(7));
        assert_eq!(back.items[0].group.as_deref(), Some("pair"));
        assert_eq!(back.items[1].step, Some(3));
        assert_eq!(back.items[1].warn_low, Some(-1));
        assert_eq!(back.items[2].warn_high, Some(9));
    }

    /// A real-valued range and step cross the wire as the description gives them, and an item with
    /// none reads none.
    #[test]
    fn a_real_range_and_step_cross_the_wire() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let method = MethodId {
            contract: 0,
            method: 3,
        };
        let mut description = Description::new();
        description.add(
            Item::value("field", method)
                .unit(Unit::Tesla, 0)
                .real_range(-0.0013, 0.0013)
                .real_step(0.000_3),
        );
        description.add(Item::value("plain", method).dimensionless());
        let mut buf = [0; 512];
        let n = encode_description(&manifest, &description, &identity(), &mut buf).unwrap();
        let back = decode_description(&buf[..n]).unwrap();
        assert_eq!(back.items[0].real_min, Some(-0.0013));
        assert_eq!(back.items[0].real_max, Some(0.0013));
        assert_eq!(back.items[0].real_step, Some(0.000_3));
        assert_eq!(
            (
                back.items[1].real_min,
                back.items[1].real_max,
                back.items[1].real_step
            ),
            (None, None, None)
        );
    }

    /// The identity trailer's length for `description`, measured by encoding it alone.
    fn trailer_len(manifest: &Manifest, description: &Description) -> usize {
        let mut tail = [0; 512];
        let mut out = lemnos_core::Writer::new(&mut tail);
        super::super::description::encode_trailer(
            manifest,
            description,
            &identity(),
            &mut out,
            super::super::description::Layout::Current,
        )
        .unwrap();
        out.len()
    }

    #[test]
    fn a_description_from_before_job_methods_reads_as_having_none() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let description = Description::new();
        let mut buf = [0; 512];
        let n = encode_description(&manifest, &description, &identity(), &mut buf).unwrap();
        // The added fields come last (a count of zero, 2 bytes), then the identity trailer. The job
        // list sits just before that: a count of one, then one job record, a block of 3 bytes
        // (contract 0, method 5), its length first.
        let jobs_end = n - 2 - trailer_len(&manifest, &description);
        assert_eq!(buf[jobs_end - 9..jobs_end], [1, 0, 3, 0, 0, 0, 0, 5, 0]);
        // A reader from before the job list stops at the items.
        let back = decode_description(&buf[..jobs_end - 9]).unwrap();
        assert!(back.contracts[0].methods.iter().all(|m| !m.job));
        // One that names a method the contracts don't have can't be trusted.
        buf[jobs_end - 2] = 9;

        assert!(decode_description(&buf[..n]).is_err());
    }

    #[test]
    fn a_description_from_before_the_identity_reads_with_none() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let description = Description::new();
        let mut buf = [0; 512];
        let n = encode_description(&manifest, &description, &identity(), &mut buf).unwrap();
        let back =
            decode_description(&buf[..n - 2 - trailer_len(&manifest, &description)]).unwrap();
        assert_eq!(
            (back.label.as_str(), back.state, back.kind.as_str()),
            ("", None, "")
        );
        assert_eq!(back.contracts[0].kind, "");
        assert_eq!(back.contracts[0].methods.len(), 2);
        assert!(
            back.live,
            "a host from before the identity described a running driver"
        );
    }

    /// A device whose driver is not running is described from the manifest alone: the identity
    /// says so (`not_live`), its contracts and methods come through, and it has no items. A
    /// description with a running driver reads as live.
    #[test]
    fn a_device_whose_driver_is_not_running_says_so_and_keeps_its_manifest() {
        let manifest = Manifest {
            name: "n",
            needs: &[],
            provides: &[CONTRACT],
        };
        let mut buf = [0; 512];
        let not_live = Identity {
            not_live: true,
            ..identity()
        };
        let n = encode_description(&manifest, &Description::new(), &not_live, &mut buf).unwrap();
        let back = decode_description(&buf[..n]).unwrap();
        assert!(!back.live);
        assert_eq!((back.state, back.reason.as_str()), (Some(1), "bus error"));
        assert_eq!(back.contracts[0].methods.len(), 2);
        assert!(back.items.is_empty());

        let n = encode_description(&manifest, &Description::new(), &identity(), &mut buf).unwrap();
        assert!(decode_description(&buf[..n]).unwrap().live);
    }

    #[test]
    fn a_shape_nested_without_end_is_refused() {
        // One contract, one method, one param, then Option forever.
        let mut bytes = vec![1, 0];
        bytes.extend([3, 0, 0, 0, b'a', b'/', b'1']);
        bytes.extend([1, 0, 0, 0]);
        bytes.extend([0, 0, 0, 0]);
        bytes.extend([1, 0, 0, 0, 0, 0]);
        bytes.extend([14; 64]);
        assert!(decode_description(&bytes).is_err());
    }
}

/// The hashes have to move when a part of the definition moves, and not otherwise. Copies of the
/// frame table, each with one change, show which changes a part's hash reads and which it does
/// not: an added field or an added frame kind is left out, a changed base is not.
#[allow(dead_code, unused_imports)]
mod layout {
    use super::*;

    /// A copy of the table with a jobs part of `$jobs` and a Hello of `$hello` fields.
    macro_rules! copy_of_table {
        ($name:ident { hello: [$($hello:tt)*], jobs: [$($jobs:tt)*] }) => {
            mod $name {
                use lemnos_core::{Decode, Encode, Reader, Tail, Writer};

                use super::super::super::{Build, LemnosName, WireError};
                use super::super::super::hash;

                frames! {
                    "core" = 0 {
                        1 Hello { core: u64, lemnos: LemnosName<'a>, version: u16, name: &'a str, events: bool, parts: Tail<&'a [u8]> $($hello)* }
                        2 Welcome { core: u64, lemnos: LemnosName<'a>, version: u16, features: u64, host: &'a str, parts: Tail<&'a [u8]> }
                    }
                    "jobs" = 1 bit JOBS {
                        40 Probe { id: u32 }
                        $($jobs)*
                    }
                }
            }
        };
    }

    copy_of_table!(same {
        hello: [],
        jobs: []
    });
    // An appended field of an existing frame is an addition: it is not in the hash.
    copy_of_table!(tail_added { hello: [, more: Tail<u8>], jobs: [] });
    // An appended frame kind is an addition too: the part's hash is unchanged.
    copy_of_table!(kind_added { hello: [], jobs: [added 41 Extra { id: u32 }] });
    // A field that is not appended changes what the frame means to an old reader.
    copy_of_table!(field_added { hello: [, more: u8], jobs: [] });
    copy_of_table!(kind_base { hello: [], jobs: [41 Extra { id: u32 }] });

    mod renamed {
        use lemnos_core::{Decode, Encode, Reader, Tail, Writer};

        use super::super::super::hash;
        use super::super::super::{Build, LemnosName, WireError};

        frames! {
            "core" = 0 {
                1 Hello { core: u64, lemnos: LemnosName<'a>, version: u16, title: &'a str, events: bool, parts: Tail<&'a [u8]> }
                2 Welcome { core: u64, lemnos: LemnosName<'a>, version: u16, features: u64, host: &'a str, parts: Tail<&'a [u8]> }
            }
            "jobs" = 1 bit JOBS { 40 Probe { id: u32 } }
        }
    }

    mod retyped {
        use lemnos_core::{Decode, Encode, Reader, Tail, Writer};

        use super::super::super::hash;
        use super::super::super::{Build, LemnosName, WireError};

        frames! {
            "core" = 0 {
                1 Hello { core: u64, lemnos: LemnosName<'a>, version: u32, name: &'a str, events: bool, parts: Tail<&'a [u8]> }
                2 Welcome { core: u64, lemnos: LemnosName<'a>, version: u16, features: u64, host: &'a str, parts: Tail<&'a [u8]> }
            }
            "jobs" = 1 bit JOBS { 40 Probe { id: u32 } }
        }
    }

    mod one_constant {
        constants! {
            pub const LIMIT: u32 = 1;
        }
    }

    mod another_constant {
        constants! {
            pub const LIMIT: u32 = 2;
        }
    }

    #[test]
    fn the_same_table_hashes_the_same_for_the_same_definition() {
        assert_eq!(
            same::Frame::fold_part(hash::OFFSET, 0),
            same::Frame::fold_part(hash::OFFSET, 0)
        );
        assert_ne!(
            same::Frame::fold_part(hash::OFFSET, 0),
            Frame::fold_part(hash::OFFSET, 0),
            "the copy is smaller than the real core, so it must hash differently"
        );
    }

    #[test]
    fn a_changed_base_moves_the_core_it_belongs_to() {
        let base = same::Frame::fold_part(hash::OFFSET, 0);
        assert_ne!(base, renamed::Frame::fold_part(hash::OFFSET, 0));
        assert_ne!(base, retyped::Frame::fold_part(hash::OFFSET, 0));
        assert_ne!(base, field_added::Frame::fold_part(hash::OFFSET, 0));
    }

    #[test]
    fn an_appended_field_or_frame_kind_leaves_the_hash_alone() {
        let core = same::Frame::fold_part(hash::OFFSET, 0);
        let jobs = same::Frame::fold_part(hash::OFFSET, 3);
        assert_eq!(core, tail_added::Frame::fold_part(hash::OFFSET, 0));
        assert_eq!(jobs, kind_added::Frame::fold_part(hash::OFFSET, 3));
    }

    #[test]
    fn a_frame_kind_in_a_part_moves_only_that_part() {
        assert_eq!(
            same::Frame::fold_part(hash::OFFSET, 0),
            kind_base::Frame::fold_part(hash::OFFSET, 0),
            "a base frame in the jobs part is not in the core"
        );
        assert_ne!(
            same::Frame::fold_part(hash::OFFSET, 1),
            kind_base::Frame::fold_part(hash::OFFSET, 1)
        );
    }

    #[test]
    fn a_constant_that_changes_moves_the_hash() {
        assert_ne!(
            one_constant::fold_constants(hash::OFFSET),
            another_constant::fold_constants(hash::OFFSET)
        );
    }

    #[test]
    fn the_core_hash_is_built_from_the_core_frames_and_constants() {
        let mut hash = hash::OFFSET;
        hash = fold_constants(hash);
        hash = state::fold_constants(hash);
        hash = health::fold_constants(hash);
        hash = Frame::fold_part(hash, 0);
        hash = crate::protocol::description::fold_framing(hash);
        hash = crate::ring::fold_constants(hash);
        assert_eq!(hash, CORE_HASH);
    }

    #[test]
    fn each_part_hash_is_its_own_declaration() {
        for (i, hash) in PART_HASHES.iter().enumerate() {
            assert_eq!(*hash, section_hash(i as u8 + 1));
        }
        let mut hash = Frame::fold_part(hash::OFFSET, 1);
        hash = handles::fold_constants(hash);
        assert_ne!(
            PART_HASHES[0], hash,
            "the name, number and bit are folded too"
        );
        assert_eq!(
            PART_NAMES,
            [
                "stream-handles",
                "packages",
                "jobs",
                "shared-rings",
                "endpoints",
                "consumer-hold",
                "frame-starts",
                "job-bell"
            ]
        );
        // The frame-starts part's bit is 1 << 9: 64, 128 and 256 are feature bits that are not parts.
        // The job-bell part's is 1 << 10.
        assert_eq!(PART_BITS, [1, 2, 4, 8, 16, 32, 512, 1024]);
        assert_eq!(feature::EVERY, 63 | 512 | 1024);
        assert_eq!(PARTS, 8);
        assert_eq!(
            feature::EVERY
                & (crate::ENDPOINTS_END
                    | crate::BOARD_ID
                    | crate::CALL_OUTCOME
                    | crate::DAEMON_HEALTH),
            0,
            "no part takes a feature bit that is not a part's"
        );
        // The shared-rings part folds the ticket's descriptor order and rights too, not only the rings'.
        assert_ne!(
            crate::ring::fold_shared_rings(0),
            crate::ring::fds::fold_constants(0),
            "the ticket's descriptors and rights are folded into the shared-rings part"
        );
    }

    /// The shared-rings part's hash is the value `docs/wire.md` and `shm/README.md` record. It
    /// folds the shm layouts (the ring's and the marks page's), the descriptor layout and the frame
    /// metadata. A change to any of those moves it, so this is where that shows: update the docs'
    /// value with it, and say so in the change.
    #[test]
    fn the_shared_rings_part_hash_is_the_recorded_one() {
        let index = PART_NAMES
            .iter()
            .position(|name| *name == "shared-rings")
            .expect("the shared-rings part");
        assert_eq!(
            PART_HASHES[index], 0x981c_6833_e833_0a91,
            "the shared-rings part hash moved: {:#018x}",
            PART_HASHES[index]
        );
    }

    /// The consumer-hold part's hash is the value `docs/wire.md` records. A change to its frame moves
    /// it: update the docs' value with it, and say so in the change.
    #[test]
    fn the_consumer_hold_part_hash_is_the_recorded_one() {
        let index = PART_NAMES
            .iter()
            .position(|name| *name == "consumer-hold")
            .expect("the consumer-hold part");
        assert_eq!(
            PART_HASHES[index], 0xcde0_74f0_6510_cd51,
            "the consumer-hold part hash moved: {:#018x}",
            PART_HASHES[index]
        );
    }

    /// The core hash and the part hashes below are the values `docs/wire.md` records, under "Core and
    /// parts". Each is pinned here beside the shared-rings and consumer-hold pins, so a change that
    /// moves one shows in the test, and the doc is updated with it in the same change.
    #[test]
    fn the_core_hash_is_the_recorded_one() {
        assert_eq!(
            CORE_HASH, 0x40b5_b529_0df3_2c80,
            "the core hash moved: {CORE_HASH:#018x}"
        );
    }

    /// The part hashes `docs/wire.md` records, each by its name in [`PART_NAMES`].
    #[test]
    fn the_stream_handles_part_hash_is_the_recorded_one() {
        assert_recorded_part("stream-handles", 0x5b32_fb2e_c8df_a5ed);
    }

    #[test]
    fn the_packages_part_hash_is_the_recorded_one() {
        assert_recorded_part("packages", 0x818f_26c4_04b4_f968);
    }

    #[test]
    fn the_jobs_part_hash_is_the_recorded_one() {
        assert_recorded_part("jobs", 0x3530_3586_6faf_89f5);
    }

    #[test]
    fn the_endpoints_part_hash_is_the_recorded_one() {
        assert_recorded_part("endpoints", 0x0360_3423_62a7_f9d9);
    }

    /// The frame-starts part folds the start record's field, length and states
    /// (`crate::ring::starts`): a change to the record moves it, and no other part.
    #[test]
    fn the_frame_starts_part_hash_is_the_recorded_one() {
        assert_recorded_part("frame-starts", 0x2fa7_a806_ad3b_ef26);
    }

    /// The job-bell part: its one frame, StreamOpenBell.
    #[test]
    fn the_job_bell_part_hash_is_the_recorded_one() {
        assert_recorded_part("job-bell", 0xd506_c23f_837b_62d5);
    }

    /// The hash of the part called `name` is `expected`: the value `docs/wire.md` records.
    fn assert_recorded_part(name: &str, expected: u64) {
        let index = PART_NAMES
            .iter()
            .position(|part| *part == name)
            .unwrap_or_else(|| panic!("the {name} part"));
        assert_eq!(
            PART_HASHES[index], expected,
            "the {name} part hash moved: {:#018x}",
            PART_HASHES[index]
        );
    }

    /// BOARD_ID is a feature bit of the Welcome, not a part: it is not one of the parts' bits, has no
    /// hash of its own, and so moves none.
    #[test]
    fn the_board_id_bit_is_a_feature_bit_and_no_part() {
        assert_eq!(BOARD_ID, 128);
        assert!(!PART_BITS.contains(&BOARD_ID));
        assert_eq!(BOARD_ID & feature::EVERY, 0);
    }

    /// CALL_OUTCOME is a feature bit of the Welcome, not a part, and its frames are added kinds of the
    /// core: the bit is not a part's, and it moves no hash.
    #[test]
    fn the_call_outcome_bit_is_a_feature_bit_and_no_part() {
        assert_eq!(CALL_OUTCOME, 256);
        assert!(!PART_BITS.contains(&CALL_OUTCOME));
        assert_eq!(CALL_OUTCOME & feature::EVERY, 0);
        assert_eq!(CALL_OUTCOME & (BOARD_ID | ENDPOINTS_END), 0);
        assert_eq!(
            (
                outcome::UNKNOWN,
                outcome::APPLIED,
                outcome::NOT_APPLIED,
                outcome::PENDING
            ),
            (0, 1, 2, 3)
        );
    }

    /// DAEMON_HEALTH is a feature bit of the Welcome, not a part, and its frames are added kinds
    /// of the core: the bit is not a part's, and it moves no hash.
    #[test]
    fn the_daemon_health_bit_is_a_feature_bit_and_no_part() {
        assert_eq!(DAEMON_HEALTH, 2048);
        assert!(!PART_BITS.contains(&DAEMON_HEALTH));
        assert_eq!(DAEMON_HEALTH & feature::EVERY, 0);
        assert_eq!(DAEMON_HEALTH & (BOARD_ID | ENDPOINTS_END | CALL_OUTCOME), 0);
    }

    #[test]
    fn the_parts_and_the_core_are_different_hashes() {
        let mut all = vec![CORE_HASH];
        all.extend(PART_HASHES);
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn a_dummy_part_moves_neither_the_core_nor_any_other_part() {
        // The same core and jobs frames, with one extra part declared after them. The extra part
        // must not change the core's base, nor the jobs part's hash.
        mod with_dummy {
            use lemnos_core::{Decode, Encode, Reader, Tail, Writer};

            use super::super::super::hash;
            use super::super::super::{Build, LemnosName, WireError};

            frames! {
                "core" = 0 {
                    1 Hello { core: u64, lemnos: LemnosName<'a>, version: u16, name: &'a str, events: bool, parts: Tail<&'a [u8]> }
                    2 Welcome { core: u64, lemnos: LemnosName<'a>, version: u16, features: u64, host: &'a str, parts: Tail<&'a [u8]> }
                }
                "jobs" = 1 bit JOBS { 40 Probe { id: u32 } }
                "dummy" = 2 bit DUMMY { added 42 Extra { id: u32 } }
            }
        }
        mod without {
            use lemnos_core::{Decode, Encode, Reader, Tail, Writer};

            use super::super::super::hash;
            use super::super::super::{Build, LemnosName, WireError};

            frames! {
                "core" = 0 {
                    1 Hello { core: u64, lemnos: LemnosName<'a>, version: u16, name: &'a str, events: bool, parts: Tail<&'a [u8]> }
                    2 Welcome { core: u64, lemnos: LemnosName<'a>, version: u16, features: u64, host: &'a str, parts: Tail<&'a [u8]> }
                }
                "jobs" = 1 bit JOBS { 40 Probe { id: u32 } }
            }
        }
        assert_eq!(
            with_dummy::Frame::fold_part(hash::OFFSET, 0),
            without::Frame::fold_part(hash::OFFSET, 0),
            "adding a part must not move the core's base"
        );
        assert_eq!(
            with_dummy::section_hash(1),
            without::section_hash(1),
            "adding a part must not move the jobs part"
        );
        assert_ne!(with_dummy::section_hash(2), without::section_hash(1));
    }

    #[test]
    fn the_wire_fold_and_the_core_fold_are_the_same_function() {
        for value in [0, 1, u64::MAX, 0x0123_4567_89ab_cdef] {
            assert_eq!(
                lemnos_core::layout::word(hash::OFFSET, value),
                hash::word(hash::OFFSET, value)
            );
        }
        assert_eq!(
            lemnos_core::layout::text(hash::OFFSET, "hello"),
            hash::text(hash::OFFSET, "hello")
        );
    }

    #[test]
    fn the_spec_states_this_builds_the_core_and_part_hashes() {
        let text = include_str!("../../../../docs/wire.md");
        let core = format!("{CORE_HASH:#018x}");
        assert!(
            text.contains(&core),
            "docs/wire.md must state the core hash {core}, the one this build computes"
        );
        for (name, hash) in PART_NAMES.iter().zip(PART_HASHES) {
            let hash = format!("{hash:#018x}");
            assert!(
                text.contains(&hash),
                "docs/wire.md must state the hash {hash} of part `{name}`"
            );
        }
    }
}

/// A handshake is read in one order, whatever the peer is: its core hash and Lemnos version
/// first, then the rest, then the part hashes. A peer from another core is refused on the prefix
/// alone; a peer whose part differs is refused by name.
mod handshake {
    use super::*;

    fn frame(kind: u16, prefix: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut body = kind.to_le_bytes().to_vec();
        body.extend_from_slice(prefix);
        body.extend_from_slice(tail);
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend(body);
        out
    }

    fn name(text: &str) -> [u8; NAME_BYTES] {
        let mut out = [0; NAME_BYTES];
        out[..text.len()].copy_from_slice(text.as_bytes());
        out
    }

    #[test]
    fn another_core_is_refused_whatever_follows_its_prefix() {
        let other = 0x1122_3344_5566_7788u64;
        let mut prefix = other.to_le_bytes().to_vec();
        prefix.extend_from_slice(&name("9.9.9"));
        // Nothing in the tail is a Hello's: it would be malformed if it were read.
        let bytes = frame(1, &prefix, &[0xff]);
        assert_eq!(
            decode(&bytes),
            Err(WireError::LayoutMismatch(Build {
                core: other,
                name: name("9.9.9"),
            }))
        );
        let Err(WireError::LayoutMismatch(peer)) = decode(&bytes) else {
            unreachable!()
        };
        assert_eq!(peer.lemnos(), "9.9.9");
        let text = WireError::LayoutMismatch(peer).to_string();
        assert!(
            text.contains("9.9.9") && text.contains("0x1122334455667788"),
            "{text}"
        );
        assert!(text.starts_with("core protocol differs"), "{text}");
        assert!(!text.contains("revision"), "{text}");
    }

    #[test]
    fn a_welcome_from_another_core_is_refused_the_same_way() {
        let mut prefix = 7u64.to_le_bytes().to_vec();
        prefix.extend_from_slice(&name("old"));
        let bytes = frame(2, &prefix, &[]);
        assert!(matches!(
            decode(&bytes),
            Err(WireError::LayoutMismatch(peer)) if peer.core == 7 && peer.lemnos() == "old"
        ));
    }

    fn hello_tail(parts: &[u8]) -> Vec<u8> {
        // A Hello's name, events flag and then its parts (length, then bytes).
        let mut tail = vec![4, 0, 0, 0, b'a', b'b', b'c', b'd', 1];
        tail.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        tail.extend_from_slice(parts);
        tail
    }

    #[test]
    fn the_same_core_and_parts_read_on() {
        let mut prefix = CORE_HASH.to_le_bytes().to_vec();
        prefix.extend_from_slice(&name(LEMNOS));
        prefix.extend_from_slice(&VERSION.to_le_bytes());
        let bytes = frame(1, &prefix, &hello_tail(&PART_BYTES));
        let (back, used) = decode(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(
            back,
            Frame::Hello {
                core: CORE_HASH,
                lemnos: LemnosName(LEMNOS),
                version: VERSION,
                name: "abcd",
                events: true,
                parts: Tail(&PART_BYTES),
                knows: Tail(0),
            },
            "a hello from before `knows` reads as knowing nothing"
        );
    }

    fn records(list: &[(&str, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (part, hash) in list {
            out.push(part.len() as u8);
            out.extend_from_slice(part.as_bytes());
            out.extend_from_slice(&hash.to_le_bytes());
        }
        out
    }

    fn ours() -> Vec<(&'static str, u64)> {
        PART_NAMES.iter().copied().zip(PART_HASHES).collect()
    }

    #[test]
    fn a_part_that_differs_is_refused_by_name_and_the_rest_agrees() {
        let list: Vec<(&str, u64)> = ours()
            .into_iter()
            .map(|(part, hash)| {
                if part == "packages" {
                    (part, hash ^ 1)
                } else {
                    (part, hash)
                }
            })
            .collect();
        let parts = check_parts(&records(&list)).unwrap();
        assert_eq!(parts.refused, feature::PACKAGES);
        assert_eq!(parts.agreed, feature::EVERY & !feature::PACKAGES);
        assert_eq!(parts.theirs[1], PART_HASHES[1] ^ 1);
    }

    #[test]
    fn a_hello_with_a_refused_part_still_reads_on() {
        let list: Vec<(&str, u64)> = ours()
            .into_iter()
            .map(|(part, hash)| {
                if part == "jobs" {
                    (part, hash ^ 1)
                } else {
                    (part, hash)
                }
            })
            .collect();
        let mut prefix = CORE_HASH.to_le_bytes().to_vec();
        prefix.extend_from_slice(&name(LEMNOS));
        prefix.extend_from_slice(&VERSION.to_le_bytes());
        let bytes = frame(1, &prefix, &hello_tail(&records(&list)));
        let (back, _) = decode(&bytes).unwrap().unwrap();
        let Frame::Hello { parts, .. } = back else {
            panic!("a Hello");
        };
        assert_eq!(check_parts(parts.0).unwrap().refused, feature::JOBS);
    }

    #[test]
    fn unknown_part_names_are_ignored() {
        let mut list = ours();
        list.push(("a-future-part", 9));
        let parts = check_parts(&records(&list)).unwrap();
        assert_eq!(parts.agreed, feature::EVERY);
        assert_eq!(parts.refused, 0);
    }

    #[test]
    fn a_part_the_peer_lacks_is_not_agreed_and_not_refused() {
        let parts = check_parts(&records(&ours()[..1])).unwrap();
        assert_eq!(parts.agreed, feature::STREAM_HANDLES);
        assert_eq!(parts.refused, 0);
    }

    #[test]
    fn truncated_part_records_are_malformed() {
        let mut bytes = records(&ours());
        bytes.pop();
        assert_eq!(check_parts(&bytes), Err(WireError::Malformed));
    }

    #[test]
    fn this_build_agrees_with_itself_on_every_part() {
        let parts = check_parts(&PART_BYTES).unwrap();
        assert_eq!(parts.agreed, feature::EVERY);
        assert_eq!(parts.refused, 0);
    }

    #[test]
    fn a_short_handshake_is_malformed_not_mismatched() {
        let bytes = frame(1, &[1, 2, 3], &[]);
        assert_eq!(decode(&bytes), Err(WireError::Malformed));
    }
}

/// The refusal number through the type: 0, 1, 2 and 7 each keep their code, and name a kind only
/// where one exists. The match below has no wildcard, so a new `RefusalKind` breaks the build
/// until its number is given in `Refusal::of`, and the test then checks the new number too.
#[test]
fn a_refusal_number_gives_its_kind_and_keeps_its_code() {
    use crate::refusal::{ABSENT, FAILED, NONE, Refusal};
    use lemnos_core::RefusalKind;

    let none = Refusal::from_code(NONE);
    assert!(none.is_none() && !none.is_unknown() && none.kind().is_none());
    assert_eq!(none.to_string(), "none");

    let absent = Refusal::from_code(ABSENT);
    assert_eq!(absent.kind(), Some(RefusalKind::Absent));
    assert!(!absent.is_none() && !absent.is_unknown());
    assert_eq!(absent.to_string(), "absent");

    let failed = Refusal::from_code(FAILED);
    assert_eq!(failed.kind(), Some(RefusalKind::Failed));
    assert!(!failed.is_none() && !failed.is_unknown());
    assert_eq!(failed.to_string(), "failed");

    let seven = Refusal::from_code(7);
    assert_eq!(seven.code(), 7);
    assert_eq!(seven.kind(), None);
    assert!(seven.is_unknown() && !seven.is_none());
    assert_eq!(seven.to_string(), "unknown (code 7)");

    assert_eq!(Refusal::NONE, none);
    assert_eq!(Refusal::ABSENT, absent);
    assert_eq!(Refusal::FAILED, failed);
    assert_eq!(Refusal::default(), none);
}

/// Every kind maps to its number and back, through the type the bridge and the client use.
#[test]
fn every_refusal_kind_has_its_number_in_the_table() {
    use crate::refusal::Refusal;
    use lemnos_core::RefusalKind;

    for kind in [RefusalKind::Absent, RefusalKind::Failed] {
        // No wildcard: a new kind fails to compile here until it is listed in the table.
        match kind {
            RefusalKind::Absent | RefusalKind::Failed => {}
        }
        let refusal = Refusal::of(Some(kind));
        assert_eq!(refusal.kind(), Some(kind));
        assert!(!refusal.is_none() && !refusal.is_unknown());
    }
    assert_eq!(Refusal::of(None), Refusal::NONE);
}

/// The bytes of a device frame's stall fields with an empty reason: state, two times, the reason's
/// length.
const STALL_BYTES: usize = 1 + 8 + 8 + 4;

#[test]
fn a_device_from_before_its_stall_reads_as_having_none() {
    let with = Frame::Device {
        id: 1,
        device: 2,
        name: "a",
        driver: "b",
        tags: "c/1",
        state: state::RUNNING,
        health: health::OK,
        reason: "",
        link: Tail(""),
        jobs: Tail(""),
        refusal: Tail(0),
        stall: Tail(stall::ENDED),
        stall_since: Tail(7),
        stall_ended: Tail(11),
        stall_reason: Tail("no frame"),
    };
    let mut buf = [0; 128];
    let n = encode(&with, &mut buf).unwrap();
    let (frame, used) = decode(&buf[..n]).unwrap().unwrap();
    assert_eq!((frame, used), (with, n));
    // What a host from before the stall sends: the frame ending at the refusal byte.
    let older = n - STALL_BYTES - "no frame".len();
    buf[..4].copy_from_slice(&((older - 4) as u32).to_le_bytes());
    let (frame, used) = decode(&buf[..older]).unwrap().unwrap();
    assert_eq!(used, older);
    let Frame::Device {
        stall,
        stall_since,
        stall_ended,
        stall_reason,
        ..
    } = frame
    else {
        panic!("{frame:?}");
    };
    assert_eq!(
        (stall, stall_since, stall_ended, stall_reason),
        (Tail(stall::NONE), Tail(0), Tail(0), Tail(""))
    );
}
