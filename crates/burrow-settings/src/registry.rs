//! The roles burrow's own code starts turns as, in one place: each one's
//! name and what it is, never which engine, model or effort runs it. That
//! stays the role settings' ([`crate::roles`]), live in the overlay.
//!
//! A role a machine's flake starts on its own (an inbox label's role, the
//! inbox's `ownerRole`, or one `burrow.settings.extraRoles` names for a unit
//! of its own) isn't here: the flake declares it, and the settings carry it
//! as [`Config::host_roles`]. A known role is one of the two; `proj run`
//! starts no other ([`Config::check_role`]), and the read commands call any
//! other name a role setting keys unregistered, a notice and never an error.
//! `names.json` beside this file lists the registered names and which ones
//! are [`Class::Manual`] for the modules' assertions, held to [`REGISTRY`] by its tests.
//!
//! Where each is started, for whoever adds the next one:
//!
//! | Role | Started by |
//! |---|---|
//! | `triage`, `planner` | proj's inbox sorting (`inbox/triage.rs`; `planner` when `burrow.proj.inbox.planning`) |
//! | `machine-inbox` | proj's inbox, for an issue a bot opened (`inbox.rs`) |
//! | `stuck` | proj's inbox unstick lane, and the fix broker's `job` kind (`burrow.autoland.plugins.job.role`) |
//! | `fix` | the fix broker (`burrow.autoland.plugins.fix.role`) |
//! | `judge` | the judge's looks (`burrow.autoland.plugins.judge.role`) |
//! | `review` | the machine reviewer's looks (`burrow.autoland.reviewer.role`) |
//! | `update` | HOST-update's jobs, a flaky VM test's included (`burrow-update`) |
//! | `backup` | `burrow-backup` |
//! | `firmware` | `burrow-ops`' firmware review |
//! | `watchdog` | `burrow-watchdog`'s ladder |
//! | `advisory` | `burrow-deps`' advisory watch |
//! | `renovate-sweep` | `burrow-deps`' Renovate sweep |
//! | `manual` | a `proj run` someone starts by hand with no `--role` (`cmd/run.rs`) |

use crate::Config;
use crate::pipeline::Layer;

/// What kind of work a role's turns are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Reads an issue and decides where it goes.
    Sort,
    /// Keeps the machine and its dependencies running.
    Upkeep,
    /// Changes a repository's code.
    Code,
    /// Reviews a PR's change.
    Review,
    /// Judges a finding or a dispute.
    Judge,
    /// Whatever someone who started it by hand asks: never the machine's
    /// own work, so its starter, not its name, says how it's admitted.
    Manual,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Sort => "sort",
            Class::Upkeep => "upkeep",
            Class::Code => "code",
            Class::Review => "review",
            Class::Judge => "judge",
            Class::Manual => "manual",
        }
    }
}

/// Where a role's turn runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// A proj job.
    Job,
    /// One of the machine reviewer's looks.
    ReviewLook,
    /// One of the judge's looks.
    JudgeLook,
}

impl Surface {
    pub fn name(self) -> &'static str {
        match self {
            Surface::Job => "job",
            Surface::ReviewLook => "review-look",
            Surface::JudgeLook => "judge-look",
        }
    }
}

/// The Conary flow plugin kind a role answers for, as the flow manifest
/// keys it (`modules/autoland/shadow.nix`'s `roles`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Fix,
    Job,
    Judge,
}

impl Flow {
    pub fn name(self) -> &'static str {
        match self {
            Flow::Fix => "fix",
            Flow::Job => "job",
            Flow::Judge => "judge",
        }
    }
}

/// One registered role: what it is, never what runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub class: Class,
    pub surface: Surface,
    /// The registered role it stands in for, when one does.
    pub parent: Option<&'static str>,
    /// The pipeline layer its turns are admitted in, when burrow's code
    /// fixes one; none when its starters differ.
    pub admission: Option<Layer>,
    /// The flow plugin kind it answers for, when it does.
    pub flow: Option<Flow>,
}

const fn entry(name: &'static str, class: Class, surface: Surface) -> Entry {
    Entry {
        name,
        class,
        surface,
        parent: None,
        admission: Some(Layer::Jobs),
        flow: None,
    }
}

