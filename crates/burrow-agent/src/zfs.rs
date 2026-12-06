//! What a sandbox is in ZFS, read from ZFS itself: its dataset under
//! burrow.agents.dataset (its clone of the data dataset inside it) and the
//! snapshot of the data dataset that clone came from, `@agent-ID`.
//!
//! A sandbox exists once its `project` is written, last of its record
//! ([`crate::sandbox`]), but `agent new` makes its snapshot, dataset and
//! clone before that, and a delete destroys them one after the other: a
//! make or a delete that dies halfway leaves something in ZFS that no
//! sandbox claims. So `agent gc` lists ZFS ([`sweep`]) and destroys what no
//! sandbox claims and no VM runs on, and a delete un-claims first
//! ([`teardown`]), so whatever it leaves is the sweep's.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;

use crate::admission::{UnitState, unit_state};
use crate::sandbox::{self, PROJECT, Sandbox};
use crate::{Agent, Config, shown};

/// Seconds after it was made that something of a sandbox's in ZFS may go
/// unclaimed before gc destroys it: far past the seconds `agent new` takes
/// from its snapshot to its `project`, so no make under way loses it.
pub const GRACE: i64 = 3600;

/// Whether `id` is one `agent new` makes: a project's slug
/// ([`crate::path::slug`]), a dash and its number.
pub fn made_id(id: &str) -> bool {
    let Some((slug, n)) = id.rsplit_once('-') else {
        return false;
    };
    !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
        && slug.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Sandbox `id`'s dataset, its clone inside it.
pub(crate) fn dataset_name(cfg: &Config, id: &str) -> String {
    format!("{}/{id}", cfg.dataset)
}

/// The snapshot of the data dataset sandbox `id`'s clone came from.
pub(crate) fn snapshot_name(cfg: &Config, id: &str) -> String {
    format!("{}@agent-{id}", cfg.data_dataset)
}

/// Sandbox `id` deleted: first its `project`, so that whatever fails after
/// leaves only what no sandbox claims, which [`sweep`] finds in ZFS and
/// finishes; then its dataset and its snapshot, those of them `dataset` and
/// `snapshot` say are there. Whoever calls has saved its work.
pub(crate) fn teardown(
    agent: &Agent,
    id: &str,
    dataset: bool,
    snapshot: bool,
) -> Result<(), String> {
    let project = agent.cfg.root.join(id).join(PROJECT);
    let unclaimed = match fs::remove_file(&project) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(format!("{}: {e}", project.display())),
        _ => Ok(()),
    };
    let destroyed = destroy(agent, id, dataset, snapshot);
    match (unclaimed, destroyed) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(a), Err(b)) => Err(format!("{a}; {b}")),
    }
}

/// Destroys sandbox `id`'s dataset (its clone with it) when `dataset`, then
/// the snapshot its clone came from when `snapshot`: each tried whatever
/// the other did, since a dataset that's gone already is no reason to keep
/// its snapshot. Never with a snapshot's dependents (`-R`): a clone of it
/// that isn't the sandbox's keeps it.
fn destroy(agent: &Agent, id: &str, dataset: bool, snapshot: bool) -> Result<(), String> {
    let cfg = agent.cfg;
    let mut failed = Vec::new();
    if dataset && let Err(e) = agent.run("zfs", &["destroy", "-r", &dataset_name(cfg, id)]) {
        failed.push(e);
    }
    if snapshot && let Err(e) = agent.run("zfs", &["destroy", &snapshot_name(cfg, id)]) {
        failed.push(e);
    }
    // zfs usually removes the dataset's mountpoint itself.
    let dir = cfg.root.join(id);
    if dataset
        && failed.is_empty()
        && dir.is_dir()
        && let Err(e) = fs::remove_dir(&dir)
    {
        failed.push(format!("{}: {e}", dir.display()));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// A sandbox's dataset, as `zfs list` says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dataset {
    pub id: String,
    /// When it was made, in seconds since the epoch.
    pub creation: i64,
    pub mounted: bool,
    pub mountpoint: PathBuf,
}

/// The snapshot of the data dataset a sandbox's clone came from, as `zfs
/// list` says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub id: String,
    pub creation: i64,
}

