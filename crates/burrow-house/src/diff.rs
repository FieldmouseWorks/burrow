//! What a PR's diff holds that the rules read, from the comparison of its
//! base and head: two commits, which never change.

use std::collections::HashMap;

use serde_json::Value;

use crate::github::GitHub;
use crate::rules::{self, AllowList, Language};

/// The most files GitHub lists in a comparison. Past that, what it leaves
/// out could break any rule, so a PR that long needs every line.
pub const LISTED: usize = 300;

#[derive(Debug, Default)]
pub struct Diff {
    /// How many files GitHub listed.
    pub listed: usize,
    /// Files that become Python: added, copied, or Python where they
    /// weren't, whatever their lines.
    pub new_python: Vec<String>,
    /// Lines added to Python and shell, net of every line taken out of
    /// either, files that stop being either included. A file that becomes
    /// shell counts its whole length here, so glue passes and a feature in
    /// bash doesn't, however it got there.
    pub growth: i64,
    /// Non-test code files pushed across the limit by this PR (over it at
    /// the head, and at or under it, absent, non-code or test at the merge
    /// base), with their length at the head.
    pub crossed: Vec<(String, usize)>,
    /// Unwaived non-test code files already over the limit at the merge base
    /// whose non-test code grew further at the head, with their length there.
    pub already_over: Vec<(String, usize)>,
    /// AGENTS.md files whose own part (outside the house blocks) the PR
    /// leaves longer than it found it and past `rules::GUIDE` lines at its
    /// head, with their own lines there.
    pub guides: Vec<(String, usize)>,
    /// Files with a line the PR adds that sets up a timer, outside Markdown
    /// and comments. A file GitHub gives no patch for is read whole.
    pub timers: Vec<String>,
    /// Nix files among `timers` where no line the PR adds says
    /// `timerReason`: a warning, not a rule (I4 in docs/CANON.md).
    pub unreasoned: Vec<String>,
    /// Files with a line the PR adds that names a model.
    pub models: Vec<String>,
}

/// Files' content as GitHub has it, each read once.
struct Contents<'a> {
    gh: &'a dyn GitHub,
    read: HashMap<(String, String), Vec<u8>>,
}

impl Contents<'_> {
    fn get(&mut self, path: &str, at: &str) -> Result<&[u8], String> {
        let key = (path.to_owned(), at.to_owned());
        if !self.read.contains_key(&key) {
            let content = self.gh.content(path, at)?;
            self.read.insert(key.clone(), content);
        }
        Ok(&self.read[&key])
    }

    /// How many lines a file has at a commit, a last one with no newline
    /// included.
    fn length(&mut self, path: &str, at: &str) -> Result<usize, String> {
        Ok(rules::line_count(self.get(path, at)?))
    }

    /// How many non-test code lines a file has at a commit.
    fn code_length(&mut self, path: &str, at: &str) -> Result<usize, String> {
        Ok(rules::code_lines(path, self.get(path, at)?))
    }

    /// An AGENTS.md's own lines at a commit.
    fn own_lines(&mut self, path: &str, at: &str) -> Result<usize, String> {
        Ok(crate::sync::blocks::own_lines(self.get(path, at)?))
    }

    /// A file's text at a commit, or None for a binary one: one with a NUL
    /// byte, as git tells them apart.
    fn text(&mut self, path: &str, at: &str) -> Result<Option<String>, String> {
        let content = self.get(path, at)?;
        Ok((!content.contains(&0)).then(|| String::from_utf8_lossy(content).into_owned()))
    }

    /// A path's language at a commit: by its name, or with no extension, by
    /// its shebang there. No answer from GitHub is an error, never "not a
    /// script".
    fn language(&mut self, path: &str, at: &str) -> Result<Option<Language>, String> {
        match rules::by_name(path) {
            Some(language) => Ok(language),
            None => Ok(rules::by_shebang(self.get(path, at)?)),
        }
    }
}

fn text<'a>(file: &'a Value, key: &str) -> &'a str {
    file[key].as_str().unwrap_or_default()
}

struct FileInfo<'a> {
    status: &'a str,
    file: &'a str,
    previous: &'a str,
    added: i64,
    removed: i64,
    new_file: bool,
}

fn check_file_size(
    diff: &mut Diff,
    contents: &mut Contents,
    info: &FileInfo,
    refs: (&str, &str),
    head_language: Option<Option<Language>>,
    lines: usize,
    file_size_allow: &AllowList,
) -> Result<(), String> {
    let (origin, head) = refs;
    let became_code = info.status == "renamed"
        && (rules::is_test(info.previous)
            || !rules::is_code(info.previous, contents.language(info.previous, origin)?));
    let maybe_grew = info.added > info.removed || (info.added > 0 && info.file.ends_with(".rs"));
    if info.status == "removed"
        || !(info.new_file || maybe_grew || became_code)
        || rules::is_test(info.file)
        || file_size_allow.matches(info.file)
    {
        return Ok(());
    }
    let now = match head_language {
        Some(lang) => lang,
        None => contents.language(info.file, head)?,
    };
    if !rules::is_code(info.file, now) {
        return Ok(());
    }
    let length = contents.code_length(info.file, head)?;
    if length > lines {
        let had = if info.new_file || rules::is_test(info.previous) {
            0
        } else {
            let prev_lang = contents.language(info.previous, origin)?;
            if rules::is_code(info.previous, prev_lang) {
                contents.code_length(info.previous, origin)?
            } else {
                0
            }
        };
        if had <= lines {
            diff.crossed.push((info.file.to_owned(), length));
        } else if length > had {
            diff.already_over.push((info.file.to_owned(), length));
        }
    }
    Ok(())
}

