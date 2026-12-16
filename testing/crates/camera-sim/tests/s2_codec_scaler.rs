//! End-to-end integration tests for the simulated `image.scaler/1` (`SimScaler`) and
//! `codec.block/1` (`SimCodec`) blocks over both `Memory::Memfd` and `Memory::DmaHeap`.

use std::sync::Arc;
use std::time::Duration;

use lemnos_camera_sim::{
    CODEC_BLOCK_NAME, Memory, SCALER_FORMATS, SCALER_MAX_SIDE, Sim, SimBuffers, codec_pattern,
};
use lemnos_client::{Client, FrameStream};
use lemnos_contract_codec_block::work::Builder as WorkBuilder;
use lemnos_contract_codec_block::{
    BufferRef, COMPLETION_BYTES, CodecBlock, Completion, DATA_OFFSET, JOB_BYTES as CODEC_JOB_BYTES,
    Job, JobStatus, MAX_BLOCK_NAME, MAX_STREAM_NAME as CODEC_MAX_STREAM_NAME,
};
use lemnos_contract_image_scaler::{
    Filter, ImageRef, ImageScaler, JOB_BYTES as SCALER_JOB_BYTES,
    MAX_STREAM_NAME as SCALER_MAX_STREAM_NAME, ScaleJob,
};
use lemnos_core::{Decode, Encode, Reader, Status, Writer};
use lemnos_linux_stream::LinuxStreams;

const TIMEOUT: Duration = Duration::from_secs(5);

const GREY: u32 = u32::from_le_bytes(*b"GREY");
const RG24: u32 = u32::from_le_bytes(*b"RG24");
const BG24: u32 = u32::from_le_bytes(*b"BG24");
const BGRA: u32 = u32::from_le_bytes(*b"BGRA");
const NV12: u32 = u32::from_le_bytes(*b"NV12");
const NV21: u32 = u32::from_le_bytes(*b"NV21");
const YU12: u32 = u32::from_le_bytes(*b"YU12");
const R8: u32 = u32::from_le_bytes(*b"R8  ");

const SLOT_SOURCE: u32 = 0;
const SLOT_PICTURE: u32 = 1;
const TAG_SETUP: u32 = 1;
const TAG_STAMP: u32 = 2;

fn device_index(client: &Client, name: &str) -> u32 {
    client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("device {name} present"))
        .index
}

// ---------------------------------------------------------------- independent scalar reference

struct RefPlane {
    offset: usize,
    w: usize,
    h: usize,
    ch: usize,
    stride: usize,
}

fn ref_planes(fourcc: u32, w: usize, h: usize) -> (Vec<RefPlane>, usize) {
    match fourcc {
        GREY => (
            vec![RefPlane {
                offset: 0,
                w,
                h,
                ch: 1,
                stride: w,
            }],
            w * h,
        ),
        RG24 | BG24 => (
            vec![RefPlane {
                offset: 0,
                w,
                h,
                ch: 3,
                stride: w * 3,
            }],
            w * h * 3,
        ),
        BGRA => (
            vec![RefPlane {
                offset: 0,
                w,
                h,
                ch: 4,
                stride: w * 4,
            }],
            w * h * 4,
        ),
        NV12 | NV21 => {
            let y = w * h;
            let uv = w * (h / 2);
            (
                vec![
                    RefPlane {
                        offset: 0,
                        w,
                        h,
                        ch: 1,
                        stride: w,
                    },
                    RefPlane {
                        offset: y,
                        w: w / 2,
                        h: h / 2,
                        ch: 2,
                        stride: w,
                    },
                ],
                y + uv,
            )
        }
        YU12 => {
            let y = w * h;
            let c = (w / 2) * (h / 2);
            (
                vec![
                    RefPlane {
                        offset: 0,
                        w,
                        h,
                        ch: 1,
                        stride: w,
                    },
                    RefPlane {
                        offset: y,
                        w: w / 2,
                        h: h / 2,
                        ch: 1,
                        stride: w / 2,
                    },
                    RefPlane {
                        offset: y + c,
                        w: w / 2,
                        h: h / 2,
                        ch: 1,
                        stride: w / 2,
                    },
                ],
                y + 2 * c,
            )
        }
        other => panic!("unsupported test fourcc {other:#x}"),
    }
}

