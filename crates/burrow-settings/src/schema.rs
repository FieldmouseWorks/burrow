//! Every pipeline option `settings show` knows, declared once. An option
//! read anywhere but listed nowhere here can't be shown: [`crate::show`]
//! refuses a value whose name isn't one of these, and wants one for each.
//!
//! The names of the options the flake sets are their paths under `burrow.`
//! in the NixOS modules (modules/settings/tracked.nix renders them); the
//! ones that change live are named for the file that keeps them today.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// Each option's value in effect, by name.
pub type Values = BTreeMap<String, Value>;

/// What one option's value is.
#[derive(Debug)]
pub enum Kind {
    Bool,
    /// A whole number, at least `min`.
    Count {
        min: u64,
    },
    Text,
    /// A number from 0 to 100, fractions included.
    Percent,
    /// Dollars, 0 or more, to the cent.
    Usd,
    /// A calendar day, `YYYY-MM-DD`.
    Date,
    /// One of these words.
    OneOf(&'static [&'static str]),
    /// An engine plugin name (`^[a-z0-9][a-z0-9-]*$`), never retired `codex`.
    Engine,
    /// A GitHub repository, OWNER/NAME.
    Repo,
    /// The kind, or null for none.
    Maybe(&'static Kind),
    List(&'static Kind),
    /// Any keys, each with a value of the kind.
    Map(&'static Kind),
    /// These fields, every one of them but those [`Kind::Omitted`] may leave
    /// out, and no other.
    Record(&'static [Field]),
    /// A record's field that may be left out, and is the kind when it's there.
    Omitted(&'static Kind),
    /// A JSON object the schema doesn't look inside (a per-repo override's
    /// settings, which its own module checks).
    Object,
}

#[derive(Debug)]
pub struct Field {
    pub name: &'static str,
    pub kind: &'static Kind,
}

/// How a change to it takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// It's set in the machine's flake: a change is a PR to it and a deploy.
    Deploy,
    /// It's kept in a file on the machine, and its readers read it again at
    /// their next decision: a change takes effect then, no deploy. `file`
    /// says which, as the guidance would name it: the reference is the one
    /// place that does (burrow-guidance holds the rest to that).
    Live { file: &'static str },
}

impl Change {
    pub fn name(self) -> &'static str {
        match self {
            Change::Deploy => "deploy",
            Change::Live { .. } => "live",
        }
    }
}

/// What the settings door's `set NAME VALUE` and `unset NAME` do with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// Write it to the settings overlay, checked against its kind. The
    /// overlay outlives a deploy, so a change lasts as [`Lasts`] says: none
    /// ends at the next deploy.
    Overlay(Lasts),
    /// Refuse it, for this reason: what a change takes instead.
    Refused(&'static str),
}

/// How long a change the door writes to the overlay lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lasts {
    /// Until it's changed back.
    Changed,
    /// Until it's changed back or the time it names passes.
    TimePasses,
}

impl Lasts {
    /// What the door's answer says of it.
    pub fn says(self) -> &'static str {
        match self {
            Lasts::Changed => {
                "This lasts until it's changed back: a deploy leaves the overlay as it is."
            }
            Lasts::TimePasses => {
                "This lasts until that time passes or it's changed back: a deploy leaves the overlay as it is."
            }
        }
    }
}

/// Why `set` refuses every option the flake sets.
pub const NIX: &str = "the machine's flake sets it and Nix builds it into what reads it: a change is a PR to the flake and a deploy";

/// What it is when nothing sets it.
#[derive(Debug)]
pub enum Fallback {
    /// This value, as JSON.
    Value(&'static str),
    /// Worked out from other options' values, as `says` says.
    Derived {
        says: &'static str,
        from: fn(&Values) -> Option<Value>,
    },
}

/// One option.
#[derive(Debug)]
pub struct Setting {
    pub name: &'static str,
    pub kind: &'static Kind,
    pub default: Fallback,
    pub help: &'static str,
    /// The part of the pipeline that reads it.
    pub owner: &'static str,
    pub change: Change,
    /// Whether the door's `set` and `unset` write it.
    pub write: Write,
}

impl Setting {
    /// Its default, when it's a value rather than derived.
    pub fn default_value(&self) -> Option<Value> {
        match self.default {
            Fallback::Value(text) => Some(
                serde_json::from_str(text)
                    .unwrap_or_else(|e| panic!("{}: default {text}: {e}", self.name)),
            ),
            Fallback::Derived { .. } => None,
        }
    }

    /// Its default given the other options' values; None when a derived
    /// one's inputs aren't there.
    pub fn default_given(&self, values: &Values) -> Option<Value> {
        match self.default {
            Fallback::Value(_) => self.default_value(),
            Fallback::Derived { from, .. } => from(values),
        }
    }

    /// Where a value of it may come from.
    pub fn origins(&self) -> &'static [crate::show::Origin] {
        use crate::show::Origin;
        match self.change {
            Change::Deploy => &[Origin::Default, Origin::Flake],
            Change::Live { .. } => &[Origin::Default, Origin::Live],
        }
    }
}

/// The one entry for `name`.
pub fn find(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.name == name)
}

