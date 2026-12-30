//! One best-effort datagram at completion. Producers never open the database,
//! wait for a collector, change a command's exit status or send argv/env.
use std::os::unix::net::UnixDatagram;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SOCKET: &str = "/run/burrow-telemetry/events";

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum Event {
    Heavy {
        wait_ms: u64,
        run_ms: Option<u64>,
        exit: u8,
    },
    Switch {
        run_ms: u64,
        exit: u8,
    },
    CacheUnavailable,
    Cache {
        epoch: i64,
        hits: u64,
        misses: u64,
        evictions: u64,
        bytes: Option<u64>,
        capacity: u64,
    },
}

impl Event {
    pub fn emit(&self) {
        let _ = self.send_to(Path::new(SOCKET));
    }

    pub fn send_to(&self, path: &Path) -> std::io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        socket.send_to(&serde_json::to_vec(self)?, path)?;
        Ok(())
    }
}
