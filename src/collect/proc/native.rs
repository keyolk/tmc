//! The process table read from the kernel instead of `ps`, on macOS.
//!
//! `ps` costs 75–110 ms per run on the reference machine, and a reload ran
//! two of them (one for `comm`, one for `args`). That was most of the time
//! between the popup opening and its tree filling in. One `sysctl` lists
//! every process, and reading the user's own argument blocks adds ~5 ms.
//!
//! Not `proc_pidinfo` per pid: on the reference machine each call costs
//! ~22 µs (the endpoint agent inspects it), 23 ms for a thousand processes.
//!
//! The fields keep `ps`'s meaning, because everything downstream was written
//! against it:
//!
//! - `comm` is argv[0], as `ps -o comm` prints it on macOS: `-fish` for a
//!   login shell, and the rewritten title for a process that set one
//!   (`claude bg-pty-host`). The kernel's short name is the fallback when the
//!   argument block cannot be read.
//! - `args` is argv joined with spaces, as `ps -o args` joins it.
//!
//! A process of another user (root daemons) has an argument block only `ps`
//! may read, since `ps` runs as root. For those `comm` is the kernel's name
//! and `args` the executable path, which loses their arguments but nothing
//! tmc looks at: panes are the user's own processes.

use super::Tree;
use crate::collect::argv::Reader;

/// `struct kinfo_proc` from `<sys/sysctl.h>`, as offsets: libc does not bind
/// it for Apple targets. The layout is the same on arm64 and x86_64 and has
/// not changed since the struct was frozen for binary compatibility; the
/// `reads_this_process` test checks it against this process.
mod kinfo {
    pub const SIZE: usize = 648;
    pub const STAT: usize = 36; // kp_proc.p_stat
    pub const PID: usize = 40; // kp_proc.p_pid
    pub const COMM: usize = 243; // kp_proc.p_comm[MAXCOMLEN + 1]
    pub const COMM_LEN: usize = 17;
    pub const UID: usize = 420; // kp_eproc.e_ucred.cr_uid
    pub const PPID: usize = 560; // kp_eproc.e_ppid
    /// `p_stat` of a process that exited and was not yet reaped.
    pub const SZOMB: u8 = 5;
}

/// One row of the kernel's table.
struct Entry {
    pid: u32,
    ppid: u32,
    uid: u32,
    /// `p_comm`: the executable's name, cut to 16 bytes.
    comm: String,
    zombie: bool,
}

/// Every process on the machine, or `None` when the kernel refuses the
/// listing and the caller should fall back to `ps`.
pub(super) fn capture(with_args: bool) -> Option<Tree> {
    let entries = all()?;
    let mut reader = Reader::new().ok()?;
    let mut tree = Tree::default();
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    for e in entries {
        // Another user's block is refused anyway, so it is not asked for.
        let argv = (e.uid == me && !e.zombie)
            .then(|| reader.read(e.pid))
            .flatten()
            .filter(|a| a.first().is_some_and(|a0| !a0.is_empty()));
        let comm = match &argv {
            _ if e.zombie => "<defunct>".to_string(),
            Some(a) => a[0].clone(),
            // `p_comm` is cut at 16 bytes; the path is the whole name. Asked
            // only when the cut could have happened.
            None if e.comm.len() >= kinfo::COMM_LEN - 1 => {
                executable(e.pid).unwrap_or_else(|| e.comm.clone())
            }
            None => e.comm.clone(),
        };
        tree.insert(e.pid, e.ppid, &comm);
        if with_args {
            let line = match argv {
                Some(a) => a.join(" "),
                None => comm,
            };
            tree.args.insert(e.pid, line);
        }
    }
    Some(tree)
}

fn all() -> Option<Vec<Entry>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL, 0];
    // The table grows between asking its size and reading it; a few retries
    // with headroom cover any machine that is not forking in a loop.
    for _ in 0..4 {
        let mut size = 0usize;
        // SAFETY: a null buffer asks only for the size.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        size += size / 8;
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` is `size` bytes long; the kernel writes at most that.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return None;
        }
        buf.truncate(size);
        return Some(
            buf.as_chunks::<{ kinfo::SIZE }>()
                .0
                .iter()
                .filter_map(|c| entry(c))
                .collect(),
        );
    }
    None
}

fn entry(raw: &[u8]) -> Option<Entry> {
    let u32_at = |at: usize| {
        raw.get(at..at + 4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
    };
    let pid = u32_at(kinfo::PID)?;
    // pid 0 is the kernel itself; `ps -ax` does not list it.
    if pid == 0 {
        return None;
    }
    let comm = raw.get(kinfo::COMM..kinfo::COMM + kinfo::COMM_LEN)?;
    let comm = &comm[..comm.iter().position(|&b| b == 0).unwrap_or(comm.len())];
    // A zombie keeps its name in the kernel, but `ps` calls it `<defunct>`
    // and nothing that matches on a name should find a process that is gone.
    let zombie = *raw.get(kinfo::STAT)? == kinfo::SZOMB;
    Some(Entry {
        pid,
        ppid: u32_at(kinfo::PPID)?,
        uid: u32_at(kinfo::UID)?,
        comm: String::from_utf8_lossy(comm).into_owned(),
        zombie,
    })
}

fn executable(pid: u32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is PROC_PIDPATHINFO_MAXSIZE bytes, the size passed.
    let n = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    String::from_utf8(buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process() {
        // Checks the offsets: a wrong one names the wrong parent or no one.
        let me = std::process::id();
        let entries = all().expect("the kernel lists processes");
        let mine = entries.iter().find(|e| e.pid == me).expect("listed");
        assert_eq!(mine.ppid, std::os::unix::process::parent_id());
        // SAFETY: getuid cannot fail.
        assert_eq!(mine.uid, unsafe { libc::getuid() });
        assert!(!mine.comm.is_empty());

        let tree = capture(true).expect("the kernel lists processes");
        assert!(
            tree.children(mine.ppid).contains(&me),
            "indexed under its parent"
        );
        assert!(tree.listed_args(me).is_some(), "its command line is listed");
    }

    /// Against `ps` itself: every pid both saw keeps the same `comm`.
    /// Ignored because the table moves while the two are read; run it by hand
    /// after touching this file.
    #[test]
    #[ignore]
    fn agrees_with_ps() {
        let ps = Tree::capture_ps().expect("ps runs");
        let native = capture(false).expect("the kernel lists processes");
        let mut differ = Vec::new();
        for (pid, comm) in &ps.comm {
            if let Some(n) = native.comm.get(pid)
                && n != comm
            {
                differ.push(format!("{pid}: ps {comm:?} native {n:?}"));
            }
        }
        assert!(differ.len() <= 3, "comm differs:\n{}", differ.join("\n"));
    }
}
