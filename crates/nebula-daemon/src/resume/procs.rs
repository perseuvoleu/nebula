use std::path::PathBuf;

const MAX_HOPS: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub ppid: u32,
    pub uid: u32,
    pub start: (i64, i64),
}

pub trait ProcessProbe: Send + Sync {
    fn info(&self, pid: u32) -> Option<ProcInfo>;
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
}

/// `pid`'s parent chain reaches `leader` within 64 hops and every process on
/// it, `leader` included, runs as `uid`. Returns `pid`'s info and its depth.
pub fn in_tree(p: &dyn ProcessProbe, leader: u32, pid: u32, uid: u32) -> Option<(ProcInfo, u8)> {
    let owner = p.info(pid)?;
    let (mut cur, mut info) = (pid, owner);
    for depth in 0..=MAX_HOPS {
        if info.uid != uid {
            return None;
        }
        if cur == leader {
            return Some((owner, depth));
        }
        cur = info.ppid;
        info = p.info(cur)?;
    }
    None
}

pub struct SystemProbe;

impl ProcessProbe for SystemProbe {
    fn info(&self, pid: u32) -> Option<ProcInfo> {
        proc_info(pid)
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        crate::registry::process_cwd(pid)
    }
}

#[cfg(target_os = "macos")]
fn proc_info(pid: u32) -> Option<ProcInfo> {
    use nix::libc;
    // SAFETY: proc_bsdinfo is plain data; proc_pidinfo fills at most `size`
    // bytes of it and reports how many it wrote.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        (n == size).then_some(ProcInfo {
            ppid: info.pbi_ppid,
            uid: info.pbi_uid,
            start: (info.pbi_start_tvsec as i64, info.pbi_start_tvusec as i64),
        })
    }
}

#[cfg(target_os = "linux")]
fn proc_info(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised comm, which may itself hold spaces:
    // state, ppid, ... with starttime the 20th.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let euid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?;
    Some(ProcInfo {
        ppid: fields.get(1)?.parse().ok()?,
        uid: euid.parse().ok()?,
        start: (fields.get(19)?.parse().ok()?, 0),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn proc_info(_pid: u32) -> Option<ProcInfo> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_probe_reads_ppid_uid_and_start_time_of_this_process() {
        let me = std::process::id();
        let info = SystemProbe.info(me).expect("own process info");
        assert_eq!(info.ppid, (unsafe { nix::libc::getppid() }) as u32);
        assert_eq!(info.uid, unsafe { nix::libc::geteuid() });
        assert_ne!(info.start, (0, 0));
        assert_eq!(SystemProbe.info(me).map(|i| i.start), Some(info.start));
        let parent = SystemProbe.info(info.ppid).expect("parent info");
        assert!(
            parent.start <= info.start,
            "{parent:?} started after {info:?}"
        );
    }

    #[test]
    fn system_probe_places_this_process_under_its_parent() {
        let me = std::process::id();
        let uid = unsafe { nix::libc::geteuid() };
        let ppid = (unsafe { nix::libc::getppid() }) as u32;
        assert_eq!(in_tree(&SystemProbe, me, me, uid).map(|(_, d)| d), Some(0));
        assert_eq!(
            in_tree(&SystemProbe, ppid, me, uid).map(|(_, d)| d),
            Some(1)
        );
        assert_eq!(in_tree(&SystemProbe, me, ppid, uid), None);
    }
}
