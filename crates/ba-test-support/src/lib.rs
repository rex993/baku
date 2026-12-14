//! Test support for Baku's workspace tests and tear: observations of the machine that no
//! production code needs. Nothing here is linked into `ba` or `ba-daemon`.

use std::io;

/// A short folder for a test's sockets: AF_UNIX paths are limited to about 104 bytes, and
/// macOS's $TMPDIR alone can use half of that, so Unix tests use /tmp.
pub fn test_root() -> std::path::PathBuf {
    if cfg!(unix) {
        "/tmp".into()
    } else {
        std::env::temp_dir()
    }
}

/// The GPU devices `pid` has open, as the operating system reports them.
///
/// Linux: the `/dev/nvidia*` and `/dev/dri/*` device nodes among `/proc/<pid>/fd`'s links.
///
/// macOS: the IOKit registry's `IOGPUDeviceUserClient` objects (the class or a subclass, such as
/// AGX's on Apple silicon) whose `IOUserClientCreator` names `pid`. Opening a Metal device creates
/// one for the process, so a process that used the GPU has one and a GPU-free process has none.
///
/// Windows: not observable through the standard API (there is no per-process open-file listing),
/// so this is an error there, never an empty answer.
///
/// A process that can't be observed is an error, never an empty answer: "no devices" means the
/// process was observed and holds none. Each string is the observation itself (the device node on
/// Linux; the user client's class and its creator on macOS), not a verdict about it.
pub fn gpu_devices_open(pid: u32) -> io::Result<Vec<String>> {
    #[cfg(target_os = "linux")]
    {
        let mut open = Vec::new();
        for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
            // An fd can close between the listing and readlink: skip that one, not the answer.
            let Ok(target) = entry.and_then(|e| std::fs::read_link(e.path())) else {
                continue;
            };
            let path = target.to_string_lossy();
            if path.starts_with("/dev/nvidia") || path.starts_with("/dev/dri/") {
                open.push(path.into_owned());
            }
        }
        Ok(open)
    }
    #[cfg(target_os = "macos")]
    {
        iokit::gpu_user_clients(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "GPU device observation is not implemented on this platform",
        ))
    }
}

/// Whether every thread of `pid` has exited (each task's state is Z or X: a leader that exited
/// while another thread runs is Z too) and its parent, the one to reap it, is not this process.
#[cfg(target_os = "linux")]
fn exited_for_another_reaper(pid: u32) -> bool {
    // pid (comm) state ppid ...: comm may hold spaces, so read after its closing paren.
    fn state_and_ppid(stat: &str) -> Option<(&str, u32)> {
        let mut fields = stat.get(stat.rfind(')')? + 2..)?.split_whitespace();
        Some((fields.next()?, fields.next()?.parse().ok()?))
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    let Some((_, ppid)) = state_and_ppid(&stat) else {
        return false;
    };
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return true;
    };
    let exited = tasks.flatten().all(|task| {
        std::fs::read_to_string(task.path().join("stat")).map_or(true, |stat| {
            state_and_ppid(&stat).is_some_and(|(state, _)| matches!(state, "Z" | "X"))
        })
    });
    exited && ppid != std::process::id()
}

#[cfg(target_os = "macos")]
mod iokit {
    use std::ffi::{CStr, c_char, c_void};
    use std::io;

    type IoObject = u32;
    type KernReturn = i32;
    type CfTypeRef = *const c_void;

