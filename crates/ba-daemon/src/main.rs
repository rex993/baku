//! `ba-daemon` command line (RS-15).
//!
//! Spawned by `ba-supervisor` / `ba daemon start`. Prints `READY <socket>` once
//! bound. GPU: `--gpu` / `--no-gpu`, else BAKU_GPU, else config gpu (default
//! auto: on when this machine has a usable GPU device). The GPU module itself initialises
//! lazily, so an idle daemon holds no VRAM.

use ba_daemon::ServerOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn usage() {
    println!(
        "ba-daemon {}\n\
         \n\
         Usage: ba-daemon [OPTIONS]\n\
         \n\
         Options:\n\
           --socket PATH            Local socket to listen on (default: <runtime folder>/sockets/<session>.sock)\n\
           --session NAME           Session id reported by session.info (default 'default')\n\
           --token TOKEN            Required request token (or BAKU_TOKEN)\n\
           --gpu | --init-gpu       Use Blender's GPU backend (Vulkan, Metal or OpenGL) and Cycles GPU devices.\n\
                                    Default: BAKU_GPU, else config gpu (auto = when a usable GPU\n\
                                    device exists). Editors stay GPU-free; render workers start on demand.\n\
           --no-gpu                 Force GPU-free mode\n\
           --idle-shutdown SECS     Exit after SECS idle with no clients/jobs (0 disables)\n\
           --no-idle                Disable idle shutdown\n\
           --config PATH            Config file to load/persist (default: the platform config folder)\n\
           --park-on-idle           Checkpoint eligible scenes at idle timeout even in CPU-only mode\n\
           --max-jobs N             Finished jobs kept for job.list (default 256)\n\
           --log-level LEVEL        trace|debug|info|warn|error\n\
           -h, --help               Show this help\n",
        env!("BA_BUILD_VERSION")
    );
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--render-worker")) {
        if let Err(e) = ba_daemon::renderer::serve() {
            eprintln!("render worker: {e}");
            std::process::exit(1);
        }
        return;
    }
    ba_supervisor::boot::enter(ba_supervisor::boot::Stage::Setup);
    let names = std::env::vars_os().filter_map(|(name, _)| name.into_string().ok());
    if let Some(notice) = ba_daemon::renamed_env_notice(names) {
        eprintln!("{notice}");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = ServerOptions {
        token: std::env::var("BAKU_TOKEN")
            .ok()
            .filter(|token| !token.is_empty()),
        ..ServerOptions::default()
    };
    // --gpu / --no-gpu, or the deprecated BA_INIT_GPU; otherwise the config decides below.
    let mut park_on_idle = false;
    let mut gpu_flag: Option<(bool, String)> = None;
    if std::env::var_os("BAKU_GPU").is_none()
        && let Ok(raw) = std::env::var("BA_INIT_GPU")
    {
        eprintln!("[ba-daemon] warning: BA_INIT_GPU is deprecated; use BAKU_GPU instead");
        gpu_flag = Some((parse_bool(&raw), format!("env BA_INIT_GPU={}", raw.trim())));
    }
    if let Ok(raw) = std::env::var("BAKU_IDLE_SHUTDOWN_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        opts.idle_shutdown = Some(Duration::from_secs(secs));
    }
    if let Ok(raw) = std::env::var("BAKU_CONFIG")
        && !raw.trim().is_empty()
    {
        opts.config_path = Some(PathBuf::from(raw));
    }

    let mut socket = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--socket" if index + 1 < args.len() => {
                socket = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            "--session" if index + 1 < args.len() => {
                opts.session_id = args[index + 1].clone();
                index += 2;
            }
            "--token" if index + 1 < args.len() => {
                opts.token = Some(args[index + 1].clone());
                index += 2;
            }
            "--gpu" | "--init-gpu" => {
                gpu_flag = Some((true, "--gpu".to_string()));
                index += 1;
            }
            "--park-on-idle" => {
                park_on_idle = true;
                index += 1;
            }
            "--no-gpu" => {
                gpu_flag = Some((false, "--no-gpu".to_string()));
                index += 1;
            }
            "--idle-shutdown" | "--idle-shutdown-secs" | "--idle-timeout"
                if index + 1 < args.len() =>
            {
                match args[index + 1].trim().parse::<u64>() {
                    Ok(secs) => opts.idle_shutdown = Some(Duration::from_secs(secs)),
                    Err(_) => {
                        eprintln!(
                            "ba-daemon: invalid --idle-shutdown value '{}' (expected seconds)",
                            args[index + 1]
                        );
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--no-idle" => {
                opts.idle_shutdown = Some(Duration::ZERO);
                index += 1;
            }
            "--config" if index + 1 < args.len() => {
                opts.config_path = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            "--max-jobs" if index + 1 < args.len() => {
                match args[index + 1].trim().parse::<usize>() {
                    Ok(count) => opts.max_jobs_retained = count.max(8),
                    Err(_) => {
                        eprintln!("ba-daemon: invalid --max-jobs value '{}'", args[index + 1]);
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--log-level" if index + 1 < args.len() => {
                opts.log_level = Some(args[index + 1].clone());
                index += 2;
            }
            "--help" | "-h" => {
                usage();
                return;
            }
            other => {
                eprintln!("ba-daemon: unknown argument '{}'", other);
                usage();
                std::process::exit(2);
            }
        }
    }

    // Without --socket, the session's socket is where a supervisor would put it.
    opts.socket_path = socket
        .unwrap_or_else(|| ba_supervisor::socket_path_for(&opts.runtime_root, &opts.session_id));
    // A socket path the platform can't bind is refused here, as the supervisor refuses it.
    if let Err(error) = ba_supervisor::check_socket_path(&opts.socket_path, &opts.runtime_root) {
        eprintln!("daemon error: {error}. {}", error.hint());
        std::process::exit(1);
    }

    // Still single-threaded: set the NVIDIA shader cache budget before Blender loads the GPU
    // driver (only when an NVIDIA driver is installed).
    if let Some(path) = &opts.config_path {
        ba_commands::handlers::config::set_config_path_override(Some(path.clone()));
    }
    let (config, _) = ba_commands::handlers::config::load_config();
    let cli_override = match &gpu_flag {
        Some((false, flag)) if flag == "--no-gpu" => true,
        Some((true, flag)) if flag == "--gpu" => {
            std::env::var("BAKU_GPU").ok().as_deref() != Some("1")
        }
        _ => false,
    };
    let mut gpu = match gpu_flag {
        Some((enabled, reason)) => ba_protocol::GpuDecision { enabled, reason },
        None => config.gpu_decision(ba_protocol::platform::usable_gpu_device),
    };
    // A supervisor already decided (and passed --gpu and BAKU_GPU to match): keep its why,
    // unless an explicit --no-gpu or contradicting --gpu flag overrode it.
    if !cli_override
        && let Ok(reason) = std::env::var(ba_protocol::platform::ENV_GPU_REASON)
        && !reason.trim().is_empty()
    {
        gpu.reason = reason;
    }
    opts.gpu = gpu.enabled;
    ba_commands::handlers::gpu::set_reason(gpu.reason);
    // Slots this daemon holds name it, so a waiting process can say who to ask.
    ba_commands::handlers::gpu::remember_session(
        &opts.session_id,
        ba_supervisor::life_lock_path(&opts.runtime_root, &opts.session_id),
    );
    let shader_cache = ba_supervisor::ShaderCache::resolve(&config, &opts.runtime_root);
    let size = config.shader_cache_size;
    let failure = trim_shader_cache(&shader_cache, size).err();
    let persistent = size > 0 && failure.is_none();
    let served = ba_daemon::serve_with_setup(opts, park_on_idle, |scratch| {
        point_temp_at(scratch);
        configure_cache(&shader_cache, size, failure, scratch);
    });
    if persistent && let Err(error) = trim_shader_cache(&shader_cache, size) {
        eprintln!("shader cache {}: {error}", shader_cache.root.display());
    }
    if let Err(error) = served {
        eprintln!("daemon error: {}", error);
        std::process::exit(1);
    }
}

/// A broken mount still permits caching across renderer restarts. If even
/// that disposable cache fails, disable disk caches, not the editor.
fn configure_cache(
    cache: &ba_supervisor::ShaderCache,
    mut size: u64,
    failure: Option<ba_supervisor::SupervisorError>,
    scratch: &Path,
) {
    let mut reason = failure.map(|e| e.to_string());
    let local = ba_supervisor::ShaderCache {
        root: scratch.join("shader-cache"),
    };
    let root = if size != 0 && reason.is_none() {
        &cache.root
    } else if let Err(error) = local.ensure() {
        let disabled = format!("session shader cache unavailable: {error}; disk caching disabled");
        reason = Some(match reason {
            Some(first) => format!("{first}; {disabled}"),
            None => disabled,
        });
        size = 0;
        // Never let the driver follow the failed path or fall back to HOME.
        scratch
    } else {
        &local.root
    };
    if let Some(reason) = reason {
        eprintln!(
            "shader cache: {reason}; using session scratch {}",
            root.display()
        );
        ba_commands::handlers::session::set_cache_fallback(root, reason);
    } else if ba_supervisor::ShaderCache::driver_paths(root)
        .iter()
        .any(|(key, path)| std::env::var_os(key).is_some_and(|v| v != path.as_os_str()))
    {
        // A direct launch. The supervisor already logs overrides it makes before exec.
        eprintln!(
            "shader cache: overriding launcher cache paths with {}",
            root.display()
        );
    }
    for (name, value) in ba_daemon::shader_cache_env(
        root,
        size,
        ba_protocol::platform::gpu_vendor_present(ba_protocol::platform::GpuVendor::Nvidia),
    ) {
        // SAFETY: no other threads exist yet, so nothing reads the environment concurrently.
        unsafe { std::env::set_var(name, value) };
    }
}

/// Point the temp variables Blender reads at `dir`: `TMPDIR` on Unix, and on Windows `TMP`
/// and `TEMP`, which the CRT and Blender read there.
fn point_temp_at(dir: &Path) {
    // SAFETY: no other threads exist yet, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("TMPDIR", dir) };
    #[cfg(windows)]
    for name in ["TMP", "TEMP"] {
        // SAFETY: as above.
        unsafe { std::env::set_var(name, dir) };
    }
}

/// Verify the persistent cache before use and trim its SPIR-V entries. Never create or
/// recreate session scratch outside the daemon's ownership window.
fn trim_shader_cache(
    cache: &ba_supervisor::ShaderCache,
    size: u64,
) -> Result<(), ba_supervisor::SupervisorError> {
    if size == 0 {
        return Ok(());
    }
    let size = ba_supervisor::ShaderCache::spirv_budget(size);
    let report = cache.trim(size)?;
    if report.removed_entries > 0 {
        eprintln!(
            "shader cache {}: {} bytes over the SPIR-V share of {size}: removed {} entries ({} bytes)",
            cache.root.display(),
            report.bytes_before.saturating_sub(size),
            report.removed_entries,
            report.removed_bytes
        );
    }
    Ok(())
}
