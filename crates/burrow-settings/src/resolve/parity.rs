//! The cases every caller of [`super::resolve`] is held to through its own
//! entry point (proj's turns, the reviewer's looks, the judge's looks and
//! the flow's choice), so none of them can drift from the one resolver.
//! Built for this crate's tests and, with the `parity` feature, for those
//! crates' tests; never in a build that runs.

use super::HoldState;
use std::path::Path;

/// One resolution: its settings door lines (set after [`BASE`]), the work,
/// the caller's holds and meters, and where it runs.
#[derive(Debug)]
pub struct Case {
    pub name: &'static str,
    pub lines: &'static [&'static str],
    pub role: &'static str,
    pub repo: Option<&'static str>,
    pub pin: Option<&'static str>,
    pub holds: Stub,
    pub engine: &'static str,
    pub model: Option<&'static str>,
    pub effort: Option<&'static str>,
}

impl Case {
    /// Whether a caller that reads no holds or meters and takes no pin (the
    /// judge's looks, the flow's choice) resolves it too.
    pub fn plain(&self) -> bool {
        self.pin.is_none() && self.holds.is_empty()
    }
}

/// A caller's holds and meters, as data.
#[derive(Debug, Default)]
pub struct Stub {
    /// Each engine short at every percent up to this one (100: out of usage).
    pub used: &'static [(&'static str, f64)],
    /// Engines with proven room.
    pub room: &'static [&'static str],
    /// Engines this caller has no surface to run.
    pub away: &'static [&'static str],
}

impl Stub {
    pub fn is_empty(&self) -> bool {
        self.used.is_empty() && self.room.is_empty() && self.away.is_empty()
    }
}

impl HoldState for Stub {
    fn short(&self, engine: &str, pct: f64) -> bool {
        self.used
            .iter()
            .any(|(e, used)| *e == engine && *used >= pct)
    }

    fn room(&self, engine: &str) -> bool {
        self.room.contains(&engine)
    }

    fn runs_here(&self, engine: &str) -> bool {
        !self.away.contains(&engine)
    }
}

/// The engines every case can run on: `engine-a` takes two models at two
/// efforts, the others one each.
pub const ENGINES: &[&str] = &["engine-a", "engine-b", "engine-c"];

/// The lines every case's settings start from: what each engine offers, and
/// every role on `engine-a`.
pub const BASE: &[&str] = &[
    "offer engine-a models model-a1 model-a2",
    "offer engine-a efforts low high",
    "offer engine-b models model-b1",
    "offer engine-b efforts medium",
    "offer engine-c models model-c1",
    "offer engine-c efforts low",
    "role * engine-a",
    "model * engine-a model-a1 low",
    "model * engine-b model-b1 medium",
    "model * engine-c model-c1 low",
];

const A: (&str, Option<&str>, Option<&str>) = ("engine-a", Some("model-a1"), Some("low"));
const B: (&str, Option<&str>, Option<&str>) = ("engine-b", Some("model-b1"), Some("medium"));
const C: (&str, Option<&str>, Option<&str>) = ("engine-c", Some("model-c1"), Some("low"));

const fn case(
    name: &'static str,
    lines: &'static [&'static str],
    role: &'static str,
    repo: Option<&'static str>,
    pin: Option<&'static str>,
    holds: Stub,
    (engine, model, effort): (&'static str, Option<&'static str>, Option<&'static str>),
) -> Case {
    Case {
        name,
        lines,
        role,
        repo,
        pin,
        holds,
        engine,
        model,
        effort,
    }
}

const NONE: Stub = Stub {
    used: &[],
    room: &[],
    away: &[],
};

const ROUTE: &str = "role work engine-a over 90 engine-b";
const CHAIN: &str = "role work engine-a over 90 engine-b over 90 engine-c";

