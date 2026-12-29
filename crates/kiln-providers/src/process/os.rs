//! What the operating system says about processes, on macOS and Linux.

/// One live (not zombie) process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Proc {
    pub pid: i32,
    pub parent: i32,
    pub group: i32,
    /// When it started: microseconds since the epoch (macOS), clock ticks since boot (Linux).
    pub start: u64,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Proc;
    use std::ffi::c_void;

    pub fn read(pid: i32) -> Option<Proc> {
        // SAFETY: an all-zero `proc_bsdinfo` is valid, and the size passed is its size.
        unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let read = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<c_void>(),
                size,
            );
            (read == size && info.pbi_status != libc::SZOMB).then(|| Proc {
                pid,
                parent: info.pbi_ppid as i32,
                group: info.pbi_pgid as i32,
                start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            })
        }
    }

    pub fn all() -> Vec<Proc> {
        // SAFETY: a null buffer asks for the count; the second call is given the buffer's size.
        let pids = unsafe {
            let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
            let mut pids = vec![0i32; count.max(0) as usize + 64];
            let size = (pids.len() * size_of::<i32>()) as libc::c_int;
            let count = libc::proc_listallpids(pids.as_mut_ptr().cast(), size);
            pids.truncate(count.max(0) as usize);
            pids
        };
        pids.into_iter().filter_map(read).collect()
    }

    /// Start times are wall-clock here, so they need no boot to tell them apart.
    pub fn boot_id() -> String {
        String::new()
    }

    pub fn executable(pid: i32) -> Option<String> {
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the size passed is the buffer's.
        let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        (len > 0).then(|| String::from_utf8_lossy(&path[..len as usize]).into_owned())
    }

    pub fn arguments(pid: i32) -> Option<Vec<Vec<u8>>> {
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size = 0usize;
        // SAFETY: a null buffer asks for the size; the second call is given that much room.
        let buffer = unsafe {
            let mut limit = [libc::CTL_KERN, libc::KERN_ARGMAX];
            let mut max: libc::c_int = 0;
            let mut max_size = size_of::<libc::c_int>();
            if libc::sysctl(
                limit.as_mut_ptr(),
                2,
                (&raw mut max).cast(),
                &mut max_size,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            size += max as usize;
            let mut buffer = vec![0u8; size];
            if libc::sysctl(
                name.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            buffer.truncate(size);
            buffer
        };
        // argc, the executable's path, NUL padding, then argc arguments (then the environment).
        let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?) as usize;
        let rest = &buffer[4..];
        let path_end = rest.iter().position(|b| *b == 0)?;
        let start = path_end + rest[path_end..].iter().position(|b| *b != 0)?;
        Some(
            rest[start..]
                .split(|b| *b == 0)
                .take(argc)
                .map(<[u8]>::to_vec)
                .collect(),
        )
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Proc;

    pub fn read(pid: i32) -> Option<Proc> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // The name, in parentheses, may hold spaces and parentheses itself, and end in half a
        // letter: it is cut off after 15 bytes.
        let stat = String::from_utf8_lossy(&stat);
        let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
        if matches!(*fields.first()?, "Z" | "X") {
            return None;
        }
        Some(Proc {
            pid,
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            start: fields.get(19)?.parse().ok()?,
        })
    }

    pub fn all() -> Vec<Proc> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter_map(read)
            .collect()
    }

    pub fn boot_id() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_owned())
            .unwrap_or_default()
    }

    pub fn executable(pid: i32) -> Option<String> {
        let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let path = path.to_string_lossy();
        // An upgrade replaces the binary under a running process.
        Some(path.strip_suffix(" (deleted)").unwrap_or(&path).to_owned())
    }

    pub fn arguments(pid: i32) -> Option<Vec<Vec<u8>>> {
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let line = line.strip_suffix(&[0]).unwrap_or(&line);
        Some(line.split(|b| *b == 0).map(<[u8]>::to_vec).collect())
    }
}

pub(super) use imp::{all, arguments, boot_id, executable, read};
