//! One credential-checked local socket. Only the server assigns timestamps,
//! event kinds and anonymous cache slots. Each sampler runs as its cache user.
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::process::Command;
use std::{fs, io};

use burrow_process::telemetry::Event;
use burrow_stats::{DAY, Result, now};
use nix::unistd::User;
use rusqlite::{Connection, params};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg, sockopt};
use serde_json::Value;

use super::{Config, bounded, program, status};

pub fn cache(cfg: &Config) -> Result<()> {
    let event = read_cache(cfg).unwrap_or(Event::CacheUnavailable);
    event.send_to(&cfg.socket)?;
    Ok(())
}

fn read_cache(cfg: &Config) -> Result<Event> {
    let path = std::env::var_os("SCCACHE_SERVER_UDS").ok_or("missing socket")?;
    let epoch = || -> io::Result<i64> {
        let stat = fs::metadata(&path)?;
        Ok(stat.ctime() * 1_000_000_000 + stat.ctime_nsec())
    };
    let before = epoch()?;
    let mut cmd = Command::new(program(&cfg.sccache)?);
    cmd.args(["--show-stats", "--stats-format=json"]);
    let info: Value = serde_json::from_slice(&bounded(&mut cmd, 5, 256 * 1024)?)?;
    if epoch()? != before {
        return Err("cache restarted".into());
    }
    snapshot(&info, before)
}

fn snapshot(info: &Value, epoch: i64) -> Result<Event> {
    // sccache also returns success and synthetic zeroes for an absent daemon.
    if !info["effective_cache_mode"].is_string() {
        return Err("no live cache".into());
    }
    let count = |key: &str| -> Result<u64> {
        info["stats"][key]["counts"]
            .as_object()
            .ok_or("missing counts")?
            .values()
            .try_fold(0_u64, |sum, n| sum.checked_add(n.as_u64()?))
            .ok_or_else(|| "invalid counts".into())
    };
    Ok(Event::Cache {
        epoch,
        hits: count("cache_hits")?,
        misses: count("cache_misses")?,
        evictions: info["evictions"].as_u64().ok_or("missing evictions")?,
        bytes: info["cache_size"].as_u64(),
        capacity: info["max_cache_size"].as_u64().ok_or("missing capacity")?,
    })
}

pub fn listen(db: &Connection, cfg: &Config) -> Result<()> {
    let users = cfg
        .users
        .iter()
        .map(|name| -> Result<u32> {
            Ok(User::from_name(name)?.ok_or("missing user")?.uid.as_raw())
        })
        .collect::<Result<Vec<_>>>()?;
    let socket = bind(&cfg.socket)?;
    // On a live activation the timers can already be due. Let systemd start
    // the cache samplers only once they can send to the credentialed socket.
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET") {
        let addr = match path.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(path)?,
        };
        UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    }
    let mut last = vec![(0, 0); users.len() + 1];
    loop {
        let Some((uid, event)) = receive(&socket)? else {
            continue;
        };
        let slot = users.iter().position(|u| *u == uid);
        if slot.is_none() && uid != 0 {
            continue;
        }
        // A noisy runner cannot fill the database or another user's quota.
        let (minute, count) = &mut last[slot.unwrap_or(users.len())];
        let at = now();
        if *minute != at / 60_000 {
            *minute = at / 60_000;
            *count = 0;
        }
        if *count < 60 {
            *count += 1;
            record(
                db,
                at,
                slot.filter(|s| *s < cfg.cache_slots),
                uid == 0,
                event,
            )?;
        }
    }
}

fn bind(path: &Path) -> Result<UnixDatagram> {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    let socket = UnixDatagram::bind(path)?;
    sockopt::set_socket_passcred(&socket, true)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o622))?;
    Ok(socket)
}

fn receive(socket: &UnixDatagram) -> Result<Option<(u32, Event)>> {
    let mut data = [0; 512];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmCredentials(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut data)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let uid = control.drain().find_map(|c| match c {
        RecvAncillaryMessage::ScmCredentials(c) => Some(c.uid.as_raw()),
        _ => None,
    });
    if msg.bytes >= data.len() {
        return Ok(None);
    }
    Ok(uid.zip(serde_json::from_slice(&data[..msg.bytes]).ok()))
}

