//! What a plugin and its producer say over the socket: lines of JSON. The
//! plugin sends the flow's request as Conary serialized it, then its
//! [`Hello`], and then nothing more, so the producer reads the connection's
//! end as the plugin gone. The producer answers with one final [`Reply`]
//! (an answer or a refusal), and before it, to a plugin whose hello says it
//! hears them, [`Reply::Queued`] and [`Reply::Running`] as its work waits
//! in a queue and leaves it.
//!
//! Both ends stay compatible with the wire before the hello: a producer
//! that predates it reads the hello as trailing bytes and ignores them, and
//! sends only its final reply; a plugin that predates it sends no hello,
//! and is sent nothing but the final reply.
use conary_core::plugin::Response;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};

/// The most a line may hold: a request, or a reply carrying an answer.
pub(crate) const MOST: u64 = 16 << 20;

/// The wire this side speaks: 2 adds the hello and the queue's state.
pub(crate) const WIRE: u32 = 2;

/// The line a plugin sends after its request: the wire it speaks.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Hello {
    pub wire: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reply {
    /// Not final: the work waits in a queue (a turn, a slot), and isn't
    /// running. The plugin's deadline pauses (Conary's waiting marker).
    Queued,
    /// Not final: the work left its queue and runs. The deadline runs too.
    Running,
    /// The work's answer, which the plugin writes as its own.
    Answer(Box<Response>),
    /// Why there's no answer: the plugin fails with it.
    Refused(String),
}

/// One line, at most [`MOST`] bytes, without its newline. None at the
/// connection's end before any byte.
pub(crate) fn line(from: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    let n = from.take(MOST + 1).read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a line that's too long, or cut off",
        ));
    }
    line.pop();
    Ok(Some(line))
}

/// `value` as one line.
pub(crate) fn send(to: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    to.write_all(&bytes)?;
    to.flush()
}
