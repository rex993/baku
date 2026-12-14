//! The GPU driver and compute runtimes this process renders with, for derivative reuse keys
//! (task recipes): a driver or runtime update changes the key even when the GPU and Blender's
//! own GPU version string stay the same. Read in a renderer, never in an editor: NVML opens the
//! driver's device nodes.

use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

/// Shared objects of the GPU compute runtimes Cycles loads: CUDA and OptiX (NVIDIA), HIP and HSA
/// (AMD ROCm), Level Zero and SYCL (Intel oneAPI). The NVIDIA ones ship with the driver; ROCm and
/// oneAPI are installed and updated on their own.
#[cfg(target_os = "linux")]
const RUNTIMES: [&str; 8] = [
    "libcuda.so",
    "libnvoptix.so",
    "libnvidia-",
    "libamdhip64.so",
    "libhsa-runtime64.so",
    "libamd_comgr.so",
    "libze_",
    "libsycl.so",
];

/// The NVIDIA driver (kernel module and NVML's driver and CUDA versions), the compute runtimes
/// mapped into this process (path, size and modification time), and the operating system build
/// where it carries the GPU compiler (macOS: Metal). An NVIDIA driver whose version cannot be
/// read is an error rather than a guess.
pub fn identity() -> Result<Value, String> {
    Ok(json!({
        "nvidia": nvidia()?,
        "runtimes": runtimes()?,
        "os": os_build()?,
    }))
}

fn nvidia() -> Result<Value, String> {
    if !ba_protocol::platform::nvidia_driver_present() {
        return Ok(Value::Null);
    }
    let module = kernel_module()?;
    let (driver, cuda) = crate::vram::nvidia_driver().unwrap_or((None, None));
    if module.is_none() && driver.is_none() {
        return Err("the NVIDIA driver's version could not be read".into());
    }
    Ok(json!({"module": module, "driver": driver, "cuda": cuda}))
}

/// The first line of /proc/driver/nvidia/version: the kernel module's version and build.
#[cfg(target_os = "linux")]
fn kernel_module() -> Result<Option<String>, String> {
    let path = "/proc/driver/nvidia/version";
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    Ok(text.lines().next().map(|line| line.trim().to_owned()))
}

#[cfg(not(target_os = "linux"))]
fn kernel_module() -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(target_os = "linux")]
fn runtimes() -> Result<Value, String> {
    let maps = std::fs::read_to_string("/proc/self/maps")
        .map_err(|e| format!("read /proc/self/maps: {e}"))?;
    let mut out = Vec::new();
    for path in runtime_paths(&maps) {
        let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let modified = meta
            .modified()
            .and_then(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .map_err(std::io::Error::other)
            })
            .map_err(|e| format!("{}: {e}", path.display()))?;
        out.push(json!([path, meta.len(), modified.as_nanos().to_string()]));
    }
    Ok(Value::Array(out))
}

/// Windows and macOS ship their compute runtimes with the display driver or the system, which
/// the GPU version string and the OS build already name.
#[cfg(not(target_os = "linux"))]
fn runtimes() -> Result<Value, String> {
    Ok(Value::Array(Vec::new()))
}

/// The compute runtime files mapped in a /proc/<pid>/maps listing, sorted and once each.
#[cfg(target_os = "linux")]
fn runtime_paths(maps: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = maps
        .lines()
        .filter_map(|line| line.split_whitespace().nth(5))
        .map(Path::new)
        .filter(|path| {
            path.is_absolute()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| RUNTIMES.iter().any(|r| n.starts_with(r)))
        })
        .map(Path::to_path_buf)
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Metal compiles kernels with the system's compiler: the OS build names it.
#[cfg(target_os = "macos")]
fn os_build() -> Result<Value, String> {
    let path = "/System/Library/CoreServices/SystemVersion.plist";
    std::fs::read_to_string(path)
        .map(Value::String)
        .map_err(|e| format!("read {path}: {e}"))
}

#[cfg(not(target_os = "macos"))]
fn os_build() -> Result<Value, String> {
    Ok(Value::Null)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn runtime_paths_are_the_mapped_compute_runtimes() {
        let maps = "\
7f00-7f01 r--p 00000000 103:02 1 /usr/lib/x86_64-linux-gnu/libcuda.so.580.82.07
7f01-7f02 r-xp 00001000 103:02 1 /usr/lib/x86_64-linux-gnu/libcuda.so.580.82.07
7f02-7f03 r--p 00000000 103:02 2 /usr/lib/x86_64-linux-gnu/libnvidia-ptxjitcompiler.so.580.82.07
7f03-7f04 r--p 00000000 103:02 3 /opt/rocm/lib/libamdhip64.so.6.4.60400
7f04-7f05 r--p 00000000 103:02 4 /usr/lib/x86_64-linux-gnu/libc.so.6
7f05-7f06 rw-p 00000000 00:00 0 [heap]
7f06-7f07 rw-p 00000000 00:00 0
7f07-7f08 r--p 00000000 103:02 5 /home/u/cuda_libcuda.so.notes
";
        assert_eq!(
            runtime_paths(maps),
            [
                "/opt/rocm/lib/libamdhip64.so.6.4.60400",
                "/usr/lib/x86_64-linux-gnu/libcuda.so.580.82.07",
                "/usr/lib/x86_64-linux-gnu/libnvidia-ptxjitcompiler.so.580.82.07",
            ]
            .map(PathBuf::from)
        );
    }
}