/// The API credit, beside it under the same lock (credit).
const CREDIT_OVERLAY: &str = crate::credit::FILE;
/// The one runtime settings overlay, under `burrow.stateDir`.
const OVERLAY: &str = "settings/overlay.json";
/// Role routing and tuning, beside it under the same lock (roles::store).
const ROLES_OVERLAY: &str = "settings/overlay.roles.json";
/// Why `set` refuses each live option kept outside the overlay: a whole
/// value would skip what its own command checks.
const ROLE_BY_ROLE: &str = "it's kept with the role settings over the machine's own defaults, each route checked against what its engines offer: change one role at a time with settings role ROLE ENGINE [over PCT ENGINE]... or role ROLE unset";
const MODEL_BY_MODEL: &str = "it's kept with the role settings over the machine's own defaults, each checked against what its engine offers: change one at a time with settings model ROLE ENGINE MODEL|- [EFFORT|-] or model ROLE ENGINE unset";
const OFFER_BY_OFFER: &str = "it's kept with the role settings, and withdrawing what a role is set to is refused: change one engine's at a time with settings offer ENGINE models|efforts WORD...";
const SETUP_BY_NAME: &str = "a setup is saved from the roles in force and put in force whole: settings engines save NAME [--replace], engines use NAME or engines use back";
const OWNERS_INSTALL: &str = "only an authenticated owner installs, updates or removes a plugin, once its artifact is verified: settings plugin install|update|remove";
const CREDIT_STAMPED: &str = "the door stamps when it's set, so what it has spent can't be written away: settings credit BUDGET RENEWS MONTHLY RESERVE, or credit off";
const PROJ_HOLDS: &str =
    "it's proj's own record in its jobs directory: proj usage hold UNTIL or proj usage back";
const REPOS: Kind = Kind::List(&Kind::Repo);
const POSITIVE_ID: Kind = Kind::Count { min: 1 };
const AUTHOR: Kind = Kind::Record(&[
    Field {
        name: "login",
        kind: &Kind::Text,
    },
    Field {
        name: "id",
        kind: &POSITIVE_ID,
    },
]);
const AUTHORS: Kind = Kind::List(&AUTHOR);
const LANDING_OWNER: Kind = Kind::OneOf(&["conaryd"]);
const MINUTES: Kind = Kind::Count { min: 1 };
const SLOTS: Kind = Kind::Count { min: 1 };
const DAYS: Kind = Kind::Count { min: 1 };
const ENGINE: Kind = Kind::Engine;
const DRAIN: Kind = Kind::Maybe(&ENGINE);
const MAYBE_TEXT: Kind = Kind::Maybe(&Kind::Text);
const HOPS: Kind = Kind::Omitted(&Kind::List(&Kind::Record(&[
    Field {
        name: "pct",
        kind: &Kind::Percent,
    },
    Field {
        name: "engine",
        kind: &ENGINE,
    },
])));
const ROUTE: Kind = Kind::Record(&[
    Field {
        name: "engine",
        kind: &ENGINE,
    },
    Field {
        name: "over",
        kind: &HOPS,
    },
]);
const ROLES: Kind = Kind::Map(&ROUTE);
const TUNING: Kind = Kind::Record(&[
    Field {
        name: "model",
        kind: &MAYBE_TEXT,
    },
    Field {
        name: "effort",
        kind: &MAYBE_TEXT,
    },
]);
const MODELS: Kind = Kind::Map(&TUNING);
const WORDS: Kind = Kind::List(&Kind::Text);
const OFFERS: Kind = Kind::Map(&Kind::Record(&[
    Field {
        name: "models",
        kind: &WORDS,
    },
    Field {
        name: "efforts",
        kind: &WORDS,
    },
]));
const SETUP: Kind = Kind::Record(&[
    Field {
        name: "roles",
        kind: &ROLES,
    },
    Field {
        name: "models",
        kind: &MODELS,
    },
]);
const SETUPS: Kind = Kind::Record(&[
    Field {
        name: "active",
        kind: &MAYBE_TEXT,
    },
    Field {
        name: "saved",
        kind: &Kind::Map(&SETUP),
    },
]);
const STAMP: Kind = Kind::Count { min: 0 };
const HOLD: Kind = Kind::Record(&[
    Field {
        name: "until",
        kind: &STAMP,
    },
    Field {
        name: "since",
        kind: &STAMP,
    },
    Field {
        name: "owner",
        kind: &Kind::Bool,
    },
    Field {
        name: "reason",
        kind: &Kind::Text,
    },
]);
const HOLDS: Kind = Kind::Map(&HOLD);

