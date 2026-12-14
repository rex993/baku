//! Real supervised CPU authors exercise the shim's cache setup without a renderer or device.

use ba_protocol::BaConfig;
use ba_supervisor::{DaemonLauncher, SessionManager};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

mod common;

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Author(SessionManager);
impl Drop for Author {
    fn drop(&mut self) {
        let _ = self.0.stop("shot");
    }
}

fn start(runtime: &Path, file_root: &Path, override_root: Option<&str>, disabled: bool) -> Author {
    fs::create_dir_all(runtime).unwrap();
    let file = runtime.join("config.json");
    fs::write(
        &file,
        json!({"gpu":false,"cache_dir":file_root}).to_string(),
    )
    .unwrap();
    let mut config = BaConfig::load_file(&file).unwrap();
    config
        .apply_env_overrides_with(|name| match name {
            "BAKU_CACHE_DIR" => override_root.map(String::from),
            // One byte forces a visible trim; only the supervisor sees this override.
            "BAKU_SHADER_CACHE_SIZE" => Some(if disabled { "0" } else { "1" }.into()),
            _ => None,
        })
        .unwrap();
    let mut manager = SessionManager::try_new(Some(runtime.to_owned()), config).unwrap();
    manager.set_init_gpu(false);
    let launcher = DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
        .env("BAKU_CONFIG", file)
        .env("OPTIX_CACHE_PATH", runtime.join("launcher-optix"))
        .env("CUDA_CACHE_PATH", runtime.join("launcher-cuda"))
        .env("__GL_SHADER_DISK_CACHE_PATH", runtime.join("launcher-gl"))
        .env("MESA_SHADER_CACHE_DIR", runtime.join("launcher-mesa"))
        .env("XDG_CACHE_HOME", runtime.join("unrelated"));
    manager.set_daemon_launcher(launcher);
    let author = Author(manager);
    author.0.start("shot").unwrap();
    author
}

/// /proc exposes the environment at exec, not later setenv calls in main.
#[cfg(target_os = "linux")]
#[test]
fn a_launcher_cannot_divert_the_author_or_its_driver_caches() {
    let root = Root(common::root("cache-launcher"));
    let shared = root.0.join("arm cache");
    let runtime = root.0.join("rt");
    let author = start(&runtime, &shared, None, false);
    let pid = author.0.liveness("shot").unwrap().pid().unwrap();
    let env = fs::read(format!("/proc/{pid}/environ")).unwrap();
    for (name, bucket) in [
        ("OPTIX_CACHE_PATH", "optix"),
        ("CUDA_CACHE_PATH", "cuda"),
        ("__GL_SHADER_DISK_CACHE_PATH", "nvidia"),
        ("MESA_SHADER_CACHE_DIR", "mesa"),
    ] {
        let path = shared.join(bucket);
        let expected = format!("{name}={}", path.display());
        assert!(
            env.split(|b| *b == 0).any(|kv| kv == expected.as_bytes()),
            "{expected}"
        );
        assert!(path.is_dir(), "{}", path.display());
    }
    let log = fs::read_to_string(runtime.join("logs/shot.log")).unwrap();
    assert_eq!(
        log.matches("overriding launcher cache paths").count(),
        1,
        "{log}"
    );
    let info = author.0.call_simple("shot", "session.info").unwrap();
    assert!(info["gpu"].get("cache_fallback").is_none());
}

#[test]
fn separate_runtimes_share_only_the_selected_cache() {
    let root = Root(common::root("cache"));
    let shared = root.0.join("arm cache");
    let other = root.0.join("other");
    let first = start(&root.0.join("a"), &shared, None, false);
    // ba_init (including a CPU author's) creates these below its actual XDG_CACHE_HOME.
    assert!(shared.join("optix").is_dir());
    assert!(shared.join("cuda").is_dir());
    assert!(shared.join(".trim.lock").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let kernels = shared.join("cycles/kernels");
    fs::create_dir_all(&kernels).unwrap();
    fs::write(kernels.join("marker"), b"kept").unwrap();
    let old = shared.join("blender/vk-spirv-cache/old.spv");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, b"trim").unwrap();
    // Same session name in another runtime, reaching this arm by env over a different file.
    let second = start(&root.0.join("b"), &other, shared.to_str(), false);
    assert!(
        !old.exists(),
        "the second daemon did not trim the shared root"
    );
    assert_ne!(
        first.0.liveness("shot").unwrap().pid(),
        second.0.liveness("shot").unwrap().pid()
    );
    for author in [&first, &second] {
        let cfg = author.0.call_simple("shot", "config.get").unwrap();
        assert_eq!(cfg["config"]["cache_dir"], json!(shared));
        assert_eq!(cfg["config"]["shader_cache_size"], 1);
        assert!(!author.0.runtime_root.join("shader-cache").exists());
        assert!(!author.0.runtime_root.join("unrelated").exists());
    }
    drop(first);
    let stats = second.0.shader_cache().stats().unwrap();
    assert!(
        stats
            .buckets
            .iter()
            .any(|bucket| bucket.name == "cycles/kernels" && bucket.bytes == 4)
    );
    drop(second);
    assert!(!other.exists());

    // Empty env clears a file opt-in; an unrelated runtime gets its own cold cache.
    let isolated = start(&root.0.join("c"), &shared, Some(""), false);
    let local = isolated.0.runtime_root.join("shader-cache");
    assert!(local.join("optix").is_dir());
    assert!(!local.join("cycles/kernels/marker").exists());
    assert_eq!(fs::read(kernels.join("marker")).unwrap(), b"kept");
}