    const MAIN_PORT_DEFAULT: u32 = 0;
    const ITERATE_RECURSIVELY: u32 = 1;
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IORegistryCreateIterator(
            main_port: u32,
            plane: *const c_char,
            options: u32,
            iterator: *mut IoObject,
        ) -> KernReturn;
        fn IOIteratorNext(iterator: IoObject) -> IoObject;
        fn IOIteratorIsValid(iterator: IoObject) -> u32;
        fn IOIteratorReset(iterator: IoObject);
        fn IOObjectConformsTo(object: IoObject, class_name: *const c_char) -> u32;
        fn IOObjectGetClass(object: IoObject, class_name: *mut c_char) -> KernReturn;
        fn IOObjectRelease(object: IoObject) -> KernReturn;
        fn IORegistryEntryCreateCFProperty(
            entry: IoObject,
            key: CfTypeRef,
            allocator: CfTypeRef,
            options: u32,
        ) -> CfTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: CfTypeRef, s: *const c_char, enc: u32) -> CfTypeRef;
        fn CFStringGetCString(s: CfTypeRef, buf: *mut c_char, len: isize, enc: u32) -> u8;
        fn CFGetTypeID(cf: CfTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFRelease(cf: CfTypeRef);
    }

    /// Releases an IOKit object at scope end.
    struct Object(IoObject);

    impl Drop for Object {
        fn drop(&mut self) {
            // SAFETY: the object came from IOKit with a reference this guard owns.
            unsafe { IOObjectRelease(self.0) };
        }
    }

    /// Walks the IOService plane, as `ioreg -c IOGPUDeviceUserClient` does. Processes come and
    /// go during the walk; when that invalidates the iterator the walk starts over, so a returned
    /// list is one complete pass.
    pub fn gpu_user_clients(pid: u32) -> io::Result<Vec<String>> {
        let mut iterator = 0;
        // SAFETY: plain IOKit call with a valid plane name and out pointer.
        let kr = unsafe {
            IORegistryCreateIterator(
                MAIN_PORT_DEFAULT,
                c"IOService".as_ptr(),
                ITERATE_RECURSIVELY,
                &mut iterator,
            )
        };
        if kr != 0 {
            return Err(io::Error::other(format!(
                "IORegistryCreateIterator failed: {kr:#x}"
            )));
        }
        let iterator = Object(iterator);
        // SAFETY: a static C string; the CFString is released below.
        let key = unsafe {
            CFStringCreateWithCString(std::ptr::null(), c"IOUserClientCreator".as_ptr(), UTF8)
        };
        if key.is_null() {
            return Err(io::Error::other("CFStringCreateWithCString failed"));
        }
        let wanted = format!("pid {pid},");
        let walk = || {
            let mut found = Vec::new();
            loop {
                // SAFETY: the iterator is valid while `iterator` lives.
                let entry = unsafe { IOIteratorNext(iterator.0) };
                if entry == 0 {
                    break;
                }
                let entry = Object(entry);
                // SAFETY: valid object and a static class name.
                if unsafe { IOObjectConformsTo(entry.0, c"IOGPUDeviceUserClient".as_ptr()) } == 0 {
                    continue;
                }
                let Some(creator) = string_property(entry.0, key) else {
                    continue;
                };
                if creator.starts_with(&wanted) {
                    found.push(format!("{} ({creator})", class_name(entry.0)));
                }
            }
            found
        };
        let found = loop {
            let found = walk();
            // SAFETY: valid iterator.
            if unsafe { IOIteratorIsValid(iterator.0) } != 0 {
                break found;
            }
            // SAFETY: valid iterator.
            unsafe { IOIteratorReset(iterator.0) };
        };
        // SAFETY: created above, released once.
        unsafe { CFRelease(key) };
        Ok(found)
    }

    /// `entry`'s property `key` when it is a string.
    fn string_property(entry: IoObject, key: CfTypeRef) -> Option<String> {
        // SAFETY: valid object and key; the result is released below.
        let value = unsafe { IORegistryEntryCreateCFProperty(entry, key, std::ptr::null(), 0) };
        if value.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 512];
        // SAFETY: `value` is a live CF object; the buffer's length is passed.
        let text = unsafe {
            (CFGetTypeID(value) == CFStringGetTypeID()
                && CFStringGetCString(value, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0)
                .then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        };
        // SAFETY: created by IORegistryEntryCreateCFProperty, released once.
        unsafe { CFRelease(value) };
        text
    }

    fn class_name(entry: IoObject) -> String {
        let mut buf = [0 as c_char; 128];
        // SAFETY: io_name_t is 128 bytes.
        if unsafe { IOObjectGetClass(entry, buf.as_mut_ptr()) } != 0 {
            return "IOGPUDeviceUserClient".into();
        }
        // SAFETY: IOKit wrote a NUL-terminated name.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Check process exit independently of any session record, which can disappear before exit.
///
/// On Linux a process that has exited but whose reaper is someone else (an orphan waiting for
/// PID 1, as in a sandbox's PID namespace, where that reaping is asynchronous) is gone: only its
/// reaper can remove it. A zombie child of this process is not, since this process has to reap it.
pub fn process_gone(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal zero checks existence without sending a signal. Only ESRCH means
        // there is no such process: EPERM is a live process this user may not signal.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        #[cfg(target_os = "linux")]
        {
            exited_for_another_reaper(pid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: only query whether the process is signalled; close our handle once.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_INVALID_PARAMETER as i32);
            }
            let exited = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            CloseHandle(handle);
            exited
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::process_gone;
    use std::time::{Duration, Instant};

    /// A process this user may not signal (EPERM) is alive, not gone: PID 1 always exists.
    #[test]
    fn a_process_another_user_owns_is_not_gone() {
        assert!(!process_gone(1));
    }

    /// An exited child this process has not waited for is still there: reaping it is ours. Once
    /// reaped it is gone.
    #[test]
    fn an_unreaped_child_is_not_gone_until_it_is_reaped() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let stat = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stat().contains(") Z ") {
            assert!(Instant::now() < deadline, "child {pid} never exited");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!process_gone(pid));
        child.wait().unwrap();
        assert!(process_gone(pid));
    }
}