const MAYBE_COUNT: Kind = Kind::Omitted(&Kind::Maybe(&STAMP));
const PLUGIN_MODEL: Kind = Kind::Record(&[
    Field {
        name: "id",
        kind: &Kind::Text,
    },
    Field {
        name: "efforts",
        kind: &WORDS,
    },
    Field {
        name: "contextTokens",
        kind: &MAYBE_COUNT,
    },
    Field {
        name: "maxOutputTokens",
        kind: &MAYBE_COUNT,
    },
]);
const PLUGIN_SANDBOX: Kind = Kind::OneOf(&["none", "brings"]);
const PLUGIN_CAPS: Kind = Kind::Record(&[
    Field {
        name: "sandbox",
        kind: &PLUGIN_SANDBOX,
    },
    Field {
        name: "network",
        kind: &Kind::Bool,
    },
    Field {
        name: "mcp",
        kind: &Kind::Bool,
    },
    Field {
        name: "devices",
        kind: &WORDS,
    },
    Field {
        name: "declared",
        kind: &WORDS,
    },
]);
const PLUGIN_SOURCE_KIND: Kind = Kind::OneOf(&["nix", "release"]);
const PLUGIN_METERS: Kind = Kind::Omitted(&WORDS);
const INSTALLED_PLUGIN: Kind = Kind::Record(&[
    Field {
        name: "sourceKind",
        kind: &PLUGIN_SOURCE_KIND,
    },
    Field {
        name: "source",
        kind: &Kind::Text,
    },
    Field {
        name: "path",
        kind: &Kind::Text,
    },
    Field {
        name: "version",
        kind: &Kind::Text,
    },
    Field {
        name: "sha256",
        kind: &Kind::Text,
    },
    Field {
        name: "models",
        kind: &Kind::List(&PLUGIN_MODEL),
    },
    Field {
        name: "capabilities",
        kind: &PLUGIN_CAPS,
    },
    Field {
        name: "meters",
        kind: &PLUGIN_METERS,
    },
    Field {
        name: "installedAt",
        kind: &STAMP,
    },
    Field {
        name: "actor",
        kind: &Kind::Text,
    },
]);
const INSTALLED_PLUGINS: Kind = Kind::Map(&INSTALLED_PLUGIN);

const CREDIT: Kind = Kind::Maybe(&Kind::Record(&[
    Field {
        name: "budgetUsd",
        kind: &Kind::Usd,
    },
    Field {
        name: "renews",
        kind: &Kind::Date,
    },
    Field {
        name: "monthlyUsd",
        kind: &Kind::Usd,
    },
    Field {
        name: "reserveUsd",
        kind: &Kind::Usd,
    },
    Field {
        name: "since",
        kind: &STAMP,
    },
]));

/// A flake option's entry.
const fn flake(
    name: &'static str,
    kind: &'static Kind,
    default: Fallback,
    owner: &'static str,
    help: &'static str,
) -> Setting {
    Setting {
        name,
        kind,
        default,
        help,
        owner,
        change: Change::Deploy,
        write: Write::Refused(NIX),
    }
}

/// A live file's entry.
const fn live(
    name: &'static str,
    kind: &'static Kind,
    default: &'static str,
    file: &'static str,
    write: Write,
    help: &'static str,
) -> Setting {
    Setting {
        name,
        kind,
        default: Fallback::Value(default),
        help,
        owner: "proj",
        change: Change::Live { file },
        write,
    }
}

use Fallback::Value as Is;

fn count(values: &Values, name: &str) -> Option<i64> {
    values.get(name)?.as_i64()
}

/// modules/proj.nix: `if maxJobs > 1 then 1 else 0`.
fn pipeline_slots(values: &Values) -> Option<Value> {
    Some(json!(i64::from(count(values, "proj.maxJobs")? > 1)))
}

/// modules/proj.nix: `max 1 (maxJobs - pipelineSlots - 1)`.
fn per_project(values: &Values) -> Option<Value> {
    let left = count(values, "proj.maxJobs")? - count(values, "proj.pipelineSlots")? - 1;
    Some(json!(left.max(1)))
}

/// modules/updates/renovate-identity.nix: `github.machinery`, the App
/// Renovate acts as unless it has one of its own.
fn renovate_app(values: &Values) -> Option<Value> {
    values.get("github.machinery").cloned()
}