/// Read the diff of `head` over `base`, where `lines` is how long a non-test
/// code file may grow and the allow lists hold standing per-path waivers.
pub fn read(
    gh: &dyn GitHub,
    base: &str,
    head: &str,
    lines: usize,
    rust_first_allow: &AllowList,
    file_size_allow: &AllowList,
) -> Result<Diff, String> {
    let compare = gh.compare(base, head)?;
    // The diff's old side: the merge base, never the base branch's tip,
    // which may have moved on.
    let origin = compare["merge_base_commit"]["sha"]
        .as_str()
        .ok_or("the comparison has no merge base")?;
    let files = compare["files"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut contents = Contents {
        gh,
        read: HashMap::new(),
    };
    let mut diff = Diff {
        listed: files.len(),
        ..Diff::default()
    };
    for f in files {
        let (status, file) = (text(f, "status"), text(f, "filename"));
        let previous = f["previous_filename"].as_str().unwrap_or(file);
        let added = f["additions"].as_i64().unwrap_or_default();
        let removed = f["deletions"].as_i64().unwrap_or_default();
        // A copy is a new file, like one added: it has no old side, and
        // every line of it is the PR's.
        let new_file = matches!(status, "added" | "copied");
        let was_waived = !new_file && rust_first_allow.matches(previous);
        let now_waived = status != "removed" && rust_first_allow.matches(file);
        let mut head_language: Option<Option<Language>> = None;
        if !now_waived {
            let was = if new_file || was_waived {
                None
            } else {
                contents.language(previous, origin)?
            };
            let now = match status {
                "removed" => None,
                _ => {
                    let lang = contents.language(file, head)?;
                    head_language = Some(lang);
                    lang
                }
            };
            match (was, now) {
                (Some(Language::Python), Some(_))
                | (Some(Language::Shell), Some(Language::Shell)) => {
                    diff.growth += added - removed;
                }
                (_, Some(Language::Python)) => diff.new_python.push(file.to_owned()),
                (None, Some(Language::Shell)) => {
                    diff.growth += i64::try_from(contents.length(file, head)?).unwrap_or(i64::MAX);
                }
                (Some(_), None) => diff.growth -= removed,
                (None, None) => {}
            }
        }
        let info = FileInfo {
            status,
            file,
            previous,
            added,
            removed,
            new_file,
        };
        check_file_size(
            &mut diff,
            &mut contents,
            &info,
            (origin, head),
            head_language,
            lines,
            file_size_allow,
        )?;
        if status != "removed" && rules::is_guide(file) {
            let own = contents.own_lines(file, head)?;
            let had = match (new_file, rules::is_guide(previous)) {
                (false, true) => contents.own_lines(previous, origin)?,
                _ => 0,
            };
            if own > rules::GUIDE && own > had {
                diff.guides.push((file.to_owned(), own));
            }
        }
        let old = (!new_file).then_some((previous, origin));
        let new = adding(f, &mut contents, old, head)?;
        let lower = file.to_lowercase();
        let markdown = lower.ends_with(".md") || lower.ends_with(".markdown");
        if !markdown && new.iter().any(|l| rules::timer(l) && !rules::comment(l)) {
            diff.timers.push(file.to_owned());
            if lower.ends_with(".nix") && !new.iter().any(|l| l.contains(rules::TIMER_REASON)) {
                diff.unreasoned.push(file.to_owned());
            }
        }
        if new.iter().any(|l| rules::model(l)) {
            diff.models.push(file.to_owned());
        }
    }
    Ok(diff)
}

/// The lines a file's diff adds: every line of a copy, whose patch shows
/// only what changed from its source, and otherwise its patch's. GitHub
/// gives no patch for a binary file or one whose diff is too big to show,
/// and can give one with fewer added lines than it counts, so then they're
/// the lines its head has more of than its old side (`was`, a path at the
/// merge base, none for a new file). A binary file adds none.
fn adding(
    f: &Value,
    contents: &mut Contents,
    was: Option<(&str, &str)>,
    head: &str,
) -> Result<Vec<String>, String> {
    let (status, file) = (text(f, "status"), text(f, "filename"));
    let additions = f["additions"].as_i64().unwrap_or_default();
    if status != "copied" {
        if let Some(patch) = f["patch"].as_str() {
            let added: Vec<String> = patch
                .lines()
                .filter_map(|l| l.strip_prefix('+'))
                .map(str::to_owned)
                .collect();
            if i64::try_from(added.len()).unwrap_or(i64::MAX) >= additions {
                return Ok(added);
            }
        }
        if status == "removed" || additions == 0 {
            return Ok(vec![]);
        }
    }
    let Some(now) = contents.text(file, head)? else {
        return Ok(vec![]);
    };
    let mut had: HashMap<String, usize> = HashMap::new();
    if let Some((path, at)) = was {
        for line in contents.text(path, at)?.unwrap_or_default().lines() {
            *had.entry(line.to_owned()).or_default() += 1;
        }
    }
    let mut added = vec![];
    for line in now.lines() {
        match had.get_mut(line) {
            Some(n) if *n > 0 => *n -= 1,
            _ => added.push(line.to_owned()),
        }
    }
    Ok(added)
}