/// What ZFS holds of the sandboxes: each dataset directly under
/// burrow.agents.dataset, and each `@agent-ID` snapshot of the data
/// dataset, whose id is one `agent new` makes ([`made_id`]). Anything else
/// there is nobody's here. A `zfs list` that fails is an error, never an
/// empty list.
pub fn list(agent: &Agent) -> Result<(Vec<Dataset>, Vec<Snapshot>), String> {
    let cfg = agent.cfg;
    let datasets = said(
        agent,
        &[
            "list",
            "-H",
            "-p",
            "-o",
            "name,creation,mounted,mountpoint",
            "-t",
            "filesystem",
            "-d",
            "1",
            &cfg.dataset,
        ],
    )?;
    let snapshots = said(
        agent,
        &[
            "list",
            "-H",
            "-p",
            "-o",
            "name,creation",
            "-t",
            "snapshot",
            "-d",
            "1",
            &cfg.data_dataset,
        ],
    )?;
    Ok((datasets_in(cfg, &datasets)?, snapshots_in(cfg, &snapshots)?))
}

/// What `zfs ARGS` prints, once it succeeds.
fn said(agent: &Agent, args: &[&str]) -> Result<String, String> {
    let out = agent
        .command("zfs")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("zfs: {e}"))?;
    if !out.status.success() {
        return Err(format!("{} failed ({})", shown("zfs", args), out.status));
    }
    String::from_utf8(out.stdout)
        .map_err(|_| format!("{} said what isn't UTF-8", shown("zfs", args)))
}

fn creation(name: &str, at: &str) -> Result<i64, String> {
    at.parse()
        .map_err(|_| format!("zfs list: {name}: not a creation time: {at:?}"))
}

fn datasets_in(cfg: &Config, listed: &str) -> Result<Vec<Dataset>, String> {
    let under = format!("{}/", cfg.dataset);
    let mut out = Vec::new();
    for line in listed.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, made, mounted, mountpoint] = fields[..] else {
            return Err(format!(
                "zfs list: {line:?} isn't a name, a creation, mounted and a mountpoint"
            ));
        };
        let Some(id) = name.strip_prefix(&under).filter(|id| made_id(id)) else {
            continue;
        };
        out.push(Dataset {
            id: id.to_owned(),
            creation: creation(name, made)?,
            mounted: mounted == "yes",
            mountpoint: PathBuf::from(mountpoint),
        });
    }
    Ok(out)
}

fn snapshots_in(cfg: &Config, listed: &str) -> Result<Vec<Snapshot>, String> {
    let ours = format!("{}@agent-", cfg.data_dataset);
    let mut out = Vec::new();
    for line in listed.lines() {
        let Some((name, made)) = line.split_once('\t') else {
            return Err(format!("zfs list: {line:?} isn't a name and a creation"));
        };
        let Some(id) = name.strip_prefix(&ours).filter(|id| made_id(id)) else {
            continue;
        };
        out.push(Snapshot {
            id: id.to_owned(),
            creation: creation(name, made)?,
        });
    }
    Ok(out)
}

/// Something of sandbox `id`'s that nothing claims, to destroy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub id: String,
    pub dataset: bool,
    pub snapshot: bool,
}

/// Of what ZFS holds of the sandboxes, what to destroy at `now`: each
/// dataset and snapshot no sandbox's `project` claims (`claimed`), made
/// more than [`GRACE`] before. A dataset not mounted where its sandbox's
/// directory is has nothing to look in, so nobody can say it isn't a
/// sandbox's: it's kept, and said. A snapshot is kept while its dataset is.
pub fn orphans(
    cfg: &Config,
    datasets: &[Dataset],
    snapshots: &[Snapshot],
    claimed: &dyn Fn(&str) -> bool,
    now: i64,
) -> (Vec<Orphan>, Vec<String>) {
    let old = |made: i64| now.saturating_sub(made) > GRACE;
    let mut gone: BTreeMap<&str, Orphan> = BTreeMap::new();
    let mut kept = BTreeSet::new();
    let mut notes = Vec::new();
    for d in datasets {
        let home = cfg.root.join(&d.id);
        if claimed(&d.id) || !old(d.creation) {
            kept.insert(d.id.as_str());
        } else if !d.mounted || d.mountpoint != home {
            notes.push(format!(
                "{}: not mounted at {}, so whether a sandbox claims it can't be told; left as it is",
                dataset_name(cfg, &d.id),
                home.display()
            ));
            kept.insert(d.id.as_str());
        } else {
            gone.insert(
                d.id.as_str(),
                Orphan {
                    id: d.id.clone(),
                    dataset: true,
                    snapshot: false,
                },
            );
        }
    }
    for s in snapshots {
        if claimed(&s.id) || kept.contains(s.id.as_str()) || !old(s.creation) {
            continue;
        }
        gone.entry(s.id.as_str())
            .or_insert_with(|| Orphan {
                id: s.id.clone(),
                dataset: false,
                snapshot: false,
            })
            .snapshot = true;
    }
    (gone.into_values().collect(), notes)
}

