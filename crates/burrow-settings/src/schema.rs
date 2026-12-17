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
    /// A GitHub repository, OWNER/NAME.
    Repo,
    /// The kind, or null for none.
    Maybe(&'static Kind),
    List(&'static Kind),
    /// Any keys, each with a value of the kind.
    Map(&'static Kind),
    /// These fields, every one of them required, and no other.
    Record(&'static [Field]),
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
    /// Its default.
    pub fn default_value(&self) -> Option<Value> {
        match self.default {
            Fallback::Value(text) => Some(
                serde_json::from_str(text)
                    .unwrap_or_else(|e| panic!("{}: default {text}: {e}", self.name)),
            ),
        }
    }

    /// Its default given the other options' values.
    pub fn default_given(&self, _values: &Values) -> Option<Value> {
        self.default_value()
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

/// The one runtime settings overlay, under `burrow.stateDir`.
const OVERLAY: &str = "settings/overlay.json";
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
const MAYBE_TEXT: Kind = Kind::Maybe(&Kind::Text);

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

/// Every option, in the order `settings show` lists them.
pub static SETTINGS: &[Setting] = &[
    // Doors: who may drive the machine's settings issue door.
    flake(
        "authors",
        &AUTHORS,
        Is("[]"),
        "doors",
        "GitHub accounts ({login, id}) authorized to drive this machine's settings issue door; only the positive numeric account id grants access.",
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
    flake(
        "github.machinery",
        &MAYBE_TEXT,
        Is("null"),
        "github",
        "The App, one of burrow.github.apps, the machine's own jobs act as on GitHub; null for the user's own login.",
    ),
];

impl Kind {
    /// Its JSON Schema.
    pub fn schema(&self) -> Value {
        match self {
            Kind::Bool => json!({"type": "boolean"}),
            Kind::Count { min } => json!({"type": "integer", "minimum": min}),
            Kind::Text => json!({"type": "string"}),
            Kind::Repo => json!({"type": "string", "pattern": "^[^/\\s]+/[^/\\s]+$"}),
            Kind::Maybe(kind) => json!({"anyOf": [{"type": "null"}, kind.schema()]}),
            Kind::List(kind) => json!({"type": "array", "items": kind.schema()}),
            Kind::Map(kind) => json!({"type": "object", "additionalProperties": kind.schema()}),
            Kind::Record(fields) => json!({
                "type": "object",
                "properties": fields.iter().map(|f| (f.name.to_owned(), f.kind.schema())).collect::<Map<_, _>>(),
                "required": fields
                    .iter()
                    .map(|f| f.name)
                    .collect::<Vec<_>>(),
                "additionalProperties": false,
            }),
        }
    }

    /// Whether `value` is one of it, and where it isn't when not.
    pub fn check(&self, value: &Value) -> Result<(), String> {
        let wrong = || Err(format!("{value} is not {}", self.describe()));
        match (self, value) {
            (Kind::Bool, Value::Bool(_)) | (Kind::Text, Value::String(_)) => Ok(()),
            (Kind::Count { min }, Value::Number(n)) if n.as_u64().is_some_and(|n| n >= *min) => {
                Ok(())
            }
            (Kind::Repo, Value::String(s)) if repo(s) => Ok(()),
            (Kind::Maybe(_), Value::Null) => Ok(()),
            (Kind::Maybe(kind), v) => kind.check(v),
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
            Kind::Repo => "OWNER/NAME".into(),
            Kind::Maybe(kind) => format!("null or {}", kind.describe()),
            Kind::List(kind) => format!("a list of {}", kind.describe()),
            Kind::Map(_) | Kind::Record(_) => "an object".into(),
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

    #[test]
    fn kinds_take_their_values_and_refuse_others() {
        assert!(REPOS.check(&json!(["sam/box"])).is_ok());
        assert!(REPOS.check(&json!(["sam"])).is_err());
        assert!(AUTHORS.check(&json!([{"login": "sam", "id": 1}])).is_ok());
        assert!(AUTHORS.check(&json!([{"login": "sam", "id": 0}])).is_err());
        assert_eq!(
            AUTHORS.check(&json!([{"login": "sam"}])).unwrap_err(),
            "[0]: id: missing"
        );
        assert_eq!(
            AUTHORS
                .check(&json!([{"login": "sam", "id": 1, "extra": true}]))
                .unwrap_err(),
            "[0]: extra: no such field"
        );
        assert!(MAYBE_TEXT.check(&Value::Null).is_ok());
        assert!(MAYBE_TEXT.check(&json!("app")).is_ok());
        assert!(MAYBE_TEXT.check(&json!(1)).is_err());

        let overrides = Kind::Map(&Kind::Bool);
        assert!(overrides.check(&json!({"sam/box": false})).is_ok());
        assert!(overrides.check(&json!({"sam/box": "no"})).is_err());

        let until = Kind::Maybe(&Kind::Count { min: 0 });
        assert!(until.check(&Value::Null).is_ok());
        assert!(until.check(&json!(0)).is_ok());
        assert!(until.check(&json!(-1)).is_err());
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
        let allowed = &options["properties"]["settings.allowed"];
        assert_eq!(allowed["x-change"], "deploy");
        assert_eq!(allowed["x-owner"], "proj");
        assert_eq!(allowed["properties"]["value"]["default"], json!([]));
        let overrides = &options["properties"]["settings.repositoryOverrides"];
        assert_eq!(overrides["x-change"], "live");
        assert_eq!(
            overrides["properties"]["origin"]["enum"],
            json!(["default", "live"])
        );
    }
}