/// Every option, in the order `settings show` lists them.
pub static SETTINGS: &[Setting] = &[
    // Doors: who may drive the machine's issue doors.
    flake(
        "authors",
        &AUTHORS,
        Is("[]"),
        "doors",
        "GitHub accounts ({login, id}) authorized to drive this machine's issue doors (proj inbox, engines door, probe, undo door and settings door); only the positive numeric account id grants access.",
    ),
    // proj: its slots and what it holds back.
    flake(
        "proj.maxJobs",
        &SLOTS,
        Is("4"),
        "proj",
        "How many turns run Claude at once; the rest wait in line.",
    ),
    flake(
        "proj.pipelineSlots",
        &Kind::Count { min: 0 },
        Fallback::Derived {
            says: "1 when maxJobs is more than 1, else 0",
            from: pipeline_slots,
        },
        "proj",
        "Of maxJobs, how many only the pipeline's own repos' jobs may take.",
    ),
    flake(
        "proj.maxJobsPerProject",
        &SLOTS,
        Fallback::Derived {
            says: "max 1 (maxJobs - pipelineSlots - 1)",
            from: per_project,
        },
        "proj",
        "The most slots one project's jobs hold at once.",
    ),
    flake(
        "proj.usageTrickle",
        &SLOTS,
        Is("2"),
        "proj",
        "How many Claude turns run at once while the line from a usage hold drains after its reset.",
    ),
    flake(
        "proj.pruneAfterDays",
        &DAYS,
        Is("14"),
        "proj",
        "How long after a job ends its folders are kept. Past it, a job that holds nothing open and no inbox record names is pruned (proj _prune, at each turn's end): one line of jobs/.pruned keeps what it was, and it reads as the ended job it was. Never one with a turn in an API credit's cycle.",
    ),
    flake(
        "proj.usage.paid",
        &Kind::Bool,
        Is("false"),
        "proj",
        "Whether paid extra usage is on; otherwise a usage limit means waiting for its reset.",
    ),
    flake(
        "settings.allowed",
        &REPOS,
        Is("[]"),
        "proj",
        "Tracked repositories whose automated work may move; the live repository overlay overrides these defaults.",
    ),
    live(
        "settings.repositoryOverrides",
        &Kind::Map(&Kind::Bool),
        "{}",
        OVERLAY,
        Write::Overlay(Lasts::Changed),
        "Runtime repository permissions overriding settings.allowed; false vacates every role immediately.",
    ),
    live(
        "settings.pipelineUntil",
        &Kind::Maybe(&Kind::Count { min: 0 }),
        "null",
        OVERLAY,
        Write::Overlay(Lasts::TimePasses),
        "Until this timestamp only pipeline repositories may move; null means no scoped hold.",
    ),
    // Who lands each repo's PRs: conaryd, or nobody (Conary#313, burrow#1310).
    flake(
        "landing.conaryd",
        &REPOS,
        Is("[]"),
        "landing",
        "Repos conaryd has a flow configuration for, and so may be given with settings landing OWNER/REPO conaryd; none is given to it by being listed.",
    ),
    live(
        "settings.landing",
        &Kind::Map(&LANDING_OWNER),
        "{}",
        OVERLAY,
        Write::Overlay(Lasts::Changed),
        "Each repo given to conaryd (settings landing OWNER/REPO conaryd); any other is landed by nobody. burrow-landing moves a repo once the one holding it has let go of its work there.",
    ),
    flake(
        "settings.plugins.fallback",
        &DRAIN,
        Is("null"),
        "proj",
        "Declared default fallback engine for roles affected when an installed engine plugin is removed; null requires an explicit --fallback.",
    ),
    // proj-inbox: sorting issues and handing ready ones on.
    flake(
        "proj.inbox.triage.drain",
        &DRAIN,
        Is("null"),
        "proj-inbox",
        "The engine `ready` issues are handed to on its idle slots; null hands none on.",
    ),
    flake(
        "proj.inbox.triage.drainJobs",
        &SLOTS,
        Is("2"),
        "proj-inbox",
        "Handed-on issues with a job at once, across every repo.",
    ),
    flake(
        "proj.inbox.triage.atOnce",
        &SLOTS,
        Is("2"),
        "proj-inbox",
        "Sorting jobs at once, across every repo.",
    ),
    // autoland: review rounds, waits and limits.
    flake(
        "autoland.rounds",
        &Kind::Count { min: 1 },
        Is("5"),
        "autoland",
        "Review rounds with findings before the reviewers stop and a judge decides.",
    ),
    flake(
        "autoland.handoffAfterMinutes",
        &MINUTES,
        Is("10"),
        "autoland",
        "How long findings or red CI sit untouched before a Claude job takes them.",
    ),
    flake(
        "autoland.sessionHandoffAfterMinutes",
        &MINUTES,
        Is("30"),
        "autoland",
        "The same wait for a PR whose own session is linked in its body.",
    ),
    flake(
        "autoland.settleDelayMinutes",
        &MINUTES,
        Is("1"),
        "autoland",
        "How long a new head sits still before the reviewers are asked.",
    ),
    flake(
        "autoland.stallAfterMinutes",
        &MINUTES,
        Is("120"),
        "autoland",
        "How long a PR may wait on one thing before the stall watchdog takes it.",
    ),
    flake(
        "autoland.trainStallAfterMinutes",
        &MINUTES,
        Is("240"),
        "autoland",
        "The same for a PR in its repo's merge train.",
    ),
    flake(
        "autoland.holdStallAfterMinutes",
        &MINUTES,
        Is("480"),
        "autoland",
        "The same for a PR on hold.",
    ),
    flake(
        "autoland.renovateMergeAfterMinutes",
        &MINUTES,
        Is("60"),
        "autoland",
        "How long a settled, green Renovate PR with automerge may sit before the watchdog takes it.",
    ),
    flake(
        "autoland.jobTimeoutMinutes",
        &MINUTES,
        Is("60"),
        "autoland",
        "How long each turn of a job the flow starts (a fix, a judge look, a proof run) may run: its job_timeout in the flow configuration conaryd reads.",
    ),
    flake(
        "autoland.jobIdleMinutes",
        &MINUTES,
        Is("20"),
        "autoland",
        "How long such a turn may say nothing before it's stuck and stopped.",
    ),
    flake(
        "autoland.proofTimeoutMinutes",
        &MINUTES,
        Is("180"),
        "autoland",
        "How long a proof build or run the flow's proof plugin does itself may take, a heavy slot's wait included: its proof_timeout in the flow configuration. A repo may set its own.",
    ),
    flake(
        "autoland.plugins.proof.nixJobs",
        &Kind::Count { min: 1 },
        Is("3"),
        "autoland",
        "How many derivations a proof's build has Nix build at once in its heavy slot (the VM tests it runs, side by side), each with its part of the slot's threads; 1 is one at a time.",
    ),
    flake(
        "autoland.baselinePerPass",
        &Kind::Count { min: 1 },
        Is("2"),
        "autoland",
        "The most baseline jobs one pass starts.",
    ),
    flake(
        "autoland.askAsOwner.repos",
        &REPOS,
        Is("[]"),
        "autoland",
        "Repos where the flow asks Codex's connector for a late review as the owner, through its one door that acts as them (crates/burrow-fix/src/review_ask.rs): its review_ask.",
    ),
    flake(
        "autoland.askAsOwner.perDay",
        &Kind::Count { min: 1 },
        Is("20"),
        "autoland",
        "The most review asks that door posts in any 24 hours.",
    ),
    flake(
        "autoland.repos",
        &Kind::Map(&Kind::Object),
        Is("{}"),
        "autoland",
        "Per-repo overrides (OWNER/NAME) of the flow configuration's rounds, waits and checks.",
    ),
    flake(
        "github.machinery",
        &MAYBE_TEXT,
        Is("null"),
        "github",
        "The App, one of burrow.github.apps, the machine's own jobs act as on GitHub; null for the user's own login.",
    ),
    flake(
        "updates.renovate.app",
        &MAYBE_TEXT,
        Fallback::Derived {
            says: "github.machinery",
            from: renovate_app,
        },
        "renovate",
        "The App Renovate acts as, and spends the allowance of: one of its own keeps a long pass from stalling every other job. Its bot authors Renovate's commits (gitAuthor) and is who the flow knows Renovate's PRs by (its renovate_login).",
    ),
    // What changes live, in proj's files.
    live(
        "proj.roles",
        &ROLES,
        r#"{"*": {"engine": "claude"}}"#,
        ROLES_OVERLAY,
        Write::Refused(ROLE_BY_ROLE),
        "Which engine runs each role (ROLE, ROLE@OWNER/REPO, * for every role, *@OWNER/REPO), and the engines a turn moves on to, in order (over: once the engine before has used pct percent of its meter, or is out of usage, the turn takes the first after it with room). The closest key wins: a named role over *, a repo's over the bare one.",
    ),
    live(
        "proj.models",
        &MODELS,
        r#"{"* claude": {"model": null, "effort": null}, "* claude-api": {"model": null, "effort": null}}"#,
        ROLES_OVERLAY,
        Write::Refused(MODEL_BY_MODEL),
        "Each role's model and effort on each engine (ROLE[@OWNER/REPO] ENGINE), keyed as proj.roles is; null is the engine's own setting. Each must be one proj.engineOffers lists.",
    ),
    live(
        "proj.engineOffers",
        &OFFERS,
        r#"{"claude": {"models": [], "efforts": ["low", "medium", "high", "xhigh", "max"]}, "claude-api": {"models": [], "efforts": ["low", "medium", "high", "xhigh", "max"]}}"#,
        ROLES_OVERLAY,
        Write::Refused(OFFER_BY_OFFER),
        "The models and efforts each engine offers on the machine: the only ones proj.models may name. Model ids live here, never in a tracked file.",
    ),
    live(
        "proj.engineSetups",
        &SETUPS,
        r#"{"active": null, "saved": {}}"#,
        ROLES_OVERLAY,
        Write::Refused(SETUP_BY_NAME),
        "Saved engine setups (proj engines save/use), each a named set of proj.roles and proj.models values, and the one in force.",
    ),
    live(
        "proj.enginePlugins",
        &INSTALLED_PLUGINS,
        "{}",
        ROLES_OVERLAY,
        Write::Refused(OWNERS_INSTALL),
        "Pinned engine plugins installed through the owner settings write door, with verified source, version, sha256, and validated describe models, efforts, and capabilities.",
    ),
    live(
        "proj.apiCredit",
        &CREDIT,
        "null",
        CREDIT_OVERLAY,
        Write::Refused(CREDIT_STAMPED),
        "The expiring API credit the claude-api engine spends (settings credit BUDGET RENEWS MONTHLY RESERVE, or off): budgetUsd is its balance at since (when it was set), renews the UTC day it expires and renews to monthlyUsd, again each month from that day, and reserveUsd is never spent. The engine has room while spent + reserve < budget and today's spend < (budget - spent before today) / UTC days left, today included. Null, or a value or turn cost that can't be read, is no room.",
    ),
    live(
        "proj.usageHolds",
        &HOLDS,
        "{}",
        ".usage-holds.json",
        Write::Refused(PROJ_HOLDS),
        "Active usage and login holds keyed by engine name (* for an owner pause over every engine): no turn on a held engine takes a slot until its hold ends. Empty object for none.",
    ),
];

