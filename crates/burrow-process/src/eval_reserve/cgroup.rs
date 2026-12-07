//! Linux cgroup v1/v2 memory headroom reader shared between local evaluation
//! sizing and the socket reservation coordinator.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::host_room_and_capacity_from;

fn read(p: &Path) -> Result<String, String> {
    fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))
}

fn number(p: &Path) -> Result<i128, String> {
    read(p)?
        .trim()
        .parse::<u64>()
        .map(i128::from)
        .map_err(|e| format!("{}: {e}", p.display()))
}

fn field(text: &str, key: &str) -> Result<i128, String> {
    text.lines()
        .find_map(|l| {
            let mut w = l.split_whitespace();
            if w.next() == Some(key) {
                w.next()?.parse::<u64>().ok().map(i128::from)
            } else {
                None
            }
        })
        .ok_or_else(|| format!("missing {key}"))
}

fn unescape(s: &str) -> String {
    s.replace("\\040", " ").replace("\\011", "\t")
}

fn select_cgroup(cg: &str) -> Result<Option<(bool, &str)>, String> {
    let mut selected = None;
    for l in cg.lines() {
        let p: Vec<_> = l.splitn(3, ':').collect();
        if p.len() != 3 {
            return Err("bad cgroup".to_owned());
        }
        if p[1].split(',').any(|x| x == "memory") {
            selected = Some((false, p[2]));
            break;
        } else if p[1].is_empty() {
            selected = Some((true, p[2]));
        }
    }
    Ok(selected)
}

fn cgroup_mount(mounts: &str, v2: bool, job: &str) -> Result<(String, PathBuf), String> {
    let mut best: Option<(String, PathBuf)> = None;
    for l in mounts.lines() {
        let p: Vec<_> = l.split_whitespace().collect();
        let Some(dash) = p.iter().position(|x| *x == "-") else {
            continue;
        };
        if p.len() <= dash + 3 || p.len() < 6 {
            continue;
        }
        if v2 {
            if p[dash + 1] != "cgroup2" {
                continue;
            }
        } else if p[dash + 1] != "cgroup" || !p[dash + 3].split(',').any(|x| x == "memory") {
            continue;
        }
        let r = unescape(p[3]);
        let r = if r == "/" { String::new() } else { r };
        if job != r && !job.starts_with(&format!("{r}/")) {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| r.len() < b.len()) {
            best = Some((r, PathBuf::from(unescape(p[4]))));
        }
    }
    best.ok_or_else(|| "memory cgroup isn't mounted here".to_owned())
}

fn walk_cgroup(
    mut at: PathBuf,
    top: &Path,
    v2: bool,
    free: &mut i128,
    cap: &mut Option<i128>,
) -> Result<(), String> {
    let (max, held, cache) = if v2 {
        ("memory.max", "memory.current", "inactive_file")
    } else {
        (
            "memory.limit_in_bytes",
            "memory.usage_in_bytes",
            "total_inactive_file",
        )
    };
    loop {
        let file = at.join(max);
        if file
            .try_exists()
            .map_err(|e| format!("{}: {e}", file.display()))?
        {
            let limit = read(&file).map_err(|_| format!("{} can't be read", file.display()))?;
            if limit.trim() != "max" {
                let limit: i128 = limit
                    .trim()
                    .parse::<u64>()
                    .map(i128::from)
                    .map_err(|_| format!("{} can't be read", file.display()))?;
                if limit < 1i128 << 62 {
                    let remaining = (|| -> Result<i128, String> {
                        Ok(limit - number(&at.join(held))?
                            + field(&read(&at.join("memory.stat"))?, cache)?)
                    })()
                    .map_err(|_| {
                        format!("{} has a limit but doesn't say what it holds", at.display())
                    })?;
                    *free = (*free).min(remaining);
                    *cap = Some(cap.map_or(limit, |c| c.min(limit)));
                }
            }
        }
        if at == top {
            break;
        }
        if !at.pop() {
            return Err("cgroup ancestor escaped mount".to_owned());
        }
    }
    Ok(())
}

/// Applies every finite cgroup ancestor memory limit for the process described
/// by `cgroup_file` and `mountinfo_file` onto `(host_free, host_cap)`.
pub(super) fn apply_cgroup_limits(
    cgroup_file: &Path,
    mountinfo_file: &Path,
    mut free: i128,
    mut cap: Option<i128>,
) -> Result<(i128, Option<i128>), String> {
    let cg = read(cgroup_file).map_err(|_| "its cgroups couldn't be read".to_owned())?;
    let mounts = read(mountinfo_file).map_err(|_| "its cgroups couldn't be read".to_owned())?;
    let Some((v2, job)) = select_cgroup(&cg)? else {
        return Ok((free, cap));
    };
    let (r, top) = cgroup_mount(&mounts, v2, job)?;
    let rel = Path::new(job[r.len()..].trim_start_matches('/'));
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err("cgroup ancestor escaped mount".to_owned());
    }
    let at = top.join(rel);
    if !at.is_dir() {
        return Err(format!("memory cgroup isn't at {}", at.display()));
    }
    walk_cgroup(at, &top, v2, &mut free, &mut cap)?;
    Ok((free, cap))
}

/// Re-samples the calling peer's live cgroup memory headroom from
/// `<proc_root>/<peer_pid>/cgroup` and the coordinator's mountinfo (falling
/// back to `<proc_root>/<peer_pid>/mountinfo`). Fails closed when cgroups are
/// enabled on `<proc_root>` and the peer's cgroup cannot be read.
pub(super) fn peer_cgroup_room(
    proc_root: &Path,
    peer_pid: u32,
    host_free: i128,
    host_cap: Option<i128>,
) -> Result<Option<(i128, Option<i128>)>, String> {
    let peer_proc = proc_root.join(peer_pid.to_string());
    let peer_cgroup = peer_proc.join("cgroup");
    match peer_cgroup.try_exists() {
        Ok(false) => {
            if matches!(proc_root.join("self/cgroup").try_exists(), Ok(false)) {
                return Ok(None);
            }
            return Err("peer cgroups couldn't be read".to_owned());
        }
        Err(e) => return Err(format!("peer cgroups couldn't be read: {e}")),
        Ok(true) => {}
    }
    let self_mounts = proc_root.join("self/mountinfo");
    let mounts_path = if self_mounts.try_exists().unwrap_or(false) {
        self_mounts
    } else {
        peer_proc.join("mountinfo")
    };
    apply_cgroup_limits(&peer_cgroup, &mounts_path, host_free, host_cap).map(Some)
}

/// Available memory and effective memory ceiling (min of `MemTotal` and any
/// finite cgroup ancestor limit) from `meminfo` and a `/proc/<pid>` directory.
pub fn room_and_capacity_from(
    meminfo: &Path,
    proc_dir: &Path,
) -> Result<(i128, Option<i128>), String> {
    let (free, cap) = host_room_and_capacity_from(meminfo)?;
    let cgroup_file = proc_dir.join("cgroup");
    if !cgroup_file
        .try_exists()
        .map_err(|e| format!("{}: {e}", cgroup_file.display()))?
    {
        return Ok((free, cap));
    }
    apply_cgroup_limits(&cgroup_file, &proc_dir.join("mountinfo"), free, cap)
}