fn ref_scale(
    src: &[u8],
    fourcc: u32,
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    filter: Filter,
) -> Vec<u8> {
    let (sp, in_len) = ref_planes(fourcc, sw, sh);
    let (dp, out_len) = ref_planes(fourcc, dw, dh);
    assert_eq!(src.len(), in_len);
    let mut dst = vec![0u8; out_len];

    for (s, d) in sp.iter().zip(dp.iter()) {
        let ch = s.ch;
        for dy in 0..d.h {
            for dx in 0..d.w {
                for c in 0..ch {
                    let v = match filter {
                        Filter::Area => {
                            let y0 = dy * s.h / d.h;
                            let y1 = ((dy + 1) * s.h / d.h).max(y0 + 1);
                            let x0 = dx * s.w / d.w;
                            let x1 = ((dx + 1) * s.w / d.w).max(x0 + 1);
                            let n = ((y1 - y0) * (x1 - x0)) as u32;
                            let mut sum = 0u32;
                            for sy in y0..y1 {
                                for sx in x0..x1 {
                                    sum += u32::from(src[s.offset + sy * s.stride + sx * ch + c]);
                                }
                            }
                            ((sum + n / 2) / n) as u8
                        }
                        Filter::Bilinear => {
                            let tap = |i: usize, slen: usize, dlen: usize| -> (usize, usize, u32) {
                                let p =
                                    ((2 * i + 1) * slen * 256) as isize / (2 * dlen) as isize - 128;
                                if p <= 0 {
                                    (0, 0, 0)
                                } else {
                                    let p = p as usize;
                                    let i0 = (p >> 8).min(slen - 1);
                                    let i1 = (i0 + 1).min(slen - 1);
                                    (i0, i1, (p & 255) as u32)
                                }
                            };
                            let (y0, y1, fy) = tap(dy, s.h, d.h);
                            let (x0, x1, fx) = tap(dx, s.w, d.w);
                            let a = u32::from(src[s.offset + y0 * s.stride + x0 * ch + c]);
                            let b = u32::from(src[s.offset + y0 * s.stride + x1 * ch + c]);
                            let c0 = u32::from(src[s.offset + y1 * s.stride + x0 * ch + c]);
                            let d0 = u32::from(src[s.offset + y1 * s.stride + x1 * ch + c]);
                            let top = a * (256 - fx) + b * fx;
                            let bottom = c0 * (256 - fx) + d0 * fx;
                            ((top * (256 - fy) + bottom * fy + 32768) >> 16) as u8
                        }
                    };
                    dst[d.offset + dy * d.stride + dx * ch + c] = v;
                }
            }
        }
    }
    dst
}

fn pattern_bytes(len: usize, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| (((i as u32).wrapping_mul(37).wrapping_add(seed * 17)) & 0xff) as u8)
        .collect()
}

fn post_scale_job(stream: &mut FrameStream, job: &ScaleJob) {
    let mut buf = [0u8; SCALER_JOB_BYTES];
    let mut w = Writer::new(&mut buf);
    job.encode(&mut w).expect("encode ScaleJob");
    let len = w.len();
    assert!(
        stream.post_job(&buf[..len]).expect("post_job"),
        "scale job ring has room"
    );
}

fn setup_item(width: u32, height: u32) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(b"S264");
    out[4..8].copy_from_slice(&width.to_le_bytes());
    out[8..12].copy_from_slice(&height.to_le_bytes());
    out[12..16].copy_from_slice(b"NV12");
    out[16..20].copy_from_slice(&1u32.to_le_bytes());
    out
}

fn build_codec_work(
    source_buf: u32,
    source_len: u32,
    picture_buf: u32,
    width: u32,
    height: u32,
    stamp: u64,
) -> Vec<u8> {
    let mut buf = vec![0u8; 512];
    let mut b = WorkBuilder::new(&mut buf).expect("work builder");
    b.reference(BufferRef {
        slot: SLOT_SOURCE,
        buffer: source_buf,
        offset: 0,
        length: source_len,
    })
    .expect("source ref");
    b.reference(BufferRef {
        slot: SLOT_PICTURE,
        buffer: picture_buf,
        offset: 0,
        length: 0,
    })
    .expect("picture ref");
    b.item(TAG_SETUP, &setup_item(width, height))
        .expect("setup item");
    b.item(TAG_STAMP, &stamp.to_le_bytes()).expect("stamp item");
    let len = b.finish();
    buf.truncate(len);
    buf
}

