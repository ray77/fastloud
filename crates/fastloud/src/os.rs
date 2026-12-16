// SPDX-License-Identifier: LGPL-2.1-or-later
//! What the standard library does not offer portably: CPU time and memory of
//! this process, host information, the identity of a file, replacing a file.

use std::io;
use std::path::Path;

/// What makes two names the same file: volume and file number. Hard links
/// share it, symbolic links are followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    pub volume: u64,
    pub file: u128,
}

pub(crate) use sys::{
    check_replaceable, cpu_brand, cpu_times, file_id, load_average, peak_rss, replace,
};

#[cfg(unix)]
mod sys {
    use super::*;

    fn rusage() -> libc::rusage {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
        ru
    }

    /// User and system time of this process so far, in seconds.
    pub(crate) fn cpu_times() -> (f64, f64) {
        let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 * 1e-6;
        let ru = rusage();
        (t(ru.ru_utime), t(ru.ru_stime))
    }

    /// Peak resident set size of this process in bytes.
    pub(crate) fn peak_rss() -> u64 {
        let v = rusage().ru_maxrss as u64;
        if cfg!(target_os = "macos") {
            v
        } else {
            v * 1024
        }
    }

    /// Load average over 1, 5 and 15 minutes.
    pub(crate) fn load_average() -> Option<[f64; 3]> {
        let mut l = [0.0f64; 3];
        (unsafe { libc::getloadavg(l.as_mut_ptr(), 3) } == 3).then_some(l)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn cpu_brand() -> Option<String> {
        let name = c"machdep.cpu.brand_string";
        let mut buf = [0u8; 256];
        let mut len = buf.len();
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr() as *mut _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (r == 0 && len > 0)
            .then(|| String::from_utf8_lossy(&buf[..len.saturating_sub(1)]).into_owned())
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn cpu_brand() -> Option<String> {
        let s = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        let l = s.lines().find(|l| l.starts_with("model name"))?;
        Some(l.split(':').nth(1)?.trim().to_string())
    }

    pub(crate) fn file_id(p: &Path) -> io::Result<FileId> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p)?;
        Ok(FileId {
            volume: m.dev(),
            file: m.ino().into(),
        })
    }