impl Kind {
    /// Its JSON Schema.
    pub fn schema(&self) -> Value {
        match self {
            Kind::Bool => json!({"type": "boolean"}),
            Kind::Count { min } => json!({"type": "integer", "minimum": min}),
            Kind::Text => json!({"type": "string"}),
            Kind::Percent => json!({"type": "number", "minimum": 0, "maximum": 100}),
            Kind::Usd => json!({"type": "number", "minimum": 0}),
            Kind::Date => json!({"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"}),
            Kind::OneOf(words) => json!({"enum": words}),
            // As `check` takes it: the syntax, never a retired engine.
            Kind::Engine => json!({
                "type": "string",
                "pattern": "^[a-z0-9][a-z0-9-]*$",
                "not": {"enum": crate::roles::RETIRED_ENGINES},
            }),
            Kind::Repo => json!({"type": "string", "pattern": "^[^/\\s]+/[^/\\s]+$"}),
            Kind::Maybe(kind) => json!({"anyOf": [{"type": "null"}, kind.schema()]}),
            Kind::Omitted(kind) => kind.schema(),
            Kind::List(kind) => json!({"type": "array", "items": kind.schema()}),
            Kind::Map(kind) => json!({"type": "object", "additionalProperties": kind.schema()}),
            Kind::Record(fields) => json!({
                "type": "object",
                "properties": fields.iter().map(|f| (f.name.to_owned(), f.kind.schema())).collect::<Map<_, _>>(),
                "required": fields
                    .iter()
                    .filter(|f| !matches!(f.kind, Kind::Omitted(_)))
                    .map(|f| f.name)
                    .collect::<Vec<_>>(),
                "additionalProperties": false,
            }),
            Kind::Object => json!({"type": "object"}),
        }
    }