fn post_codec_job(stream: &mut FrameStream, job: &Job) {
    let mut buf = [0u8; CODEC_JOB_BYTES];
    let mut w = Writer::new(&mut buf);
    job.encode(&mut w).expect("encode codec Job");
    let len = w.len();
    assert!(
        stream.post_job(&buf[..len]).expect("post_job"),
        "codec job ring has room"
    );
}

fn decode_completion(bytes: &[u8]) -> Completion {
    assert!(
        bytes.len() >= COMPLETION_BYTES,
        "completion frame holds record"
    );
    let mut reader = Reader::new(&bytes[..COMPLETION_BYTES]);
    Completion::decode(&mut reader).expect("decode Completion")
}

// ---------------------------------------------------------------- tests

#[test]
fn scaler_scales_all_seven_formats_area_and_bilinear_and_refuses_r8() {
    let sim = Sim::builder().scaler().start().expect("sim");
    let client = Client::connect(sim.socket(), "scaler-test").expect("connect");
    let scaler_idx = device_index(&client, "scaler0");
    let mut scaler = client
        .open::<dyn ImageScaler>("scaler0")
        .expect("open scaler0");

    let info = scaler.info().expect("info");
    assert_eq!(info.max_width, SCALER_MAX_SIDE);
    assert_eq!(info.max_height, SCALER_MAX_SIDE);

    let count = scaler.format_count().expect("format_count");
    assert_eq!(count, 7);
    let mut listed = Vec::new();
    for i in 0..count {
        listed.push(scaler.format(i).expect("format"));
    }
    assert_eq!(listed.as_slice(), &SCALER_FORMATS);
    assert!(!listed.contains(&R8), "R8 must be intentionally absent");
    assert_eq!(scaler.format(count), Err(Status::NOT_FOUND));

    let mut name_buf = [0u8; SCALER_MAX_STREAM_NAME];
    let n = scaler.job_stream(&mut name_buf).expect("job_stream");
    assert_eq!(&name_buf[..n], b"scale");

    let mut stream = client
        .open_stream_writable(scaler_idx, "scale", Arc::new(LinuxStreams))
        .expect("open scale stream");
    assert!(!stream.buffers_are_dma_bufs());

    let cases: [(u32, u32, u32, u32); 3] = [
        (64, 48, 32, 24), // downscale
        (16, 12, 40, 30), // upscale
        (32, 16, 32, 16), // identity
    ];

    let mut identity = 1u64;
    let mut expected_jobs = 0u64;

    for (fmt_i, &fourcc) in SCALER_FORMATS.iter().enumerate() {
        for &(sw, sh, dw, dh) in &cases {
            let (in_planes, in_len) = ref_planes(fourcc, sw as usize, sh as usize);
            let (out_planes, out_len) = ref_planes(fourcc, dw as usize, dh as usize);
            let src = pattern_bytes(in_len, (fmt_i as u32) + sw + dw);
            stream.write(0, 0, &src).expect("write input");

            for &filter in &[Filter::Area, Filter::Bilinear] {
                let job = ScaleJob {
                    identity,
                    input: ImageRef {
                        buffer: 0,
                        width: sw,
                        height: sh,
                        fourcc,
                        stride: in_planes[0].stride as u32,
                    },
                    output: ImageRef {
                        buffer: 1,
                        width: dw,
                        height: dh,
                        fourcc,
                        stride: out_planes[0].stride as u32,
                    },
                    filter,
                };
                post_scale_job(&mut stream, &job);

                let frame = stream
                    .next_frame(TIMEOUT)
                    .expect("next_frame")
                    .expect("completion frame");
                assert_eq!(frame.identity(), identity);
                assert_eq!(frame.buffer(), 1);
                assert_eq!(frame.len(), out_len);

                let expected = ref_scale(
                    &src,
                    fourcc,
                    sw as usize,
                    sh as usize,
                    dw as usize,
                    dh as usize,
                    filter,
                );
                assert_eq!(
                    stream.bytes(&frame),
                    expected.as_slice(),
                    "mismatch for fourcc={fourcc:#x} {sw}x{sh}->{dw}x{dh} filter={filter:?}"
                );
                stream.release(frame).expect("release");

                identity += 1;
                expected_jobs += 1;
            }
        }
    }

    let c = scaler.counters().expect("counters");
    assert_eq!(c.jobs, expected_jobs);
    assert_eq!(c.errors, 0);

    // Refusals: unsupported R8, out-of-bounds dimensions, odd NV12 dimensions, mismatched fourcc.
    let bad_jobs = [
        // Unsupported R8 format
        ScaleJob {
            identity: 9001,
            input: ImageRef {
                buffer: 0,
                width: 16,
                height: 16,
                fourcc: R8,
                stride: 16,
            },
            output: ImageRef {
                buffer: 1,
                width: 8,
                height: 8,
                fourcc: R8,
                stride: 8,
            },
            filter: Filter::Area,
        },
        // Out-of-bounds width (> SCALER_MAX_SIDE)
        ScaleJob {
            identity: 9002,
            input: ImageRef {
                buffer: 0,
                width: SCALER_MAX_SIDE + 1,
                height: 16,
                fourcc: GREY,
                stride: SCALER_MAX_SIDE + 1,
            },
            output: ImageRef {
                buffer: 1,
                width: 16,
                height: 16,
                fourcc: GREY,
                stride: 16,
            },
            filter: Filter::Area,
        },
        // Odd 4:2:0 width
        ScaleJob {
            identity: 9003,
            input: ImageRef {
                buffer: 0,
                width: 15,
                height: 16,
                fourcc: NV12,
                stride: 15,
            },
            output: ImageRef {
                buffer: 1,
                width: 8,
                height: 8,
                fourcc: NV12,
                stride: 8,
            },
            filter: Filter::Bilinear,
        },
        // Mismatched input/output fourcc
        ScaleJob {
            identity: 9004,
            input: ImageRef {
                buffer: 0,
                width: 16,
                height: 16,
                fourcc: GREY,
                stride: 16,
            },
            output: ImageRef {
                buffer: 1,
                width: 8,
                height: 8,
                fourcc: BGRA,
                stride: 32,
            },
            filter: Filter::Area,
        },
    ];

    for (idx, job) in bad_jobs.iter().enumerate() {
        post_scale_job(&mut stream, job);
        let frame = stream
            .next_frame(TIMEOUT)
            .expect("next_frame bad")
            .expect("error completion");
        assert_eq!(frame.identity(), job.identity);
        assert_eq!(frame.buffer(), 1);
        assert_eq!(frame.len(), 0, "refused job publishes 0 bytes");
        stream.release(frame).expect("release bad");

        let counters = scaler.counters().expect("counters after bad");
        assert_eq!(counters.jobs, expected_jobs);
        assert_eq!(counters.errors, (idx + 1) as u64);
    }
}