    /// Renaming succeeds whoever has the old file open.
    pub(crate) fn check_replaceable(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Renames `from` to `to`, replacing an existing file.
    pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, FILETIME,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    /// User and system time of this process so far, in seconds.
    pub(crate) fn cpu_times() -> (f64, f64) {
        let mut t = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut t;
        // on failure the times stay 0
        unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) };
        // units of 100 ns
        let secs = |t: &FILETIME| {
            ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 * 1e-7
        };
        (secs(user), secs(kernel))
    }

    /// Peak working set of this process in bytes.
    pub(crate) fn peak_rss() -> u64 {
        let mut m = PROCESS_MEMORY_COUNTERS::default();
        let size = size_of_val(&m) as u32;
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, size) };
        m.PeakWorkingSetSize as u64
    }

    /// Windows keeps no load average.
    pub(crate) fn load_average() -> Option<[f64; 3]> {
        None
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn cpu_brand() -> Option<String> {
        use std::arch::x86_64::__cpuid;
        #[allow(unused_unsafe)] // a safe function in newer Rust versions
        let leaf = |l| unsafe { __cpuid(l) };
        if leaf(0x8000_0000).eax < 0x8000_0004 {
            return None;
        }
        let bytes: Vec<u8> = (0x8000_0002..=0x8000_0004)
            .map(leaf)
            .flat_map(|r| [r.eax, r.ebx, r.ecx, r.edx])
            .flat_map(u32::to_le_bytes)
            .take_while(|&b| b != 0)
            .collect();
        Some(String::from_utf8_lossy(&bytes).trim().to_string())
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) fn cpu_brand() -> Option<String> {
        std::env::var("PROCESSOR_IDENTIFIER").ok()
    }

    pub(crate) fn file_id(p: &Path) -> io::Result<FileId> {
        // no access rights: works for files another program opened exclusively
        let f = open(p, 0)?;
        let mut id = FILE_ID_INFO::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                f.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of_val(&id) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FileId {
            volume: id.VolumeSerialNumber,
            file: u128::from_le_bytes(id.FileId.Identifier),
        })
    }

    /// Opens an existing file or folder and shares it with everyone.
    fn open(p: &Path, access: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS) // needed for folders
            .open(p)
    }

    /// Whether [`replace`] could replace `p` now: no other program has it open
    /// without sharing it for deletion, and it is not read-only. A file that
    /// does not exist is fine.
    pub(crate) fn check_replaceable(p: &Path) -> io::Result<()> {
        match open(p, DELETE) {
            Ok(f) if f.metadata()?.permissions().readonly() => {
                Err(io::Error::other("the file is read-only"))
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Renames `from` to `to`, replacing an existing file. Virus scanners and
    /// the search index open fresh files for a moment, which makes a rename
    /// fail: it is tried again for about a second.
    pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
        let busy = |e: &io::Error| {
            e.raw_os_error().is_some_and(|c| {
                [
                    ERROR_ACCESS_DENIED,
                    ERROR_SHARING_VIOLATION,
                    ERROR_LOCK_VIOLATION,
                ]
                .contains(&(c as u32))
            })
        };
        let mut wait = Duration::from_millis(10);
        loop {
            match std::fs::rename(from, to) {
                Err(e) if busy(&e) && wait < Duration::from_secs(1) => {
                    std::thread::sleep(wait);
                    wait *= 2;
                }
                r => return r,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_and_host() {
        let (u0, s0) = cpu_times();
        let mut x = 1u64;
        while cpu_times().0 + cpu_times().1 <= u0 + s0 {
            x = std::hint::black_box(x.wrapping_mul(3));
        }
        assert!(peak_rss() > 100_000);
        assert!(cpu_brand().is_some_and(|b| !b.is_empty()));
        assert_eq!(load_average().is_some(), cfg!(unix));
    }

    #[test]
    fn file_ids() {
        let dir = std::env::temp_dir().join(format!("fastloud-os-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, l) = (dir.join("a ü 漢"), dir.join("b"), dir.join("link"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        std::fs::hard_link(&a, &l).unwrap();
        let id = |p: &Path| file_id(p).unwrap();
        assert_eq!(id(&a), id(&l));
        assert_eq!(id(&a), id(&dir.join(".").join("a ü 漢")));
        assert_ne!(id(&a), id(&b));
        assert_eq!(id(&a).volume, id(&b).volume);
        assert!(file_id(&dir).is_ok());
        assert!(file_id(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replacing() {
        let dir = std::env::temp_dir().join(format!("fastloud-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (new, old) = (dir.join("new"), dir.join("old"));
        let write = || {
            std::fs::write(&new, b"new").unwrap();
            std::fs::write(&old, b"old").unwrap();
        };
        check_replaceable(&old).unwrap(); // does not exist yet
        write();
        check_replaceable(&old).unwrap();
        replace(&new, &old).unwrap();
        assert!(!new.exists());
        assert_eq!(std::fs::read(&old).unwrap(), b"new");
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            write();
            // like a player: shared for reading only
            let hold = || {
                let mut o = std::fs::OpenOptions::new();
                o.read(true).share_mode(1).open(&old).unwrap()
            };
            let player = hold();
            assert!(check_replaceable(&old).is_err());
            assert!(replace(&new, &old).is_err());
            assert!(file_id(&old).is_ok());
            drop(player);
            // like a virus scanner: gone after a moment
            let scanner = hold();
            let t = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                drop(scanner);
            });
            replace(&new, &old).unwrap();
            t.join().unwrap();
            assert_eq!(std::fs::read(&old).unwrap(), b"new");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
