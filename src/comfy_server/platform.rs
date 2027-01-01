use std::{path::Path, process::Command};

pub fn no_console(cmd: &mut Command) {
    cmd.env_remove("HF_TOKEN").env_remove("HUGGING_FACE_HUB_TOKEN");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
}

pub fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/").to_lowercase()
    } else {
        path.to_owned()
    }
}

#[cfg(windows)]
pub fn free_disk(dir: &Path) -> Option<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = dir.ancestors().find(|p| p.is_dir())?;
    let path: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // The path is terminated and the optional totals are unused.
    let ok = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, null_mut(), null_mut()) };
    (ok != 0).then_some(free)
}
#[cfg(not(windows))]
pub fn free_disk(dir: &Path) -> Option<u64> {
    let dir = dir.ancestors().find(|p| p.is_dir())?;
    let out = Command::new("df").arg("-Pk").arg(dir).output().ok()?;
    let line = std::str::from_utf8(&out.stdout).ok()?.lines().nth(1)?;
    line.split_whitespace().nth(3)?.parse::<u64>().ok()?.checked_mul(1024)
}

#[cfg(windows)]
pub fn process_start_stamp(pid: u32) -> Option<u64> {
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    process(pid, PROCESS_QUERY_LIMITED_INFORMATION).map(|(_, stamp)| stamp)
}

#[cfg(windows)]
fn process(pid: u32, access: u32) -> Option<(std::os::windows::io::OwnedHandle, u64)> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::*};
    let mut times = [FILETIME::default(); 4];
    let [start, end, kernel, user] = &mut times;
    let mut code = 0;
    // OpenProcess returns a new handle. Each output points to a separate FILETIME.
    let handle = unsafe {
        let h = OpenProcess(access, 0, pid);
        if h.is_null() {
            return None;
        }
        let handle = OwnedHandle::from_raw_handle(h);
        if GetProcessTimes(h, start, end, kernel, user) == 0 || GetExitCodeProcess(h, &mut code) == 0 || code != 259 {
            return None;
        }
        handle
    };
    Some((handle, ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64))
}

#[cfg(windows)]
pub fn stop_interpreter(pid: u32, stamp: Option<u64>) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::*;
    let Some((handle, created)) = process(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE) else {
        return false;
    };
    // Stop only the process whose creation time we checked on this handle.
    stamp == Some(created) && unsafe { TerminateProcess(handle.as_raw_handle(), 1) != 0 }
}

#[cfg(not(windows))]
pub fn process_start_stamp(pid: u32) -> Option<u64> {
    let out = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    let stamp = std::str::from_utf8(&out.stdout).ok()?.trim();
    (!stamp.is_empty()).then(|| crate::comfy::fnv(stamp))
}