/// Every role burrow's code starts, by name.
pub const REGISTRY: &[Entry] = &[
    entry("advisory", Class::Upkeep, Surface::Job),
    entry("backup", Class::Upkeep, Surface::Job),
    entry("firmware", Class::Upkeep, Surface::Job),
    Entry {
        admission: Some(Layer::Proofs),
        flow: Some(Flow::Fix),
        ..entry("fix", Class::Code, Surface::Job)
    },
    Entry {
        admission: Some(Layer::Review),
        flow: Some(Flow::Judge),
        ..entry("judge", Class::Judge, Surface::JudgeLook)
    },
    entry("machine-inbox", Class::Code, Surface::Job),
    Entry {
        // Held by no pipeline level when someone starts it by hand, and the
        // machine's work like any other started from inside a job of its own.
        admission: None,
        ..entry(MANUAL, Class::Manual, Surface::Job)
    },
    Entry {
        // The sorting job when the inbox plans: it sorts in triage's place.
        parent: Some("triage"),
        ..entry("planner", Class::Sort, Surface::Job)
    },
    entry("renovate-sweep", Class::Upkeep, Surface::Job),
    Entry {
        admission: Some(Layer::Review),
        ..entry("review", Class::Review, Surface::ReviewLook)
    },
    Entry {
        // `proofs` from the fix broker's job kind, `jobs` from the inbox's
        // unstick lane.
        admission: None,
        flow: Some(Flow::Job),
        ..entry("stuck", Class::Code, Surface::Job)
    },
    entry("triage", Class::Sort, Surface::Job),
    entry("update", Class::Upkeep, Surface::Job),
    entry("watchdog", Class::Upkeep, Surface::Job),
];

/// The role a `proj run` with no `--role` runs as.
pub const MANUAL: &str = "manual";

/// The registered role named NAME.
pub fn find(name: &str) -> Option<&'static Entry> {
    REGISTRY.iter().find(|e| e.name == name)
}

/// Whether NAME is a role whose turns are work someone started by hand.
pub fn manual(name: &str) -> bool {
    find(name).is_some_and(|e| e.class == Class::Manual)
}

/// The roles HOST declares beyond the registry's, in name order.
pub fn host_names(host: &[String]) -> Vec<&str> {
    let mut names: Vec<&str> = host
        .iter()
        .map(String::as_str)
        .filter(|name| find(name).is_none())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// NAME, as a role a job may start as on a machine whose flake declares
/// HOST: a known one, or an error that names every known one.
pub fn check(name: &str, host: &[String]) -> Result<(), String> {
    if find(name).is_some() || host.iter().any(|r| r == name) {
        return Ok(());
    }
    let registered: Vec<&str> = REGISTRY.iter().map(|e| e.name).collect();
    let declared = host_names(host);
    let declared = if declared.is_empty() {
        "none".to_owned()
    } else {
        declared.join(", ")
    };
    Err(format!(
        "unknown role {name:?}: a role is registered ({}) or declared by this machine's flake ({declared}; {HOST_SOURCES})",
        registered.join(", ")
    ))
}

impl Config {
    /// Whether NAME is a role this machine's flake declares that burrow's
    /// code doesn't register.
    pub fn host_role(&self, name: &str) -> bool {
        find(name).is_none() && self.host_roles.iter().any(|r| r == name)
    }

    /// Whether NAME is a role this machine starts: registered, or declared
    /// by its flake.
    pub fn known_role(&self, name: &str) -> bool {
        check(name, &self.host_roles).is_ok()
    }

    /// The roles this machine's flake declares beyond the registry's.
    pub fn host_role_names(&self) -> Vec<&str> {
        host_names(&self.host_roles)
    }

    /// NAME, as a role a job may start as here ([`check`]).
    pub fn check_role(&self, name: &str) -> Result<(), String> {
        check(name, &self.host_roles)
    }

    /// What a role name is to the registry and this machine's flake, for
    /// the read commands.
    pub fn describe_role(&self, name: &str) -> String {
        if self.host_role(name) {
            return format!("{name} is {HOST}");
        }
        describe(name)
    }
}

/// What a role name is to the registry, for the read commands.
pub fn describe(name: &str) -> String {
    match find(name) {
        Some(e) => {
            let mut said = format!(
                "{} is registered: class {}, surface {}",
                e.name,
                e.class.name(),
                e.surface.name()
            );
            if let Some(parent) = e.parent {
                said += &format!(", in {parent}'s place");
            }
            said += &match e.admission {
                Some(layer) => format!(", admitted in {}", layer.name()),
                None if e.class == Class::Manual => {
                    ", held by no pipeline level when started by hand".into()
                }
                None => ", admitted in its starter's layer".into(),
            };
            if let Some(flow) = e.flow {
                said += &format!(", answers the flow's {}", flow.name());
            }
            said
        }
        None if name == "*" => "* is every role, not one".into(),
        None => format!("{name} is {UNREGISTERED}"),
    }
}

/// Where a machine's flake declares a role of its own.
const HOST_SOURCES: &str = "burrow.settings.extraRoles, an inbox label's role in burrow.proj.inbox.roles, or burrow.proj.inbox.ownerRole";

/// What a role this machine's flake declares is said to be.
pub(crate) const HOST: &str = "this machine's own: no burrow code starts it, its flake declares it, and it resolves as any name does";

/// What an unregistered name is said to be.
pub(crate) const UNREGISTERED: &str = "unregistered: neither burrow's code nor this machine's flake starts it (burrow.settings.extraRoles declares a flake's own), so no job starts as it, and it resolves as any name does";

#[cfg(test)]
mod tests;
