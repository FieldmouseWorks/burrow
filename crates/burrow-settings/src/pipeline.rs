//! The pipeline switch (docs/CANON.md, "The pipeline switch"): one persisted
//! level, `off` < `train` < `proofs` < `review` < `jobs`, that says which
//! layers may run. Only `settings pipeline LEVEL` and the settings door's
//! `pipeline LEVEL` write it, under the settings lock, logged with their
//! actor and reason, by a synced atomic rename. Everything else reads it,
//! and a level that's missing, unreadable or malformed is `off`: no reader
//! ever runs on a level it couldn't read.
use serde::{Deserialize, Serialize};
use std::path::Path;

pub mod apply;

/// The levels, lowest first. Each includes every one below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Nothing the pipeline does on its own runs; essentials keep running.
    #[default]
    Off,
    /// The flow lands, webhooks are forwarded, main is deployed.
    Train,
    /// The proof producer and the fix broker.
    Proofs,
    /// The judge and the machine reviewer.
    Review,
    /// Everything autonomous: intake, escalations, Renovate, the house sync.
    Jobs,
}

impl Level {
    pub const ALL: [Level; 5] = [
        Level::Off,
        Level::Train,
        Level::Proofs,
        Level::Review,
        Level::Jobs,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Train => "train",
            Level::Proofs => "proofs",
            Level::Review => "review",
            Level::Jobs => "jobs",
        }
    }

    pub fn parse(word: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.name() == word)
    }

    /// Whether a unit or actor of LAYER may run at this level.
    pub fn admits(self, layer: Level) -> bool {
        self >= layer
    }

    /// The layers this level turns on, lowest first (none at `off`).
    pub fn layers(self) -> impl Iterator<Item = Level> {
        Level::ALL
            .into_iter()
            .filter(move |l| *l != Level::Off && *l <= self)
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What a unit or an actor is in: a layer, which runs only at its level and
/// above, or `essential`, which runs at every level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    #[default]
    Essential,
    Train,
    Proofs,
    Review,
    Jobs,
}

impl Layer {
    /// Whether it runs at LEVEL.
    pub fn runs_at(self, level: Level) -> bool {
        match self {
            Layer::Essential => true,
            Layer::Train => level.admits(Level::Train),
            Layer::Proofs => level.admits(Level::Proofs),
            Layer::Review => level.admits(Level::Review),
            Layer::Jobs => level.admits(Level::Jobs),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Layer::Essential => "essential",
            Layer::Train => "train",
            Layer::Proofs => "proofs",
            Layer::Review => "review",
            Layer::Jobs => "jobs",
        }
    }
}

/// An actor's entry check: Ok at a level that runs LAYER, or why not, to say.
pub fn admit(path: &Path, layer: Layer) -> Result<(), String> {
    let level = level(path);
    if layer.runs_at(level) {
        Ok(())
    } else {
        Err(format!(
            "the pipeline is at {level}, below the {} layer (settings pipeline status)",
            layer.name()
        ))
    }
}

/// The persisted switch, as `pipeline.json` holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct State {
    pub layer: Level,
    /// When it was set, in Unix seconds.
    pub updated_at: u64,
    /// Who set it: the host account, or the door's `github:REPO#N:LOGIN`.
    pub actor: String,
    /// Why, in their words; empty when they gave none.
    pub reason: String,
    /// On a drop below `train`, whether the flow is given its bounded drain
    /// (its machine pause, then up to a minute to vacate) before its unit
    /// stops. `stop --now` skips the wait, never the pause.
    pub drain: bool,
}

/// What a read of the switch found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    Set(State),
    /// Never set: a machine whose switch nobody turned on yet.
    Missing,
    /// There but not readable or not a level: says why.
    Unreadable(String),
}

impl Reading {
    /// The level in force: `off` unless one was read.
    pub fn level(&self) -> Level {
        match self {
            Reading::Set(state) => state.layer,
            Reading::Missing | Reading::Unreadable(_) => Level::Off,
        }
    }
}

/// The most a level file can be: a level and a sentence or two.
const LIMIT: u64 = 64 * 1024;

/// Read up to LIMIT bytes from a regular file at PATH. Parent directory
/// symlinks (such as a stateDir under /home) are followed, matching
/// `burrow_process::durable` and `live::read`, while a symlink at PATH
/// itself or a non-regular file is refused.
fn read_prefix(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let file = std::fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "pipeline switch is not a regular file",
        ));
    }
    let mut out = Vec::new();
    file.take(limit).read_to_end(&mut out)?;
    Ok(out)
}

