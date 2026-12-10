//! The settings' facts, from burrow-settings' schema: an option's value and
//! the file a live one is kept in are stated only in the generated reference.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use burrow_settings::reference::PATH;
use burrow_settings::schema::{Change, Kind, SETTINGS, Setting};
use regex::{Regex, escape};
use serde_json::Value;

use crate::{Fact, Finding, Fix, Near, sentences};

/// How close to its name a value has to be to be the option's: a few
/// words, as in "(default 2)" or "defaults to false".
const NEAR: usize = 24;

/// Words that state a value: a number standing alone, a number word, a
/// JSON constant, or an allowed word. `one` is left out: "one
/// project" is how the guidance counts things, not a setting's value.
/// Word boundaries include Markdown delimiters and compact assignments,
/// while excluding digits embedded in unrelated words such as `worker4`.
const VALUE: &str =
    r"(?i)\b(?:\d+|two|three|four|five|six|seven|eight|nine|ten|twelve|true|false|null)\b";

/// Every option's facts: named with a value, and a live one's file.
pub fn facts() -> Vec<Fact> {
    SETTINGS
        .iter()
        .flat_map(|s| {
            let valued = Fact {
                what: format!("`{}` with a value", s.name),
                owner: PATH,
                names: names(s),
                with: Some(Near {
                    pattern: values(s),
                    chars: NEAR,
                }),
            };
            let file = match s.change {
                Change::Live { file } => Some(Fact {
                    what: format!("where `{}` is kept (`{file}`)", s.name),
                    owner: PATH,
                    names: path(file),
                    with: None,
                }),
                Change::Deploy => None,
            };
            [Some(valued), file].into_iter().flatten()
        })
        .collect()
}

/// A file's path, whole: `roles` isn't `roles-old`, but a directory's
/// path (`roles.d/`) takes any name in it. No live option is kept in a
/// directory today; the tests below hold the rule for the next one.
fn path(file: &str) -> Regex {
    let end = if file.ends_with('/') {
        ""
    } else {
        r"(?:$|[^\w-])"
    };
    Regex::new(&format!("{}{end}", escape(file))).expect("an escaped path is a regex")
}

/// How the guidance names the option: its name or a dotted tail of it of
/// two parts or more, `burrow.` before it or not, or its last part alone
/// when that's a word of its own making (`maxJobs`, not `rounds`). A one-part
/// lowercase option (`authors`) needs the `burrow.` prefix so ordinary prose
/// mentioning authors isn't mistaken for the setting.
fn names(s: &Setting) -> Regex {
    let parts: Vec<_> = s.name.split('.').collect();
    let pattern = if parts.len() == 1 {
        let last = parts[0];
        if last.chars().any(|c| c.is_ascii_uppercase()) {
            format!(r"(?:burrow\.)?{}", escape(last))
        } else {
            format!(r"burrow\.{}", escape(last))
        }
    } else {
        let mut tails: Vec<String> = (0..parts.len() - 1)
            .map(|i| escape(&parts[i..].join(".")))
            .collect();
        let last = parts[parts.len() - 1];
        if last.chars().any(|c| c.is_ascii_uppercase()) {
            tails.push(escape(last));
        }
        format!(r"(?:burrow\.)?(?:{})", tails.join("|"))
    };
    Regex::new(&format!(r"(?:^|[^\w.]){pattern}(?:$|[^\w.]|\.(?:\s|$))"))
        .expect("an option's names are a regex")
}

/// What states its value: any of [`VALUE`], a word its kind allows, or
/// its schema's JSON collection default (which may contain no value words).
fn values(s: &Setting) -> Regex {
    let words: Vec<_> = words(s.kind).iter().map(|w| escape(w)).collect();
    let own = if words.is_empty() {
        String::new()
    } else {
        format!(r"|\b(?:{})\b", words.join("|"))
    };
    let engine = if has_engine(s.kind) {
        r"|(?i)\bdefaults?\s+to\s+`?[a-z0-9][a-z0-9-]*`?"
    } else {
        ""
    };
    let collection = s
        .default_value()
        .filter(|value| value.is_array() || value.is_object())
        .map(|value| format!(r"|(?:^|[^\]]){}", collection(&value)))
        .unwrap_or_default();
    Regex::new(&format!("{VALUE}{own}{engine}{collection}")).expect("values are a regex")
}