#[test]
fn codec_block_decodes_work_writes_pattern_and_respects_per_instance_switches() {
    // Two concurrent instances in the same process prove zero shared state.
    let sim_a = Sim::builder().codec().start().expect("sim_a");
    let sim_b = Sim::builder().codec().start().expect("sim_b");

    let client_a = Client::connect(sim_a.socket(), "codec-a").expect("connect a");
    let client_b = Client::connect(sim_b.socket(), "codec-b").expect("connect b");

    let idx_a = device_index(&client_a, "codec");
    let idx_b = device_index(&client_b, "codec");

    let mut codec_a = client_a
        .open::<dyn CodecBlock>("codec")
        .expect("open codec a");
    let mut codec_b = client_b
        .open::<dyn CodecBlock>("codec")
        .expect("open codec b");

    let info = codec_a.info().expect("info a");
    assert_eq!(info.max_work_bytes, 4096);
    assert_eq!(info.max_refs, 8);
    assert_eq!(info.max_items, 32);
    assert_eq!(info.max_read_back, 0);
    assert_eq!(info.max_buffers, 8);

    let mut block_buf = [0u8; MAX_BLOCK_NAME];
    let n = codec_a.block(&mut block_buf).expect("block name");
    assert_eq!(&block_buf[..n], CODEC_BLOCK_NAME.as_bytes());

    let mut stream_buf = [0u8; CODEC_MAX_STREAM_NAME];
    let n = codec_a.job_stream(&mut stream_buf).expect("job_stream");
    assert_eq!(&stream_buf[..n], b"jobs");

    let platform = Arc::new(LinuxStreams);
    let mut stream_a = client_a
        .open_stream_writable(idx_a, "jobs", platform.clone())
        .expect("open stream a");
    let mut stream_b = client_b
        .open_stream_writable(idx_b, "jobs", platform)
        .expect("open stream b");

    // 1. Valid decode on sim_a (16x16 NV12 = 384 bytes).
    let stamp_a: u64 = 0x1122_3344_5566_7788;
    let bitstream = [0x00u8, 0x00, 0x01, 0x65, 0x88, 0x84];
    stream_a.write(0, 0, &bitstream).expect("write source a");
    let work_a = build_codec_work(0, bitstream.len() as u32, 1, 16, 16, stamp_a);
    stream_a.write(2, 0, &work_a).expect("write work a");
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 10,
            work: 2,
            work_bytes: work_a.len() as u32,
            result: 3,
        },
    );

    let frame = stream_a
        .next_frame(TIMEOUT)
        .expect("next a")
        .expect("completion a");
    assert_eq!(frame.identity(), 10);
    assert_eq!(frame.buffer(), 3);
    assert_eq!(frame.len(), DATA_OFFSET);
    let comp = decode_completion(stream_a.bytes(&frame));
    assert_eq!(
        comp,
        Completion {
            status: JobStatus::Done,
            count: 0
        }
    );
    stream_a.release(frame).expect("release a");

    let mut pic_a = vec![0u8; 16 * 16 * 3 / 2];
    stream_a.read(1, 0, &mut pic_a).expect("read picture a");
    let expected_a: Vec<u8> = (0..pic_a.len())
        .map(|i| codec_pattern(i, stamp_a))
        .collect();
    assert_eq!(pic_a, expected_a);

    assert_eq!(sim_a.codec_jobs().len(), 1);
    assert!(sim_a.codec_jobs()[0].start_code);
    assert_eq!(sim_a.codec_jobs()[0].outcome, JobStatus::Done);
    assert!(
        sim_b.codec_jobs().is_empty(),
        "sim_b must not see sim_a's jobs"
    );

    // 2. refuse_jobs(1) on sim_a refuses sim_a while sim_b still decodes cleanly.
    sim_a.codec_refuse_jobs(1);
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 11,
            work: 2,
            work_bytes: work_a.len() as u32,
            result: 3,
        },
    );
    let frame = stream_a
        .next_frame(TIMEOUT)
        .expect("next refused a")
        .expect("refused completion a");
    assert_eq!(frame.identity(), 11);
    assert_eq!(
        decode_completion(stream_a.bytes(&frame)),
        Completion {
            status: JobStatus::Refused,
            count: 0
        }
    );
    stream_a.release(frame).expect("release refused a");
    assert_eq!(codec_a.counters().expect("counters a").refused, 1);
    assert_eq!(sim_a.codec_jobs().len(), 2);
    assert_eq!(sim_a.codec_jobs()[1].outcome, JobStatus::Refused);

    // Meanwhile sim_b succeeds unaffected by sim_a's refuse_jobs.
    let stamp_b: u64 = 42_000;
    stream_b.write(0, 0, &bitstream).expect("write source b");
    let work_b = build_codec_work(0, bitstream.len() as u32, 1, 16, 16, stamp_b);
    stream_b.write(2, 0, &work_b).expect("write work b");
    post_codec_job(
        &mut stream_b,
        &Job {
            identity: 20,
            work: 2,
            work_bytes: work_b.len() as u32,
            result: 3,
        },
    );
    let frame = stream_b
        .next_frame(TIMEOUT)
        .expect("next b")
        .expect("completion b");
    assert_eq!(
        decode_completion(stream_b.bytes(&frame)),
        Completion {
            status: JobStatus::Done,
            count: 0
        }
    );
    stream_b.release(frame).expect("release b");
    let mut pic_b = vec![0u8; 16 * 16 * 3 / 2];
    stream_b.read(1, 0, &mut pic_b).expect("read picture b");
    let expected_b: Vec<u8> = (0..pic_b.len())
        .map(|i| codec_pattern(i, stamp_b))
        .collect();
    assert_eq!(pic_b, expected_b);
    assert_eq!(sim_b.codec_jobs().len(), 1);
    assert_eq!(codec_b.counters().expect("counters b").jobs, 1);

    // 3. Missing start code on sim_a -> Refused + start_code == false.
    let bad_bitstream = [0xffu8, 0x00, 0x01, 0x65];
    stream_a
        .write(0, 0, &bad_bitstream)
        .expect("write bad source");
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 12,
            work: 2,
            work_bytes: work_a.len() as u32,
            result: 3,
        },
    );
    let frame = stream_a
        .next_frame(TIMEOUT)
        .expect("next no-sc")
        .expect("completion no-sc");
    assert_eq!(
        decode_completion(stream_a.bytes(&frame)),
        Completion {
            status: JobStatus::Refused,
            count: 0
        }
    );
    stream_a.release(frame).expect("release no-sc");
    let jobs_a = sim_a.codec_jobs();
    assert_eq!(jobs_a.len(), 3);
    assert!(!jobs_a[2].start_code);
    assert_eq!(jobs_a[2].outcome, JobStatus::Refused);
    assert_eq!(codec_a.counters().expect("counters a2").refused, 2);

    // Restore valid start code on sim_a.
    stream_a.write(0, 0, &bitstream).expect("restore source a");

    // 4. Per-instance await_jobs + stale_refresh:
    //    - On sim_b (stale_refresh = false, await_jobs = 1): reusing job 1's result buffer (3)
    //      as job 2's picture slot inside the same `serve` succeeds because buffers are refreshed
    //      before each job.
    sim_b.codec_await_jobs(1);
    post_codec_job(
        &mut stream_b,
        &Job {
            identity: 21,
            work: 2,
            work_bytes: work_b.len() as u32,
            result: 3,
        },
    );
    let f1 = stream_b
        .next_frame(TIMEOUT)
        .expect("b await f1")
        .expect("b f1");
    assert_eq!(
        decode_completion(stream_b.bytes(&f1)).status,
        JobStatus::Done
    );
    stream_b.release(f1).expect("release b f1");

    let work_b2 = build_codec_work(0, bitstream.len() as u32, 3, 16, 16, stamp_b + 1);
    stream_b.write(4, 0, &work_b2).expect("write work b2");
    post_codec_job(
        &mut stream_b,
        &Job {
            identity: 22,
            work: 4,
            work_bytes: work_b2.len() as u32,
            result: 5,
        },
    );
    let f2 = stream_b
        .next_frame(TIMEOUT)
        .expect("b await f2")
        .expect("b f2");
    assert_eq!(
        decode_completion(stream_b.bytes(&f2)).status,
        JobStatus::Done,
        "normal refresh reclaims buffer 3 within the same serve"
    );
    stream_b.release(f2).expect("release b f2");

    //    - On sim_a (stale_refresh = true, await_jobs = 1): reusing job 1's result buffer (3)
    //      as job 2's picture slot inside the same `serve` is REFUSED because stale_refresh skips
    //      reclaiming buffer 3 between jobs in the same serve!
    sim_a.codec_set_stale_refresh(true);
    sim_a.codec_await_jobs(1);
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 13,
            work: 2,
            work_bytes: work_a.len() as u32,
            result: 3,
        },
    );
    let f1 = stream_a
        .next_frame(TIMEOUT)
        .expect("a stale f1")
        .expect("a f1");
    assert_eq!(
        decode_completion(stream_a.bytes(&f1)).status,
        JobStatus::Done
    );
    stream_a.release(f1).expect("release a f1");

    let work_a2 = build_codec_work(0, bitstream.len() as u32, 3, 16, 16, stamp_a + 1);
    stream_a.write(4, 0, &work_a2).expect("write work a2");
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 14,
            work: 4,
            work_bytes: work_a2.len() as u32,
            result: 5,
        },
    );
    let f2 = stream_a
        .next_frame(TIMEOUT)
        .expect("a stale f2")
        .expect("a f2");
    assert_eq!(
        decode_completion(stream_a.bytes(&f2)).status,
        JobStatus::Refused,
        "stale_refresh misses buffer 3 returned during the same serve"
    );
    stream_a.release(f2).expect("release a f2");

    // Turning stale_refresh back off lets the next tick reclaim buffer 3 and succeed.
    sim_a.codec_set_stale_refresh(false);
    post_codec_job(
        &mut stream_a,
        &Job {
            identity: 15,
            work: 4,
            work_bytes: work_a2.len() as u32,
            result: 5,
        },
    );
    let f3 = stream_a
        .next_frame(TIMEOUT)
        .expect("a recovered f3")
        .expect("a f3");
    assert_eq!(
        decode_completion(stream_a.bytes(&f3)).status,
        JobStatus::Done
    );
    stream_a.release(f3).expect("release a f3");

    // clear_codec_jobs affects only its own instance.
    sim_a.clear_codec_jobs();
    assert!(sim_a.codec_jobs().is_empty());
    assert_eq!(sim_b.codec_jobs().len(), 3);
}