#[test]
fn a_broken_bucket_is_bypassed_without_disabling_editing() {
    let root = Root(common::root("cache-bypass"));
    let shared = root.0.join("arm");
    let runtime = root.0.join("rt");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("optix"), b"not a directory").unwrap();
    let author = start(&runtime, &shared, None, false);
    let pid = author.0.liveness("shot").unwrap().pid().unwrap();
    let scratch = runtime.join("scratch").join(format!("shot-{pid}"));
    assert!(scratch.join("shader-cache/optix").is_dir());
    let info = author.0.call_simple("shot", "session.info").unwrap();
    let fallback = &info["gpu"]["cache_fallback"];
    assert_eq!(
        fallback["root"],
        json!(scratch.join("shader-cache")),
        "{info}"
    );
    assert!(
        fallback["reason"].as_str().unwrap().contains("optix"),
        "{fallback}"
    );
    assert!(scratch.join("shader-cache/nvidia").is_dir());
    drop(author);
    assert!(!scratch.exists());
    assert!(!shared.join("cuda").exists());
    assert_eq!(fs::read(shared.join("optix")).unwrap(), b"not a directory");
}

#[test]
fn zero_budget_never_opens_or_trims_the_shared_cache() {
    let root = Root(common::root("cache-off"));
    let shared = root.0.join("arm");
    let runtime = root.0.join("rt");
    let author = start(&runtime, &shared, None, true);
    let cfg = author.0.call_simple("shot", "config.get").unwrap();
    assert_eq!(cfg["config"]["shader_cache_size"], 0);
    let info = author.0.call_simple("shot", "session.info").unwrap();
    assert!(info["gpu"].get("cache_fallback").is_none());
    assert!(!shared.exists());
    let pid = author.0.liveness("shot").unwrap().pid().unwrap();
    let scratch = runtime.join("scratch").join(format!("shot-{pid}"));
    assert!(scratch.join("shader-cache/optix").is_dir());
    drop(author);
    assert!(!scratch.exists());
    assert!(!shared.exists());
}

#[cfg(unix)]
#[test]
fn an_unusable_scratch_cache_does_not_block_editing() {
    let root = Root(common::root("cache-unavailable"));
    let shared = root.0.join("arm");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("optix"), b"blocked").unwrap();
    for size in [0, 4096] {
        let runtime = root.0.join(size.to_string());
        let cfg = BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cache_dir: Some(shared.clone()),
            shader_cache_size: size,
            ..BaConfig::default()
        };
        let mut manager = SessionManager::try_new(Some(runtime.clone()), cfg).unwrap();
        manager.set_init_gpu(false);
        // exec preserves the PID. Make the optional cache unusable without
        // filling a filesystem or disabling the session's actual scratch.
        manager.set_daemon_launcher(
            DaemonLauncher::new("/bin/sh")
                .arg("-ec")
                .arg(
                    r#"d="$BAKU_RUNTIME_DIR/scratch/$BAKU_SESSION-$$"
                    mkdir -p "$d"; : > "$d/shader-cache"; exec "$@""#,
                )
                .arg("cache-test")
                .arg(env!("CARGO_BIN_EXE_ba-daemon")),
        );
        let author = Author(manager);
        author.0.start("shot").unwrap();
        author.0.call_simple("shot", "session.reset").unwrap();
        let info = author.0.call_simple("shot", "session.info").unwrap();
        let fallback = &info["gpu"]["cache_fallback"];
        let reason = fallback["reason"].as_str().unwrap();
        assert!(
            reason.contains("disabled") && reason.contains("shader-cache"),
            "{reason}"
        );
        if size > 0 {
            assert!(reason.contains("optix"), "retain both causes: {reason}");
        }
        assert!(Path::new(fallback["root"].as_str().unwrap()).starts_with(runtime.join("scratch")));
    }
}