fn record(db: &Connection, at: i64, slot: Option<usize>, root: bool, event: Event) -> Result<()> {
    let limit = (90 * DAY) as u64;
    match event {
        Event::Heavy {
            wait_ms,
            run_ms,
            exit,
        } if wait_ms < limit && run_ms.unwrap_or(0) < limit => {
            db.execute(
                "INSERT INTO events VALUES (?,'heavy',?,?,?)",
                params![at, wait_ms, run_ms, exit],
            )?;
        }
        Event::Switch { run_ms, exit } if root && run_ms < limit => {
            db.execute(
                "INSERT INTO events VALUES (?,'switch',NULL,?,?)",
                params![at, run_ms, exit],
            )?;
        }
        Event::CacheUnavailable if let Some(slot) = slot => {
            status(db, "cache", &slot.to_string(), false)?;
        }
        Event::Cache {
            epoch,
            hits,
            misses,
            evictions,
            bytes,
            capacity,
        } if let Some(slot) = slot
            && [hits, misses, evictions].iter().all(|n| *n < (1 << 40))
            && [bytes.unwrap_or(0), capacity]
                .iter()
                .all(|n| *n < (1 << 56)) =>
        {
            let inserted = db.execute(
                "INSERT INTO cache SELECT ?1,?2,?3,?4,?5,?6,?7,?8
                 WHERE NOT EXISTS (SELECT 1 FROM cache WHERE slot=?1 AND at>=?9)",
                params![
                    slot,
                    at,
                    epoch,
                    hits,
                    misses,
                    evictions,
                    bytes,
                    capacity,
                    at / 60_000 * 60_000
                ],
            )?;
            if inserted > 0 {
                status(db, "cache", &slot.to_string(), true)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_cache_cannot_flood_samples_or_overflow_the_window_sum() {
        let db = super::super::tests::database();
        let sample = |hits| Event::Cache {
            epoch: 1,
            hits,
            misses: 0,
            evictions: 0,
            bytes: Some(20),
            capacity: 100,
        };
        for at in 1..=4 {
            record(&db, at, Some(0), false, sample(at as u64)).unwrap();
        }
        record(&db, 60_001, Some(0), false, sample(1 << 54)).unwrap();
        record(&db, 120_001, Some(0), false, sample(100)).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM cache", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn accept_only_a_numeric_event_and_enforce_kernel_identity_for_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events");
        let sock = bind(&path).unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let track = Event::Heavy {
            wait_ms: 12,
            run_ms: Some(50),
            exit: 75,
        };
        track.send_to(&path).unwrap();
        let (uid, received) = receive(&sock).unwrap().unwrap();
        assert_eq!(uid, nix::unistd::getuid().as_raw());
        assert_eq!(received, track);
        UnixDatagram::unbound()
            .unwrap()
            .send_to(
                br#"{"Heavy":{"wait_ms":4,"run_ms":5,"exit":0,"argv":"do not keep"}}"#,
                &path,
            )
            .unwrap();
        assert!(receive(&sock).unwrap().is_none());

        let db = super::super::tests::database();
        record(&db, 10, Some(0), false, received).unwrap();
        record(
            &db,
            11,
            Some(0),
            false,
            Event::Switch {
                run_ms: 10,
                exit: 0,
            },
        )
        .unwrap();
        record(
            &db,
            12,
            None,
            true,
            Event::Switch {
                run_ms: 12,
                exit: 0,
            },
        )
        .unwrap();
        assert_eq!(
            db.query_row("SELECT count(*),sum(run_ms) FROM events", [], |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?
            )))
            .unwrap(),
            (2, 62)
        );
        drop(sock);
        assert!(track.send_to(&path).is_err());
    }

    #[test]
    fn cache_does_not_count_subcategories_twice_or_accept_a_dead_server() {
        let mut info = json!({"cache_size":230,"max_cache_size":1024,"evictions":7,
            "stats":{"cache_hits":{"counts":{"Rust":9,"C/C++":3},"adv_counts":{"rust":9}},
                     "cache_misses":{"counts":{"Rust":1}}}});
        assert!(snapshot(&info, 1).is_err());
        info["effective_cache_mode"] = json!("ReadWrite");
        assert_eq!(
            snapshot(&info, 1).unwrap(),
            Event::Cache {
                epoch: 1,
                hits: 12,
                misses: 1,
                evictions: 7,
                bytes: Some(230),
                capacity: 1024
            }
        );
    }
}