/// What a make or a delete that died halfway left in ZFS, destroyed
/// ([`orphans`] of [`list`] at `now`). Each is looked at again just before
/// it goes, so one a make has claimed since the listing is kept, and so is
/// one whose VM's unit isn't stopped, or can't be seen to be.
pub fn sweep(agent: &Agent, now: i64) -> Result<(), String> {
    let cfg = agent.cfg;
    let (datasets, snapshots) = list(agent)?;
    let claimed = |id: &str| Sandbox::find(cfg, id).is_ok();
    let (gone, notes) = orphans(cfg, &datasets, &snapshots, &claimed, now);
    for note in notes {
        eprintln!("agent: {note}");
    }
    let mut failed = 0;
    for o in gone {
        if claimed(&o.id) {
            continue;
        }
        match unit_state(agent, &sandbox::unit(&o.id)) {
            Ok(UnitState::Inactive) => {}
            Ok(_) => {
                eprintln!(
                    "agent: {}: no sandbox claims it, but its VM's unit isn't stopped; left as it is",
                    o.id
                );
                continue;
            }
            Err(e) => {
                eprintln!("agent: {}: {e}; left as it is", o.id);
                failed += 1;
                continue;
            }
        }
        let what = match (o.dataset, o.snapshot) {
            (true, true) => "dataset and snapshot",
            (true, false) => "dataset",
            _ => "snapshot",
        };
        println!("{}: no sandbox claims its {what}; destroying it", o.id);
        if let Err(e) = destroy(agent, &o.id, o.dataset, o.snapshot) {
            eprintln!("agent: {}: {e}", o.id);
            failed += 1;
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(format!(
            "{failed} left in ZFS that no sandbox claims couldn't be destroyed, or seen to be safe to"
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::new::tests::config;
    use crate::new::{Ask, clone_guarded, make};
    use std::path::Path;

    /// A ZFS that keeps what it holds in a file, a row each (kind, name,
    /// creation, mounted, mountpoint, origin), mounts a dataset under the
    /// sandboxes' root as a directory there, and fails any command line
    /// its fail file lists. A snapshot with a clone, or a dataset with
    /// children, isn't destroyed without -r.
    const ZFS: &str = r#"#!/bin/sh
db='@DB@'; log='@LOG@'; fail='@FAIL@'; root='@ROOT@'; ds='rpool/agents'
T='	'
printf '%s\n' "$*" >> "$log"
if [ -f "$fail" ] && grep -qxF -- "$*" "$fail"; then echo "zfs: failed: $*" >&2; exit 1; fi
touch "$db"
mp() { case "$1" in "$ds"/*) printf '%s/%s' "$root" "${1#"$ds"/}" ;; *) printf '%s' - ;; esac; }
has() { while IFS="$T" read -r k n c m p o; do [ "$n" = "$1" ] && return 0; done < "$db"; return 1; }
add() { printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$(date +%s)" "$3" "$4" "$5" >> "$db"; }
case "$1" in
snapshot) has "$2" && exit 1; add snap "$2" - - - ;;
create) has "$2" && exit 1; m=$(mp "$2"); mkdir -p "$m"; add fs "$2" yes "$m" - ;;
clone) has "$3" && exit 1; has "$2" || exit 1; m=$(mp "$3"); mkdir -p "$m"; add fs "$3" yes "$m" "$2" ;;
destroy)
  if [ "$2" = -r ]; then n=$3; else n=$2; fi
  has "$n" || { echo "cannot open '$n': dataset does not exist" >&2; exit 1; }
  : > "$db.new"
  while IFS="$T" read -r k x c m p o; do
    case "$x" in
    "$n") ;;
    "$n"/*|"$n"@*) [ "$2" = -r ] || { echo "cannot destroy '$n': it has children" >&2; exit 1; } ;;
    *) [ "$o" = "$n" ] && { echo "cannot destroy '$n': snapshot has dependent clones" >&2; exit 1; }
       printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$k" "$x" "$c" "$m" "$p" "$o" >> "$db.new" ;;
    esac
  done < "$db"
  mv "$db.new" "$db"
  m=$(mp "$n"); [ "$m" = - ] || rm -rf "$m" ;;
list)
  for a in "$@"; do last=$a; done
  case "$*" in *"-t snapshot"*) t=snap ;; *) t=fs ;; esac
  while IFS="$T" read -r k n c m p o; do
    [ "$k" = "$t" ] || continue
    if [ "$t" = snap ]; then
      case "$n" in "$last"@*) printf '%s\t%s\n' "$n" "$c" ;; esac
    else
      case "$n" in "$last"|"$last"/*) r=${n#"$last"}; r=${r#/}
        case "$r" in */*) ;; *) printf '%s\t%s\t%s\t%s\n' "$n" "$c" "$m" "$p" ;; esac ;; esac
    fi
  done < "$db" ;;
*) exit 2 ;;
esac
"#;

    /// What each sandbox's directory holds, a line each (`ID:FILE...`),
    /// noted by a fake command each time it runs.
    const NOTE: &str = r#"for d in '@ROOT@'/*/; do [ -d "$d" ] || continue
  printf '%s:%s\n' "$(basename "$d")" "$(ls -1 "$d" | tr '\n' ' ')"; done >> '@SEEN@'
"#;

    /// systemd, which says a unit is up when its up file lists it, and
    /// can't be reached while its down file is there. It starts nothing.
    const SYSTEMCTL: &str = r#"[ -f '@DOWN@' ] && { echo "systemctl: no bus" >&2; exit 1; }
case "$1" in
show) if [ -f '@UP@' ] && grep -qxF -- "$6" '@UP@'; then echo active; else echo inactive; fi ;;
start) exit 1 ;;
esac
"#;

    /// `install`, as far as `agent new` uses it: directories, or a file.
    const INSTALL: &str = r#"d=
while [ $# -gt 0 ]; do case "$1" in -d) d=1; shift ;; -m|-o|-g) shift 2 ;; *) break ;; esac; done
if [ -n "$d" ]; then mkdir -p "$@"; else : > "$2"; fi
"#;

    pub(crate) struct Fake {
        db: PathBuf,
        log: PathBuf,
        fail: PathBuf,
        bin: PathBuf,
        root: PathBuf,
        seen: PathBuf,
        up: PathBuf,
        down: PathBuf,
    }

    impl Fake {
        /// The fake ZFS in `dir`, first on `cfg`'s path.
        pub(crate) fn new(dir: &Path, cfg: &mut Config) -> Fake {
            let bin = dir.join("bin");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&cfg.root).unwrap();
            let fake = Fake {
                db: dir.join("zfs.tsv"),
                log: dir.join("zfs.log"),
                fail: dir.join("zfs.fail"),
                bin: bin.clone(),
                root: cfg.root.clone(),
                seen: dir.join("seen"),
                up: dir.join("units.up"),
                down: dir.join("systemd.down"),
            };
            let script = ZFS
                .replace("@DB@", &fake.db.display().to_string())
                .replace("@LOG@", &fake.log.display().to_string())
                .replace("@FAIL@", &fake.fail.display().to_string())
                .replace("@ROOT@", &cfg.root.display().to_string());
            burrow_test::executable(bin.join("zfs"), script);
            let systemctl = SYSTEMCTL
                .replace("@UP@", &fake.up.display().to_string())
                .replace("@DOWN@", &fake.down.display().to_string());
            fake.noting("systemctl", &systemctl);
            cfg.path = bin.display().to_string();
            fake.plant(
                "fs",
                "rpool/agents",
                1,
                "yes",
                &cfg.root.display().to_string(),
            );
            fake
        }

        /// What it holds, made at `creation`, as nothing here made it.
        pub(crate) fn plant(&self, kind: &str, name: &str, creation: i64, mounted: &str, at: &str) {
            let mut rows = fs::read_to_string(&self.db).unwrap_or_default();
            rows += &format!("{kind}\t{name}\t{creation}\t{mounted}\t{at}\t-\n");
            fs::write(&self.db, rows).unwrap();
        }

        /// Every name it holds.
        pub(crate) fn names(&self) -> BTreeSet<String> {
            fs::read_to_string(&self.db)
                .unwrap_or_default()
                .lines()
                .map(|l| l.split('\t').nth(1).unwrap().to_owned())
                .collect()
        }

        /// The command lines it was given that destroyed something, since
        /// the last time this was asked.
        pub(crate) fn destroyed(&self) -> Vec<String> {
            let said = fs::read_to_string(&self.log).unwrap_or_default();
            let _ = fs::remove_file(&self.log);
            said.lines()
                .filter(|l| l.starts_with("destroy"))
                .map(str::to_owned)
                .collect()
        }

        pub(crate) fn failing(&self, lines: &[&str]) {
            fs::write(&self.fail, lines.join("\n") + "\n").unwrap();
        }

        /// `prog` on its path, which notes what each sandbox's directory
        /// holds, then runs `then`.
        pub(crate) fn noting(&self, prog: &str, then: &str) {
            let note = NOTE
                .replace("@ROOT@", &self.root.display().to_string())
                .replace("@SEEN@", &self.seen.display().to_string());
            burrow_test::executable(self.bin.join(prog), format!("#!/bin/sh\n{note}{then}"));
        }

        /// What sandbox `id`'s directory held each time a noting command
        /// ran.
        pub(crate) fn held(&self, id: &str) -> Vec<BTreeSet<String>> {
            fs::read_to_string(&self.seen)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.split_once(':'))
                .filter(|(at, _)| *at == id)
                .map(|(_, files)| files.split_whitespace().map(str::to_owned).collect())
                .collect()
        }

        /// The units systemd says are up.
        pub(crate) fn up(&self, units: &[&str]) {
            fs::write(&self.up, units.join("\n") + "\n").unwrap();
        }

        /// Whether systemd can be reached.
        pub(crate) fn systemd(&self, reachable: bool) {
            if reachable {
                let _ = fs::remove_file(&self.down);
            } else {
                fs::write(&self.down, "").unwrap();
            }
        }
    }

    /// That each time the sandbox's directory had its project, all of
    /// `record` was beside it, and that it was seen with `before` and no
    /// project: what a make killed anywhere leaves is a sandbox whole, or
    /// no claim.
    fn claimed_last(held: &[BTreeSet<String>], record: &[&str], before: &[&str]) {
        let has = |h: &BTreeSet<String>, f: &str| h.contains(f);
        for h in held.iter().filter(|h| has(h, PROJECT)) {
            for f in record {
                assert!(has(h, f), "claimed without its {f}: {h:?}");
            }
        }
        assert!(
            held.iter()
                .any(|h| !has(h, PROJECT) && before.iter().all(|f| has(h, f))),
            "its project wasn't written after {before:?}: {held:?}"
        );
    }

    /// Room for a VM, and a home to make one from.
    fn admitted(dir: &Path, cfg: &mut Config) -> PathBuf {
        cfg.max_memory = Some(16_384);
        cfg.home = dir.join("home");
        fs::create_dir_all(&cfg.home).unwrap();
        let meminfo = dir.join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 58720256 kB\n",
        )
        .unwrap();
        meminfo
    }

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A sandbox as `agent new` leaves one: its clone, then what gc keeps
    /// it by, then its project.
    fn sandbox(agent: &Agent, project: &str) -> String {
        let made = clone_guarded(agent, project).unwrap();
        crate::write_line(&made.dir.join(sandbox::TTL_DAYS), "7").unwrap();
        crate::touch(&made.dir.join(sandbox::LAST_USED)).unwrap();
        crate::write_line(&made.dir.join(PROJECT), project).unwrap();
        made.disarm().1
    }

    #[test]
    fn an_id_is_one_new_makes() {
        for id in ["web-1", "agent-12", "my-site-3", "a1-b2-30"] {
            assert!(made_id(id), "{id}");
        }
        for id in [
            "", "web", "web-", "-1", "web--1", "Web-1", "web-1a", "a/b-1", "web_x-1", "..-1",
        ] {
            assert!(!made_id(id), "{id}");
        }
    }

    #[test]
    fn only_what_nothing_claims_goes_once_its_grace_is_past() {
        let cfg = config(Path::new("/x"));
        let mounted = |id: &str, creation: i64| Dataset {
            id: id.into(),
            creation,
            mounted: true,
            mountpoint: cfg.root.join(id),
        };
        let snap = |id: &str, creation: i64| Snapshot {
            id: id.into(),
            creation,
        };
        let now = 1_000_000;
        let datasets = [
            mounted("old-1", now - GRACE - 1),
            mounted("edge-2", now - GRACE),
            mounted("mine-3", 0),
            Dataset {
                mounted: false,
                ..mounted("gone-4", 0)
            },
            Dataset {
                mountpoint: "/elsewhere".into(),
                ..mounted("moved-5", 0)
            },
        ];
        let snapshots = [
            snap("old-1", now - GRACE - 5),
            snap("edge-2", now - GRACE - 5),
            snap("mine-3", 0),
            snap("gone-4", 0),
            snap("moved-5", 0),
            snap("half-6", now - GRACE - 1),
            snap("new-7", now - GRACE),
        ];
        let claimed = |id: &str| id == "mine-3";
        let (gone, notes) = orphans(&cfg, &datasets, &snapshots, &claimed, now);
        assert_eq!(
            gone,
            [
                Orphan {
                    id: "half-6".into(),
                    dataset: false,
                    snapshot: true
                },
                Orphan {
                    id: "old-1".into(),
                    dataset: true,
                    snapshot: true
                },
            ]
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].starts_with("rpool/agents/gone-4: not mounted at /x/agents/gone-4"));
        assert!(notes[1].starts_with("rpool/agents/moved-5: not mounted at /x/agents/moved-5"));
    }

    #[test]
    fn zfs_listings_are_read_for_sandboxes_alone() {
        let cfg = config(Path::new("/x"));
        let datasets = datasets_in(
            &cfg,
            "rpool/agents\t1\tyes\t/x/agents\n\
             rpool/agents/web-1\t5\tyes\t/x/agents/web-1\n\
             rpool/agents/notes\t5\tyes\t/x/agents/notes\n\
             rpool/agents/web-2\t6\tno\tnone\n",
        )
        .unwrap();
        assert_eq!(
            datasets,
            [
                Dataset {
                    id: "web-1".into(),
                    creation: 5,
                    mounted: true,
                    mountpoint: "/x/agents/web-1".into()
                },
                Dataset {
                    id: "web-2".into(),
                    creation: 6,
                    mounted: false,
                    mountpoint: "none".into()
                },
            ]
        );
        let snapshots = snapshots_in(
            &cfg,
            "rpool/safe/data@autosnap_2026-12-01_00:00:00_hourly\t3\n\
             rpool/safe/data@agent-web-1\t4\n\
             rpool/safe/data@agent-x\t4\n",
        )
        .unwrap();
        assert_eq!(
            snapshots,
            [Snapshot {
                id: "web-1".into(),
                creation: 4
            }]
        );
        assert!(datasets_in(&cfg, "rpool/agents/web-1\t5\n").is_err());
        assert!(datasets_in(&cfg, "rpool/agents/web-1\tsoon\tyes\t/x/agents/web-1\n").is_err());
        assert!(snapshots_in(&cfg, "rpool/safe/data@agent-web-1\n").is_err());
    }

    #[test]
    fn a_make_that_dies_after_its_clone_leaves_what_gc_destroys() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        // Setup fails right after the clone, and the rollback's destroys
        // fail too: what a make killed there leaves, which nothing claims.
        burrow_test::executable(dir.path().join("bin/chown"), "#!/bin/sh\nexit 1\n");
        zfs.failing(&[
            "destroy -r rpool/agents/web-1",
            "destroy rpool/safe/data@agent-web-1",
        ]);
        let meminfo = admitted(dir.path(), &mut cfg);
        let mut agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        agent.meminfo_override = Some(meminfo);
        let ask = Ask {
            project: "web".into(),
            withs: Vec::new(),
            open: false,
            engine: "other".into(),
        };
        assert!(make(&agent, &ask).is_err());
        fs::remove_file(&zfs.fail).unwrap();
        assert!(Sandbox::find(&cfg, "web-1").is_err());
        let left = names(&[
            "rpool/agents/web-1",
            "rpool/agents/web-1/data",
            "rpool/safe/data@agent-web-1",
        ]);
        assert!(zfs.names().is_superset(&left), "{:?}", zfs.names());
        zfs.destroyed();

        // Beside it: a sandbox, and what isn't a sandbox's at all.
        assert_eq!(sandbox(&agent, "web"), "web-2");
        let root = cfg.root.display().to_string();
        zfs.plant(
            "fs",
            "rpool/agents/scratch",
            1,
            "yes",
            &format!("{root}/scratch"),
        );
        zfs.plant(
            "fs",
            "rpool/agents/web-9",
            1,
            "no",
            &format!("{root}/web-9"),
        );
        zfs.plant("snap", "rpool/safe/data@agent-web-9", 1, "-", "-");
        zfs.plant(
            "snap",
            "rpool/safe/data@autosnap_2026-12-01_00:00:00_hourly",
            1,
            "-",
            "-",
        );
        zfs.plant("snap", "rpool/safe/data@agent-notes", 1, "-", "-");
        let all = zfs.names();

        // Within its grace, a make could still be under way: it stays.
        let now = crate::now() as i64;
        sweep(&agent, now).unwrap();
        assert_eq!(zfs.destroyed(), Vec::<String>::new());
        assert_eq!(zfs.names(), all);

        // Past it, it goes, dataset first; and one made since stays.
        let later = now + GRACE + 5;
        zfs.plant(
            "fs",
            "rpool/agents/web-8",
            later - 10,
            "yes",
            &format!("{root}/web-8"),
        );
        fs::create_dir_all(cfg.root.join("web-8")).unwrap();
        sweep(&agent, later).unwrap();
        assert_eq!(
            zfs.destroyed(),
            [
                "destroy -r rpool/agents/web-1",
                "destroy rpool/safe/data@agent-web-1"
            ]
        );
        let mut kept = all;
        kept.retain(|n| !left.contains(n));
        kept.insert("rpool/agents/web-8".into());
        assert_eq!(zfs.names(), kept);
        assert!(!cfg.root.join("web-1").exists());
        assert!(Sandbox::find(&cfg, "web-2").is_ok());
    }

    #[test]
    fn a_rollback_that_fails_after_the_project_leaves_it_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        // A plugin's workspace fails after its project, which it found the
        // sandbox by: no clone of the project is where it looks.
        zfs.noting("chown", "");
        zfs.failing(&["destroy -r rpool/agents/web-1"]);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        let call = dir.path().join("call");
        fs::create_dir(&call).unwrap();
        let ws = crate::plugin::render::Workspace {
            project: "web".into(),
            mount: "/src/web".into(),
            workdir: "/src/web".into(),
        };
        let Err(err) = crate::plugin::workspace::make(&agent, &call, "other", &ws, false) else {
            panic!("made");
        };
        assert!(err.contains("data/dev/src/web"), "{err}");
        let record = [sandbox::PLUGIN, sandbox::TTL_DAYS, sandbox::LAST_USED];
        claimed_last(&zfs.held("web-1"), &record, &record);
        fs::remove_file(&zfs.fail).unwrap();
        assert!(cfg.root.join("web-1").is_dir());
        assert!(Sandbox::find(&cfg, "web-1").is_err(), "still claimed");
        zfs.destroyed();
        sweep(&agent, crate::now() as i64 + GRACE + 5).unwrap();
        assert_eq!(
            zfs.destroyed(),
            [
                "destroy -r rpool/agents/web-1",
                "destroy rpool/safe/data@agent-web-1"
            ]
        );
        assert_eq!(zfs.names(), names(&["rpool/agents"]));
    }

    #[test]
    fn a_make_claims_its_sandbox_last_of_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        zfs.noting("chown", "");
        zfs.noting("install", INSTALL);
        let meminfo = admitted(dir.path(), &mut cfg);
        let mut agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        agent.meminfo_override = Some(meminfo);
        let ask = Ask {
            project: "web".into(),
            withs: Vec::new(),
            open: false,
            engine: "other".into(),
        };
        // It gets as far as its VM's start, which this systemd refuses.
        let err = make(&agent, &ask).unwrap_err();
        assert!(
            err.contains("systemctl start microvm@web-1.service"),
            "{err}"
        );
        use sandbox::{CID, ENGINE, LAST_USED, MOUNTS, NET, QEMU_ARGS, SHARES, TTL_DAYS};
        let before = [CID, NET, ENGINE, TTL_DAYS, LAST_USED, SHARES, MOUNTS];
        let mut record = before.to_vec();
        record.extend(["current", QEMU_ARGS]);
        let held = zfs.held("web-1");
        claimed_last(&held, &record, &before);
        assert!(held.iter().any(|h| h.contains(PROJECT)), "{held:?}");
        assert_eq!(zfs.names(), names(&["rpool/agents"]));
    }

    #[test]
    fn a_project_without_what_gc_keeps_it_by_is_the_sweeps() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        assert_eq!(sandbox(&agent, "web"), "web-1");
        // What a make that wrote its project first left, killed before it
        // wrote the days to live and last use gc keeps a sandbox by; and
        // one killed as it wrote its project, without that write whole.
        let (ttl, used) = (sandbox::TTL_DAYS, sandbox::LAST_USED);
        for (id, wrote, project) in [
            ("web-2", &[][..], "web\n"),
            ("web-3", &[ttl][..], "web\n"),
            ("web-4", &[][..], "web\n"),
            ("web-5", &[ttl, used][..], ""),
        ] {
            let made = clone_guarded(&agent, "web").unwrap();
            for f in wrote {
                crate::write_line(&made.dir.join(f), "7").unwrap();
            }
            fs::write(made.dir.join(PROJECT), project).unwrap();
            assert_eq!(made.disarm().1, id);
        }
        // And web-4's VM is up, though nothing could have started it.
        zfs.up(&["microvm@web-4.service"]);
        // gc sees to each sandbox (main.rs): none of these is one.
        let ids: Vec<String> = Sandbox::all(&cfg).into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["web-1"]);
        let all = zfs.names();

        let now = crate::now() as i64;
        sweep(&agent, now).unwrap();
        assert_eq!(zfs.destroyed(), Vec::<String>::new());

        // Past their grace, but systemd can't say what runs: nothing goes.
        let later = now + GRACE + 5;
        zfs.systemd(false);
        let err = sweep(&agent, later).unwrap_err();
        assert!(err.contains("4 left in ZFS"), "{err}");
        assert_eq!(zfs.destroyed(), Vec::<String>::new());
        assert_eq!(zfs.names(), all);

        zfs.systemd(true);
        sweep(&agent, later).unwrap();
        assert_eq!(
            zfs.destroyed(),
            [
                "destroy -r rpool/agents/web-2",
                "destroy rpool/safe/data@agent-web-2",
                "destroy -r rpool/agents/web-3",
                "destroy rpool/safe/data@agent-web-3",
                "destroy -r rpool/agents/web-5",
                "destroy rpool/safe/data@agent-web-5",
            ]
        );
        assert_eq!(
            zfs.names(),
            names(&[
                "rpool/agents",
                "rpool/agents/web-1",
                "rpool/agents/web-1/data",
                "rpool/safe/data@agent-web-1",
                "rpool/agents/web-4",
                "rpool/agents/web-4/data",
                "rpool/safe/data@agent-web-4",
            ])
        );
        assert!(Sandbox::find(&cfg, "web-1").is_ok());
        for gone in ["web-2", "web-3", "web-5"] {
            assert!(!cfg.root.join(gone).exists(), "{gone}");
        }
    }

    #[test]
    fn a_delete_that_stops_halfway_is_finished_by_gc() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        for project in ["web", "web", "web"] {
            sandbox(&agent, project);
        }
        // Its snapshot won't go (held, say, by a send): the sandbox is gone
        // and its snapshot isn't, which no listing of sandboxes finds.
        zfs.failing(&["destroy rpool/safe/data@agent-web-1"]);
        let sb = Sandbox::find(&cfg, "web-1").unwrap();
        assert!(sb.destroy(&agent).is_err());
        assert!(Sandbox::find(&cfg, "web-1").is_err());
        // Its dataset won't go (busy): unclaimed first, so it's the sweep's.
        zfs.failing(&["destroy -r rpool/agents/web-2"]);
        let sb = Sandbox::find(&cfg, "web-2").unwrap();
        assert!(sb.destroy(&agent).is_err());
        assert!(Sandbox::find(&cfg, "web-2").is_err());
        fs::remove_file(&zfs.fail).unwrap();
        // One that goes whole leaves nothing.
        Sandbox::find(&cfg, "web-3")
            .unwrap()
            .destroy(&agent)
            .unwrap();
        assert!(!cfg.root.join("web-3").exists());
        zfs.destroyed();

        sweep(&agent, crate::now() as i64 + GRACE + 5).unwrap();
        assert_eq!(
            zfs.destroyed(),
            [
                "destroy rpool/safe/data@agent-web-1",
                "destroy -r rpool/agents/web-2",
                "destroy rpool/safe/data@agent-web-2",
            ]
        );
        assert_eq!(zfs.names(), names(&["rpool/agents"]));
    }

    #[test]
    fn a_listing_that_fails_destroys_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let zfs = Fake::new(dir.path(), &mut cfg);
        zfs.plant("snap", "rpool/safe/data@agent-web-1", 1, "-", "-");
        zfs.failing(&["list -H -p -o name,creation -t snapshot -d 1 rpool/safe/data"]);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        let err = sweep(&agent, crate::now() as i64).unwrap_err();
        assert!(err.contains("zfs list"), "{err}");
        assert_eq!(zfs.destroyed(), Vec::<String>::new());
    }
}
