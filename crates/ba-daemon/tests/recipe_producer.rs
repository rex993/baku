//! A task recipe fingerprints a GPU-policy session without its GPU renderer.
//!
//! Round-3 review of #163: \`session.info {producer: true}\` reserved a GPU renderer to read its
//! identity, starting one when none was warm. With the residency pool full that renderer waited
//! for a slot (PARK_WAIT, 120 s) on the producer's actor thread and then failed the fingerprint
//! with SESSION_CAPACITY; with an idle holder it would have evicted another document's warm
//! worker. This test holds the only residency slot itself, busy, and fingerprints a GPU-policy
//! daemon: the fingerprint must come back, no renderer may start, and nobody may be asked to
//! give up the slot. It fails on 93ff7c73 with SESSION_CAPACITY after the slot wait.
//! CPU only: the author never opens the GPU and no renderer runs.

mod common;
use ba_supervisor::SessionClient;
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Failure detection only (longer than the slot wait the pre-fix code spends), never a timing
/// check.
const HUNG: Duration = Duration::from_secs(300);

struct Daemon {
    child: Child,
    client: SessionClient,
    log: std::path::PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Daemon {
    fn start(root: &Path, config: &Path) -> Self {
        // common::root is short enough for a socket path.
        let socket = root.join("d.sock");
        let log = root.join("daemon.log");
        let file = std::fs::File::create(&log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba-daemon"));
        command
            .env("BAKU_RUNTIME_DIR", root.join("rt"))
            .env("BAKU_TOKEN", "t")
            .env_remove("BAKU_GPU")
            .args([
                "--session",
                "producer",
                "--gpu",
                "--idle-shutdown",
                "0",
                "--config",
            ])
            .arg(config)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file);
        let mut daemon = Daemon {
            child: command.spawn().expect("start ba-daemon"),
            client: SessionClient::new(socket, "t"),
            log,
        };
        let started = Instant::now();
        while daemon.client.ping().is_err() {
            if let Ok(Some(status)) = daemon.child.try_wait() {
                panic!("ba-daemon exited during boot ({status}): {}", daemon.log());
            }
            assert!(
                started.elapsed() < HUNG,
                "ba-daemon never answered: {}",
                daemon.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// \`cmd\`'s reply, waited for on a helper thread so a hung daemon fails the test.
    fn call(&self, cmd: &str, params: Value) -> Value {
        let (client, command) = (self.client.clone(), cmd.to_string());
        let (reply, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = reply.send(client.call(&command, params));
        });
        answer
            .recv_timeout(HUNG)
            .unwrap_or_else(|_| panic!("{cmd} did not answer: {}", self.log()))
            .unwrap_or_else(|e| panic!("{cmd}: {e}; log: {}", self.log()))
    }
}

#[test]
fn a_full_gpu_pool_fingerprints_without_a_renderer() {
    let root = common::root("rcp");
    let prefix = root.join("slot");
    let config = root.join("config.json");
    std::fs::write(
        &config,
        json!({"gpu": true, "gpu_slots": 1, "max_gpu_sessions": 1,
               "gpu_slot_prefix": prefix.display().to_string(), "idle_shutdown_secs": 0})
        .to_string(),
    )
    .unwrap();
    // The machine's only residency slot, held by a busy worker that is never asked to park.
    let held = ba_supervisor::Permit::acquire_with_prefix(1, &prefix).expect("the only slot");

    let daemon = Daemon::start(&root, &config);
    let info = daemon.call("session.info", json!({"producer": true}));
    let producer = &info["producer"];
    for part in ["content", "gpu", "fence"] {
        assert!(producer[part].is_string(), "producer.{part}: {info}");
    }
    assert!(
        info["gpu"]["worker_pid"].is_null(),
        "fingerprinting started a renderer: {info}"
    );
    assert!(
        !held.requested(),
        "fingerprinting asked a worker to give up its slot"
    );

    daemon.call("session.shutdown", json!({}));
    drop(daemon);
    drop(held);
    let _ = std::fs::remove_dir_all(&root);
}

/// One residency slot's published state (the holder's epoch, pid, idle stamp and whether it
/// may be asked to park), as written by the renderer that holds it.
#[cfg(target_os = "linux")]
fn slot_state(prefix: &Path) -> Option<Value> {
    let path = ba_supervisor::residency::residency_dir(prefix).join("slot-1.state");
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The processes whose parent is \`pid\`.
#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(child) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        if status
            .lines()
            .any(|line| line.split_whitespace().collect::<Vec<_>>() == ["PPid:", &pid.to_string()])
        {
            out.push(child);
        }
    }
    out.sort();
    out
}

#[cfg(target_os = "linux")]
fn non_empty(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// A GPU-policy session renders once through its real renderer; the recipe fingerprint then
/// names that renderer completely (GPU and its driver version string, Cycles devices, NVIDIA
/// driver and CUDA versions, mapped compute runtimes), the same on every call, without a
/// reservation: the renderer's residency signal, its pid and the daemon's children are as they
/// were. Before the render the class says nothing has rendered on a GPU yet.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the GPU"]
fn a_rendered_gpu_session_fingerprints_its_renderer_without_a_reservation() {
    let root = common::root("rcpg");
    let prefix = root.join("slot");
    let config = root.join("config.json");
    std::fs::write(
        &config,
        json!({"gpu": true, "gpu_slots": 1, "gpu_min_free_mib": 0, "max_gpu_sessions": 1,
               "gpu_slot_prefix": prefix.display().to_string(), "idle_shutdown_secs": 0})
        .to_string(),
    )
    .unwrap();
    let daemon = Daemon::start(&root, &config);
    let producer = |daemon: &Daemon| daemon.call("session.info", json!({"producer": true}));

    let before = producer(&daemon);
    assert_eq!(
        before["producer"]["renderer"], "gpu session, nothing rendered on a GPU yet",
        "{before}"
    );
    assert!(before["gpu"]["worker_pid"].is_null(), "{before}");

    daemon.call(
        "script.run",
        json!({"code": "const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
await bpy.ops.mesh.primitive_cube_add({size: 2});
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [4, -4, 3];
cam.rotation_euler = [1.1, 0, 0.785];
sc.camera = cam;
sc.collection.objects.link(D.objects.new('Key', D.lights.new('Key', 'SUN')));"}),
    );
    let frame = root.join("frame.png");
    daemon.call(
        "render.frame",
        json!({"engine": "BLENDER_EEVEE", "width": 32, "height": 18, "path": frame}),
    );
    assert!(frame.is_file());

    // Once the renderer has advertised itself idle, its residency signal stays as it is unless
    // something reserves it.
    let started = Instant::now();
    let state = loop {
        if let Some(state) = slot_state(&prefix).filter(|s| s["eligible"] == true) {
            break state;
        }
        assert!(
            started.elapsed() < HUNG,
            "the renderer never went idle: {}",
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let author = before["pid"].as_u64().unwrap() as u32;
    let processes = children(author);

    let first = producer(&daemon);
    let renderer = &first["producer"]["renderer"];
    eprintln!(
        "renderer identity:\n{}",
        serde_json::to_string_pretty(renderer).unwrap()
    );
    let worker = first["gpu"]["worker_pid"].as_u64().expect("a renderer ran") as u32;
    assert_eq!(state["pid"], json!(worker), "the renderer holds the slot");
    let gpu = renderer["gpu"].as_array().expect("GPU identity");
    assert!(gpu.len() == 4 && gpu.iter().all(non_empty), "{renderer}");
    let cycles = &renderer["cycles"];
    assert!(non_empty(&cycles["compute_device_type"]), "{renderer}");
    assert_ne!(cycles["compute_device_type"], "NONE", "{renderer}");
    let devices = cycles["devices"].as_array().expect("Cycles devices");
    assert!(
        !devices.is_empty() && devices.iter().all(non_empty),
        "{renderer}"
    );
    let driver = &renderer["driver"];
    if Path::new("/proc/driver/nvidia/version").exists() {
        let nvidia = &driver["nvidia"];
        assert!(non_empty(&nvidia["module"]), "{renderer}");
        assert!(non_empty(&nvidia["driver"]), "{renderer}");
        assert!(nvidia["cuda"].as_i64().is_some_and(|v| v > 0), "{renderer}");
    }
    let runtimes = driver["runtimes"].as_array().expect("mapped runtimes");
    assert!(
        !runtimes.is_empty(),
        "no compute runtime mapped: {renderer}"
    );

    let second = producer(&daemon);
    assert_eq!(second["producer"]["gpu"], first["producer"]["gpu"]);
    assert_eq!(second["producer"], first["producer"]);
    assert_eq!(second["gpu"]["worker_pid"], json!(worker));
    assert_eq!(
        slot_state(&prefix).as_ref(),
        Some(&state),
        "fingerprinting reserved the renderer"
    );
    assert_eq!(
        children(author),
        processes,
        "fingerprinting started a process"
    );

    daemon.call("session.shutdown", json!({}));
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}