    /// Whether `value` is one of it, and where it isn't when not.
    pub fn check(&self, value: &Value) -> Result<(), String> {
        let wrong = || Err(format!("{value} is not {}", self.describe()));
        match (self, value) {
            (Kind::Bool, Value::Bool(_)) | (Kind::Text, Value::String(_)) => Ok(()),
            (Kind::Object, Value::Object(_)) => Ok(()),
            (Kind::Count { min }, Value::Number(n)) if n.as_u64().is_some_and(|n| n >= *min) => {
                Ok(())
            }
            (Kind::Percent, Value::Number(n))
                if n.as_f64().is_some_and(|n| (0.0..=100.0).contains(&n)) =>
            {
                Ok(())
            }
            (Kind::Usd, v @ Value::Number(_))
                if serde_json::from_value::<crate::credit::Cents>(v.clone()).is_ok() =>
            {
                Ok(())
            }
            (Kind::Date, Value::String(s)) if crate::credit::Day::parse(s).is_some() => Ok(()),
            (Kind::OneOf(words), Value::String(s)) if words.contains(&s.as_str()) => Ok(()),
            (Kind::Engine, Value::String(s))
                if crate::roles::valid_engine_name(s) && !crate::roles::retired_engine(s) =>
            {
                Ok(())
            }
            (Kind::Repo, Value::String(s)) if repo(s) => Ok(()),
            (Kind::Maybe(_), Value::Null) => Ok(()),
            (Kind::Maybe(kind), v) => kind.check(v),
            (Kind::Omitted(kind), v) => kind.check(v),
            (Kind::List(kind), Value::Array(items)) => items
                .iter()
                .enumerate()
                .try_for_each(|(i, v)| kind.check(v).map_err(|e| format!("[{i}]: {e}"))),
            (Kind::Map(kind), Value::Object(items)) => items
                .iter()
                .try_for_each(|(k, v)| kind.check(v).map_err(|e| format!("{k}: {e}"))),
            (Kind::Record(fields), Value::Object(items)) => {
                if let Some(k) = items.keys().find(|k| !fields.iter().any(|f| f.name == *k)) {
                    return Err(format!("{k}: no such field"));
                }
                fields.iter().try_for_each(|f| match items.get(f.name) {
                    Some(v) => f.kind.check(v).map_err(|e| format!("{}: {e}", f.name)),
                    None if matches!(f.kind, Kind::Omitted(_)) => Ok(()),
                    None => Err(format!("{}: missing", f.name)),
                })
            }
            _ => wrong(),
        }
    }