#[test]
fn codec_and_scaler_work_on_dma_heap_when_available() {
    if SimBuffers::dma_heap().is_none() {
        return;
    }

    let sim = Sim::builder()
        .memory(Memory::DmaHeap)
        .scaler()
        .codec()
        .start()
        .expect("dma-heap sim");
    let client = Client::connect(sim.socket(), "dma-test").expect("connect");

    let scaler_idx = device_index(&client, "scaler0");
    let codec_idx = device_index(&client, "codec");
    let platform = Arc::new(LinuxStreams);

    // Scaler on real dma-bufs.
    let mut scale_stream = client
        .open_stream_writable(scaler_idx, "scale", platform.clone())
        .expect("open dma scale stream");
    assert!(scale_stream.buffers_are_dma_bufs());

    let (in_planes, in_len) = ref_planes(NV12, 32, 24);
    let (out_planes, out_len) = ref_planes(NV12, 16, 12);
    let src = pattern_bytes(in_len, 7);
    scale_stream.write(0, 0, &src).expect("write dma scale src");
    post_scale_job(
        &mut scale_stream,
        &ScaleJob {
            identity: 77,
            input: ImageRef {
                buffer: 0,
                width: 32,
                height: 24,
                fourcc: NV12,
                stride: in_planes[0].stride as u32,
            },
            output: ImageRef {
                buffer: 1,
                width: 16,
                height: 12,
                fourcc: NV12,
                stride: out_planes[0].stride as u32,
            },
            filter: Filter::Area,
        },
    );
    let frame = scale_stream
        .next_frame(TIMEOUT)
        .expect("dma scale next")
        .expect("dma scale completion");
    assert_eq!(frame.identity(), 77);
    assert_eq!(frame.len(), out_len);
    assert_eq!(
        scale_stream.bytes(&frame),
        ref_scale(&src, NV12, 32, 24, 16, 12, Filter::Area).as_slice()
    );
    scale_stream.release(frame).expect("release dma scale");

    // Codec on real dma-bufs.
    let mut codec_stream = client
        .open_stream_writable(codec_idx, "jobs", platform)
        .expect("open dma codec stream");
    assert!(codec_stream.buffers_are_dma_bufs());

    let stamp: u64 = 99_000;
    let bitstream = [0x00u8, 0x00, 0x01, 0x65, 0xaa];
    codec_stream
        .write(0, 0, &bitstream)
        .expect("write dma source");
    let work = build_codec_work(0, bitstream.len() as u32, 1, 32, 16, stamp);
    codec_stream.write(2, 0, &work).expect("write dma work");
    post_codec_job(
        &mut codec_stream,
        &Job {
            identity: 88,
            work: 2,
            work_bytes: work.len() as u32,
            result: 3,
        },
    );
    let frame = codec_stream
        .next_frame(TIMEOUT)
        .expect("dma codec next")
        .expect("dma codec completion");
    assert_eq!(frame.identity(), 88);
    assert_eq!(
        decode_completion(codec_stream.bytes(&frame)),
        Completion {
            status: JobStatus::Done,
            count: 0
        }
    );
    codec_stream.release(frame).expect("release dma codec");

    let mut pic = vec![0u8; 32 * 16 * 3 / 2];
    codec_stream.read(1, 0, &mut pic).expect("read dma picture");
    let expected: Vec<u8> = (0..pic.len()).map(|i| codec_pattern(i, stamp)).collect();
    assert_eq!(pic, expected);
    assert_eq!(sim.codec_jobs().len(), 1);
    assert_eq!(sim.codec_jobs()[0].outcome, JobStatus::Done);
}