/// Every case, in the order the rule reads.
pub const CASES: &[Case] = &[
    case(
        "a role with no key of its own takes *",
        &[],
        "triage",
        None,
        None,
        NONE,
        A,
    ),
    case(
        "a named role beats *",
        &["role fix engine-b"],
        "fix",
        None,
        None,
        NONE,
        B,
    ),
    case(
        "*@OWNER/REPO beats * in its repo",
        &["role *@sam/box engine-c"],
        "triage",
        Some("sam/box"),
        None,
        NONE,
        C,
    ),
    case(
        "*@OWNER/REPO is nothing in another repo",
        &["role *@sam/box engine-c"],
        "triage",
        Some("sam/web"),
        None,
        NONE,
        A,
    ),
    case(
        "a named role's bare key beats *@OWNER/REPO",
        &["role fix engine-b", "role *@sam/box engine-c"],
        "fix",
        Some("sam/box"),
        None,
        NONE,
        B,
    ),
    case(
        "ROLE@OWNER/REPO beats the role's bare key, the repo matched in any case",
        &["role fix engine-b", "role fix@sam/box engine-c"],
        "fix",
        Some("SAM/Box"),
        None,
        NONE,
        C,
    ),
    case(
        "a repo's tuning beats the bare one on the same engine",
        &["model *@sam/box engine-a model-a2 high"],
        "triage",
        Some("sam/box"),
        None,
        NONE,
        ("engine-a", Some("model-a2"), Some("high")),
    ),
    case(
        "a tuning naming the model alone runs it at its own effort",
        &["model fix engine-a model-a2 -"],
        "fix",
        None,
        None,
        NONE,
        ("engine-a", Some("model-a2"), None),
    ),
    case(
        "the first engine runs while it isn't short",
        &[ROUTE],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 80.0)],
            room: &["engine-a", "engine-b"],
            away: &[],
        },
        A,
    ),
    case(
        "short at its threshold, the work goes on to the next with room",
        &[ROUTE],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 95.0)],
            room: &["engine-a", "engine-b"],
            away: &[],
        },
        B,
    ),
    case(
        "a next engine that can't vouch for its room takes nothing",
        &[ROUTE],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 95.0)],
            room: &["engine-a"],
            away: &[],
        },
        A,
    ),
    case(
        "out of usage, the first waits when nothing after it has room",
        &[ROUTE],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 100.0)],
            room: &[],
            away: &[],
        },
        A,
    ),
    case(
        "past every threshold, the first that can run takes it",
        &[CHAIN],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 100.0), ("engine-b", 95.0)],
            room: &["engine-b"],
            away: &[],
        },
        B,
    ),
    case(
        "an engine the caller can't run is passed over",
        &[CHAIN],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 95.0)],
            room: &["engine-b", "engine-c"],
            away: &["engine-b"],
        },
        C,
    ),
    case(
        "the route's own tuning follows the engine it ends on",
        &[ROUTE, "model work engine-b model-b1 -"],
        "work",
        None,
        None,
        Stub {
            used: &[("engine-a", 100.0)],
            room: &["engine-b"],
            away: &[],
        },
        ("engine-b", Some("model-b1"), None),
    ),
    case(
        "a pin starts the route where it names the engine",
        &[CHAIN],
        "work",
        None,
        Some("engine-b"),
        NONE,
        B,
    ),
    case(
        "a pinned engine short past its threshold goes on along the route",
        &[CHAIN],
        "work",
        None,
        Some("engine-b"),
        Stub {
            used: &[("engine-b", 95.0)],
            room: &["engine-c"],
            away: &[],
        },
        C,
    ),
    case(
        "a pin the route doesn't name runs alone, whatever holds it",
        &[ROUTE],
        "work",
        None,
        Some("engine-c"),
        Stub {
            used: &[("engine-c", 100.0)],
            room: &["engine-a"],
            away: &[],
        },
        C,
    ),
];

/// A settings config kept in DIR, with [`BASE`] and then LINES set through
/// the door.
pub fn config(dir: &Path, lines: &[&str]) -> crate::Config {
    let cfg = crate::Config {
        overlay: dir.join("overlay.json"),
        ..Default::default()
    };
    for line in BASE.iter().chain(lines) {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        cfg.command(&args, "parity")
            .unwrap_or_else(|e| panic!("{line}: {e}"));
    }
    cfg
}