    fn describe(&self) -> String {
        match self {
            Kind::Bool => "true or false".into(),
            Kind::Count { min } => format!("a whole number from {min}"),
            Kind::Text => "text".into(),
            Kind::Percent => "a number from 0 to 100".into(),
            Kind::Usd => "dollars, 0 or more, to the cent".into(),
            Kind::Date => "a YYYY-MM-DD date".into(),
            Kind::OneOf(words) => format!("one of {}", words.join(", ")),
            Kind::Engine => "an engine plugin name ([a-z0-9][a-z0-9-]*)".into(),
            Kind::Repo => "OWNER/NAME".into(),
            Kind::Maybe(kind) => format!("null or {}", kind.describe()),
            Kind::Omitted(kind) => kind.describe(),
            Kind::List(kind) => format!("a list of {}", kind.describe()),
            Kind::Map(_) | Kind::Record(_) | Kind::Object => "an object".into(),
        }
    }
}

fn repo(s: &str) -> bool {
    matches!(s.split_once('/'), Some((owner, name))
        if !owner.is_empty() && !name.is_empty() && !name.contains('/')
            && !s.contains(char::is_whitespace))
}

/// The JSON Schema `settings show --json` is held to: every option once,
/// required, each with its value's type, its default, its help, its owner
/// (`x-owner`) and how it changes (`x-change`), and nothing else.
pub fn json_schema() -> Value {
    let options: Map<String, Value> = SETTINGS
        .iter()
        .map(|s| {
            let mut value = s.kind.schema();
            if let Some(default) = s.default_value() {
                value["default"] = default;
            }
            let help = match s.default {
                Fallback::Derived { says, .. } => format!("{} Default: {says}.", s.help),
                Fallback::Value(_) => s.help.to_owned(),
            };
            let origins: Vec<_> = s.origins().iter().map(|o| o.name()).collect();
            let entry = json!({
                "description": help,
                "x-owner": s.owner,
                "x-change": s.change.name(),
                "type": "object",
                "properties": {
                    "value": value,
                    "origin": {"enum": origins},
                    "file": {"type": "string"},
                },
                "required": ["value", "origin"],
                "additionalProperties": false,
            });
            (s.name.to_owned(), entry)
        })
        .collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "burrow settings",
        "description": "Every pipeline option in effect on the machine, and where its value came from.",
        "type": "object",
        "properties": {
            "options": {
                "type": "object",
                "properties": options,
                "required": SETTINGS.iter().map(|s| s.name).collect::<Vec<_>>(),
                "additionalProperties": false,
            },
        },
        "required": ["options"],
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_once_and_each_default_its_own_kind() {
        let mut names: Vec<_> = SETTINGS.iter().map(|s| s.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SETTINGS.len(), "a name declared twice");
        for s in SETTINGS {
            assert!(!s.help.is_empty() && !s.owner.is_empty(), "{}", s.name);
            if let Some(default) = s.default_value() {
                s.kind
                    .check(&default)
                    .unwrap_or_else(|e| panic!("{}: default: {e}", s.name));
            }
        }
    }

    /// The door writes only what the overlay keeps, each with a default
    /// `unset` puts back, and refuses the rest with a reason: every flake
    /// option with the flake's.
    #[test]
    fn only_the_overlays_options_are_written_and_the_rest_say_why() {
        for s in SETTINGS {
            match (s.write, s.change) {
                (Write::Overlay(_), Change::Live { file }) => {
                    assert_eq!(file, OVERLAY, "{}", s.name);
                    assert!(s.default_value().is_some(), "{}", s.name);
                }
                (Write::Overlay(_), Change::Deploy) => panic!("{}: a flake option", s.name),
                (Write::Refused(why), Change::Deploy) => assert_eq!(why, NIX, "{}", s.name),
                (Write::Refused(why), Change::Live { file }) => {
                    assert_ne!(file, OVERLAY, "{}: the overlay keeps it", s.name);
                    assert!(why.contains("settings ") || why.contains("proj "), "{why}");
                }
            }
        }
    }

    /// The exported schema refuses what `check` refuses of an engine name:
    /// a retired engine as well as bad syntax.
    #[test]
    fn the_engine_schema_excludes_what_check_refuses() {
        let schema = Kind::Engine.schema();
        for retired in crate::roles::RETIRED_ENGINES {
            assert!(Kind::Engine.check(&json!(retired)).is_err());
            assert!(
                schema["not"]["enum"]
                    .as_array()
                    .is_some_and(|e| e.contains(&json!(retired))),
                "{schema}"
            );
        }
        assert!(Kind::Engine.check(&json!("claude")).is_ok());
    }

    #[test]
    fn kinds_take_their_values_and_refuse_others() {
        assert!(HOLDS.check(&json!({})).is_ok());
        assert!(HOLDS.check(&Value::Null).is_err());
        let hold = json!({"until": 9, "since": 1, "owner": true, "reason": "r"});
        assert!(HOLD.check(&hold).is_ok());
        assert!(HOLDS.check(&json!({"claude": hold, "*": hold})).is_ok());
        let err = HOLD
            .check(&json!({"until": 9, "since": 1, "owner": true}))
            .unwrap_err();
        assert_eq!(err, "reason: missing");
        assert!(HOLD.check(&json!({"until": -1})).is_err());
        assert!(REPOS.check(&json!(["sam/box"])).is_ok());
        assert!(REPOS.check(&json!(["sam"])).is_err());
        assert!(AUTHORS.check(&json!([{"login": "sam", "id": 1}])).is_ok());
        assert!(AUTHORS.check(&json!([{"login": "sam", "id": 0}])).is_err());
        assert!(AUTHORS.check(&json!([{"login": "sam"}])).is_err());
        let credit = json!({"budgetUsd": 214.37, "renews": "2026-12-05", "monthlyUsd": 200, "reserveUsd": 5.5, "since": 1});
        assert!(CREDIT.check(&credit).is_ok());
        assert!(CREDIT.check(&Value::Null).is_ok());
        for (field, bad) in [
            ("budgetUsd", json!(1.005)),
            ("budgetUsd", json!(-1)),
            ("renews", json!("2026-12-5")),
            ("renews", json!("2026-02-30")),
            ("reserveUsd", json!("5")),
        ] {
            let mut value = credit.clone();
            value[field] = bad;
            let err = CREDIT.check(&value).unwrap_err();
            assert!(err.starts_with(&format!("{field}: ")), "{err}");
        }
        assert!(DRAIN.check(&json!("claude")).is_ok());
        assert!(DRAIN.check(&json!("antigravity")).is_ok());
        assert!(DRAIN.check(&json!("third-plugin")).is_ok());
        assert!(DRAIN.check(&json!("codex")).is_err());
        assert!(DRAIN.check(&json!("BadEngine")).is_err());
        assert!(SLOTS.check(&json!(0)).is_err());
        let err = MODELS
            .check(&json!({"fix claude": {"model": "m", "effort": 3}}))
            .unwrap_err();
        assert!(err.starts_with("fix claude: effort: "), "{err}");
        assert!(ROLES.check(&json!({"fix": {"engine": "claude"}})).is_ok());
        assert!(
            ROLES
                .check(&json!({"fix": {"engine": "antigravity"}}))
                .is_ok()
        );
        let err = ROLES
            .check(&json!({"fix": {"engine": "Bad Engine"}}))
            .unwrap_err();
        assert!(err.starts_with("fix: engine: "), "{err}");
    }

    #[test]
    fn the_json_schema_requires_every_option_and_no_other() {
        let schema = json_schema();
        let options = &schema["properties"]["options"];
        assert_eq!(options["additionalProperties"], false);
        let required: Vec<_> = options["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        let names: Vec<_> = SETTINGS.iter().map(|s| s.name).collect();
        assert_eq!(required, names);
        let rounds = &options["properties"]["autoland.rounds"];
        assert_eq!(rounds["x-change"], "deploy");
        assert_eq!(rounds["x-owner"], "autoland");
        assert_eq!(rounds["properties"]["value"]["default"], 5);
        let roles = &options["properties"]["proj.roles"];
        assert_eq!(roles["x-change"], "live");
        assert_eq!(
            roles["properties"]["origin"]["enum"],
            json!(["default", "live"])
        );
    }
}
