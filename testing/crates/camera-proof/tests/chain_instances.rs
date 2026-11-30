//! Two instances of the simulated chain with their PiSP blocks, in one process, each passing the
//! chain proof at the same time. Each instance's front end and back end are its own
//! (`SimBuilder::pisp`): its own clock, its own exclusion of the raw stream and the front end, its
//! own jobs. A shared block would mix the two proofs' jobs and frames, or refuse one front end's
//! start while the other's runs.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use lemnos_camera_sim::{Memory, Pace, Sim, scene};

const FRAMES: &str = "30";

fn scratch() -> PathBuf {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn proof(sim: &Sim, dir: &Path, reference: &Path, name: &str) -> (Child, PathBuf) {
    let clock = dir.join(format!("{name}.clock"));
    sim.install_clock_file(&clock).unwrap();
    let out = dir.join(format!("{name}.stdout"));
    let child = Command::new(env!("CARGO_BIN_EXE_lemnos-chain-proof"))
        .args([
            "--socket",
            sim.socket().to_str().unwrap(),
            "--sensor",
            "cam0-sensor",
        ])
        .args(["--frames", FRAMES, "--frame-length", "3664", "--fps", "30"])
        .args(["--pattern", "1", "--reference"])
        .arg(reference)
        .arg("--clock-file")
        .arg(&clock)
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(dir.join(format!("{name}.stderr"))).unwrap())
        .spawn()
        .unwrap();
    (child, out)
}

fn finish(mut child: Child, out: &Path, dir: &Path, name: &str) -> String {
    let until = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            // Our own child, stopped at the deadline.
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name}: the chain proof did not finish");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = std::fs::read_to_string(out).unwrap_or_default();
    let errors = std::fs::read_to_string(dir.join(format!("{name}.stderr"))).unwrap_or_default();
    assert!(
        status.success(),
        "{name}: the chain proof failed:\n{text}\nstderr:\n{errors}"
    );
    text
}

#[test]
fn two_instances_with_their_own_pisp_blocks_each_pass_the_chain_proof_at_once() {
    let start = || {
        Sim::builder()
            .pace(Pace::Demand)
            .memory(Memory::Memfd)
            .pisp()
            .start()
            .unwrap()
    };
    let (a, b) = (start(), start());
    let dir = scratch();
    let _remove = RemoveOnDrop(dir.clone());
    let reference = dir.join("reference.raw10");
    std::fs::write(&reference, scene::reference_raw10()).unwrap();
    let (child_a, out_a) = proof(&a, &dir, &reference, "a");
    let (child_b, out_b) = proof(&b, &dir, &reference, "b");
    for (name, text) in [
        ("a", finish(child_a, &out_a, &dir, "a")),
        ("b", finish(child_b, &out_b, &dir, "b")),
    ] {
        for line in [
            "chain proof: pass".to_string(),
            "dropped 0, errors 0".to_string(),
            "stage front end: cam0-fe (pisp-fe) Running Ok".to_string(),
            "stage back end: cam0-isp (pisp-be) Running Ok".to_string(),
            "placeholder frames: front end 0, back end 0".to_string(),
        ] {
            assert!(text.contains(&line), "{name}: missing {line:?} in:\n{text}");
        }
    }
}

/// Two synthetic cameras on one board, each through its own front end, at once: `cam0` through its
/// front end and the back end (the chain proof), `cam1` through its own front end (the front-end
/// proof). A front end of one camera taking the other's frames, jobs or exclusion fails one of them.
#[test]
fn two_synthetic_cameras_on_one_board_each_run_through_their_own_front_end_at_once() {
    use lemnos_camera_sim::synth::SynthSensor;
    let sim = Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::Memfd)
        .pisp()
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
        .unwrap();
    let dir = scratch();
    let _remove = RemoveOnDrop(dir.clone());
    let clock = dir.join("sim.clock");
    sim.install_clock_file(&clock).unwrap();
    let socket = sim.socket().to_str().unwrap().to_string();
    let spawn = |program: &str, args: &[&str], name: &str| {
        let out = dir.join(format!("{name}.stdout"));
        let child = Command::new(program)
            .args(args)
            .stdout(std::fs::File::create(&out).unwrap())
            .stderr(std::fs::File::create(dir.join(format!("{name}.stderr"))).unwrap())
            .spawn()
            .unwrap();
        (child, out)
    };
    let clock_arg = clock.to_str().unwrap();
    let (chain, chain_out) = spawn(
        env!("CARGO_BIN_EXE_lemnos-chain-proof"),
        &[
            "--socket",
            &socket,
            "--sensor",
            "cam0-sensor",
            "--frames",
            FRAMES,
            "--frame-length",
            "1832",
            "--fps",
            "60",
            "--clock-file",
            clock_arg,
            "--allow-skip",
            "reference",
        ],
        "cam0",
    );
    let (front, front_out) = spawn(
        env!("CARGO_BIN_EXE_lemnos-fe-proof"),
        &[
            "--socket",
            &socket,
            "--sensor",
            "cam1-sensor",
            "--fe",
            "cam1-fe",
            "--frames",
            FRAMES,
            "--frame-length",
            "1832",
        ],
        "cam1",
    );
    let chain_text = finish(chain, &chain_out, &dir, "cam0");
    for line in [
        "chain proof: pass",
        "chain: cam0-sensor -> cam0-receiver -> cam0-fe -> cam0-isp",
        "stage front end: cam0-fe (pisp-fe) Running Ok",
        "stage back end: cam0-isp (pisp-be) Running Ok",
    ] {
        assert!(
            chain_text.contains(line),
            "cam0: missing {line:?} in:\n{chain_text}"
        );
    }
    let front_text = finish(front, &front_out, &dir, "cam1");
    assert!(
        front_text.contains(&format!("{FRAMES} frames in")),
        "cam1: no frames through cam1-fe:\n{front_text}"
    );
    // Each camera counted its own frames.
    assert!(sim.synth_frame("cam0", 0).is_some() || sim.synth_writes("cam0") > Some(0));
}

/// A back end that more front ends link than a lend reads (4) is refused at bind, and the refusal
/// names the cause and every device: no front end is silently left out.
#[test]
fn a_back_end_five_front_ends_link_is_refused_at_bind_with_the_cause() {
    use lemnos_camera_sim::synth::SynthSensor;
    let mut builder = Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::Memfd)
        .pisp()
        .shared_back_end();
    for _ in 0..5 {
        builder = builder.synth(SynthSensor::default());
    }
    let sim = builder.start().unwrap();
    let client = lemnos_client::Client::connect(sim.socket(), "shared-be").unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let reason = loop {
        let list = client.list().unwrap();
        let isp = list.iter().find(|d| d.name == "cam0-isp").unwrap();
        if !isp.reason.is_empty() {
            break isp.reason.clone();
        }
        assert!(Instant::now() < until, "cam0-isp gave no reason: {isp:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        reason.contains(
            "lend \"output0\": 5 devices link to cam0-isp (cam0-fe, cam1-fe, cam2-fe, cam3-fe, cam4-fe); a lend reads at most 4"
        ),
        "{reason}"
    );
    // The camera side waits on it, and says which device it waits on.
    let list = client.list().unwrap();
    let fe = list.iter().find(|d| d.name == "cam1-fe").unwrap();
    assert!(
        fe.reason.contains("device cam0-isp is not running"),
        "{}",
        fe.reason
    );
}
