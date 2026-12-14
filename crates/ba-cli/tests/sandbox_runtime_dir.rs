//! In a sandbox the default runtime folder (~/.baku) may be read-only, or a deep BAKU_RUNTIME_DIR may
//! make a session's socket path too long for the platform. Both errors give the one hint that gets
//! out (BAKU_RUNTIME_DIR, ba_protocol::platform::RUNTIME_DIR_HINT) with their usual code; with a
//! short writable BAKU_RUNTIME_DIR the session starts.

#![cfg(unix)]

use ba_protocol::platform::RUNTIME_DIR_HINT;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A temp folder of its own; Drop stops every daemon started in `runtime` and removes it.
struct Scratch {
    dir: PathBuf,
    runtime: Option<PathBuf>,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = ba_test_support::test_root().join(format!("ba-sbx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, runtime: None }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(runtime) = &self.runtime {
            let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
                .args(["daemon", "stop", "--all", "--kill"])
                .env("BAKU_RUNTIME_DIR", runtime)
                .output();
        }
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.dir)
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `ba --session w-sbx session.ping` with `runtime` as BAKU_RUNTIME_DIR: its JSON reply or error.
fn ping(runtime: &Path, config: &Path) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(["--session", "w-sbx", "session.ping"])
        .env("BAKU_RUNTIME_DIR", runtime)
        .env("BAKU_GPU", "0")
        .env("BAKU_CONFIG", config)
        .output()
        .expect("run ba");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .unwrap_or_else(|| panic!("no JSON from ba: {text}"))
}

fn assert_runtime_hint(reply: &Value) {
    let error = &reply["error"];
    assert_eq!(error["code"], "CONNECTION_ERROR", "{reply}");
    assert_eq!(error["fix_hint"], RUNTIME_DIR_HINT, "{reply}");
}

#[test]
fn an_unwritable_runtime_dir_names_the_way_out() {
    let s = Scratch::new("ro");
    let read_only = s.dir.join("home");
    std::fs::create_dir_all(&read_only).unwrap();
    assert!(
        Command::new("chmod")
            .arg("555")
            .arg(&read_only)
            .status()
            .unwrap()
            .success()
    );
    if std::fs::write(read_only.join("probe"), b"").is_ok() {
        eprintln!("skipped: this user can write a 0555 folder (root)");
        return;
    }
    let reply = ping(&read_only.join(".baku"), &s.dir.join("config.json"));
    assert_runtime_hint(&reply);
}

#[test]
fn a_runtime_dir_too_deep_for_a_socket_names_the_way_out() {
    let s = Scratch::new("deep");
    let deep = s
        .dir
        .join("d".repeat(40))
        .join("e".repeat(40))
        .join("f".repeat(40));
    let reply = ping(&deep, &s.dir.join("config.json"));
    assert_runtime_hint(&reply);
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("socket path"),
        "{reply}"
    );
}

#[test]
fn a_short_writable_runtime_dir_works() {
    let mut s = Scratch::new("ok");
    let runtime = s.dir.join("rt");
    s.runtime = Some(runtime.clone());
    let reply = ping(&runtime, &s.dir.join("config.json"));
    assert_eq!(reply["pong"], true, "{reply}");
}