/// The switch at PATH. An empty path (a settings document that names no
/// switch) reads as missing, so as `off`.
pub fn read(path: &Path) -> Reading {
    if path.as_os_str().is_empty() {
        return Reading::Missing;
    }
    match read_prefix(path, LIMIT + 1) {
        Ok(bytes) if bytes.len() as u64 > LIMIT => {
            Reading::Unreadable(format!("{}: larger than {LIMIT} bytes", path.display()))
        }
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(state) => Reading::Set(state),
            Err(e) => Reading::Unreadable(format!("{}: {e}", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match crate::path_exists(path) {
            Ok(false) => Reading::Missing,
            Ok(true) => Reading::Unreadable(format!("{}: {e}", path.display())),
            Err(why) => Reading::Unreadable(why),
        },
        Err(e) => Reading::Unreadable(format!("{}: {e}", path.display())),
    }
}

/// The level in force at PATH: what every actor's entry check asks.
pub fn level(path: &Path) -> Level {
    read(path).level()
}

/// Write STATE as the switch at PATH, synced, world-readable. The caller
/// holds the settings lock: [`crate::Config::command`] is the one writer.
pub fn write(path: &Path, state: &State) -> Result<(), String> {
    let body = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    burrow_process::durable::write_public(path, body)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// LEVEL at PATH, outside the settings lock: a fixture's setup, before any
/// writer runs. Everything else sets the level through `settings pipeline`.
pub fn seed(path: &Path, level: Level) -> Result<(), String> {
    write(
        path,
        &State {
            layer: level,
            updated_at: 0,
            actor: "seed".into(),
            reason: String::new(),
            drain: true,
        },
    )
}

/// What `settings pipeline ...` asks, parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    Status,
    Set {
        level: Level,
        drain: bool,
        reason: String,
    },
}

pub const USAGE: &str = "settings pipeline status | pipeline off|train|proofs|review|jobs [--why TEXT] | pipeline stop [--now] [--why TEXT] | pipeline start [LEVEL] [--why TEXT]";

/// `pipeline ...`'s words after `pipeline`, or None when they aren't a
/// switch command (`pipeline UNTIL`, the older scoped hold, is a number).
pub fn ask(words: &[&str]) -> Option<Ask> {
    let (head, rest) = words.split_first()?;
    let why = rest.iter().position(|w| *w == "--why");
    let (flags, reason) = match why {
        Some(at) => (&rest[..at], rest[at + 1..].join(" ")),
        None => (rest, String::new()),
    };
    if why.is_some() && reason.is_empty() {
        return None;
    }
    let (level, drain) = match (*head, flags) {
        ("status", []) if why.is_none() => return Some(Ask::Status),
        ("stop", []) => (Level::Off, true),
        ("stop", ["--now"]) => (Level::Off, false),
        ("start", []) => (Level::Jobs, true),
        ("start", [level]) => (Level::parse(level).filter(|l| *l != Level::Off)?, true),
        (level, []) => (Level::parse(level)?, true),
        _ => return None,
    };
    Some(Ask::Set {
        level,
        drain,
        reason,
    })
}

impl crate::Config {
    /// `settings pipeline ...`: a status read, or the level set under the
    /// settings lock and logged with its actor, so a door request's receipt
    /// answers a retry with what it said and never sets its level again over
    /// a newer one.
    pub(crate) fn change_pipeline(
        &self,
        ask: Ask,
        args: &[String],
        actor: &str,
        receipt: Option<&str>,
    ) -> Result<String, String> {
        let Ask::Set {
            level,
            drain,
            reason,
        } = ask
        else {
            return Ok(status(&self.pipeline));
        };
        if self.pipeline.as_os_str().is_empty() {
            return Err("this machine's settings name no pipeline switch".into());
        }
        let was = read(&self.pipeline).level();
        let answer = crate::live::write_audited(
            &self.overlay,
            &self.overlay.with_extension("lock"),
            &self.overlay.with_extension("log"),
            actor,
            receipt,
            args,
            |_: &mut crate::Overlay| {
                let state = State {
                    layer: level,
                    updated_at: u64::try_from(crate::now()).unwrap_or_default(),
                    actor: actor.into(),
                    reason,
                    drain,
                };
                write(&self.pipeline, &state)?;
                let mut audit = serde_json::Map::new();
                audit.insert("pipeline".into(), serde_json::json!(level));
                Ok(crate::live::Outcome {
                    answer: Some(format!(
                        "The pipeline is {level} (it was {was}). Layers on: {}.",
                        on(level)
                    )),
                    audit: Some(audit),
                })
            },
        )?;
        Ok(answer.unwrap_or_default())
    }
}

fn on(level: Level) -> String {
    let layers: Vec<&str> = level.layers().map(Level::name).collect();
    if layers.is_empty() {
        "none, essentials only".into()
    } else {
        layers.join(", ")
    }
}

/// One line for `settings show`, the probe and `pipeline status`.
pub fn describe(reading: &Reading) -> String {
    match reading {
        Reading::Set(s) => format!(
            "Pipeline: {} since {} by {}{}",
            s.layer,
            s.updated_at,
            s.actor,
            if s.reason.is_empty() {
                String::new()
            } else {
                format!(" ({})", s.reason)
            }
        ),
        Reading::Missing => "Pipeline: off (never set: settings pipeline LEVEL turns it on)".into(),
        Reading::Unreadable(why) => format!("Pipeline: off (its level can't be read: {why})"),
    }
}

/// `settings pipeline status`: the level, who set it and why, and what each
/// layer is.
pub fn status(path: &Path) -> String {
    let reading = read(path);
    let level = reading.level();
    let layers: Vec<String> = Level::ALL[1..]
        .iter()
        .map(|l| format!("{l} {}", if level.admits(*l) { "on" } else { "off" }))
        .collect();
    format!("{}\nLayers: {}\n", describe(&reading), layers.join(", "))
}

#[cfg(test)]
mod tests;