/// A JSON collection as Markdown may spell it: any whitespace between its
/// tokens (`[ ]`, `{ }`, one item a line), and any punctuation escaped
/// with a backslash, as a table cell escapes `|`. Not right after a `]`:
/// `[name][]` is a collapsed reference link, not an empty list.
fn collection(value: &Value) -> String {
    let join = |items: Vec<String>| items.join(&format!(r"\s*{}\s*", markdown(",")));
    match value {
        Value::Array(items) => format!(
            r"{}\s*{}\s*{}",
            markdown("["),
            join(items.iter().map(collection).collect()),
            markdown("]")
        ),
        Value::Object(map) => format!(
            r"{}\s*{}\s*{}",
            markdown("{"),
            join(
                map.iter()
                    .map(|(k, v)| {
                        format!(
                            r"{}\s*{}\s*{}",
                            markdown(&Value::String(k.clone()).to_string()),
                            markdown(":"),
                            collection(v)
                        )
                    })
                    .collect()
            ),
            markdown("}")
        ),
        scalar => markdown(&scalar.to_string()),
    }
}

/// `text` literally, each ASCII punctuation mark in it with or without the
/// backslash that escapes it in Markdown.
fn markdown(text: &str) -> String {
    text.chars()
        .map(|c| {
            let literal = escape(&c.to_string());
            if c.is_ascii_punctuation() {
                format!(r"\\?{literal}")
            } else {
                literal
            }
        })
        .collect()
}

fn words(kind: &Kind) -> &'static [&'static str] {
    match kind {
        Kind::OneOf(words) => words,
        Kind::Maybe(kind) | Kind::List(kind) => words(kind),
        _ => &[],
    }
}

fn has_engine(kind: &Kind) -> bool {
    match kind {
        Kind::Engine => true,
        Kind::Maybe(kind) | Kind::List(kind) => has_engine(kind),
        _ => false,
    }
}

/// In the repo that owns both the house blocks and the settings reference
/// (burrow), its own AGENTS.md tells agents to read pipeline options with
/// `proj settings show`, never bare `settings show`. Checking it here holds
/// AGENTS.md-only changes to it on the docs lane without rebuilding the Rust
/// test suite.
pub fn check_read_door(root: &Path) -> Result<Vec<Finding>, String> {
    if !root.join("house").is_dir() || !root.join(PATH).is_file() {
        return Ok(Vec::new());
    }
    let path = root.join("AGENTS.md");
    let agents = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut found = Vec::new();
    let mut has_proj_door = false;
    for (line, sentence) in sentences(&agents) {
        if sentence.contains("read them with `proj settings show`") {
            has_proj_door = true;
        }
        if sentence.contains("read them with `settings show`") {
            found.push(Finding {
                file: "AGENTS.md".to_owned(),
                line,
                what: "names the wrong settings read door (`settings show`)".to_owned(),
                owner: PATH.to_owned(),
                fix: Fix::Door,
            });
        }
    }
    if !has_proj_door {
        found.push(Finding {
            file: "AGENTS.md".to_owned(),
            line: 1,
            what: "omits the settings read door (`proj settings show`)".to_owned(),
            owner: PATH.to_owned(),
            fix: Fix::Door,
        });
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::path;

    #[test]
    fn a_file_is_whole_and_a_directory_takes_any_name_in_it() {
        let file = path("roles");
        assert!(file.is_match("in `roles`: one line"));
        assert!(!file.is_match("the `roles-old` file"));
        let dir = path("roles.d/");
        assert!(dir.is_match("beside it in `roles.d/NAME`:"));
        assert!(!dir.is_match("the `roles.d` link"));
    }
}
