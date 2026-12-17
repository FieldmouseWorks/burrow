//! What a PR's diff holds that the rules read, from the comparison of its
//! base and head: two commits, which never change.

use std::collections::HashMap;

use serde_json::Value;

use crate::github::GitHub;
use crate::rules::{self, AllowList, Language};

#[derive(Debug, Default)]
pub struct Diff {
    /// Non-test code files pushed across the limit by this PR (over it at
    /// the head, and at or under it, absent, non-code or test at the merge
    /// base), with their length at the head.
    pub crossed: Vec<(String, usize)>,
    /// Unwaived non-test code files already over the limit at the merge base
    /// whose non-test code grew further at the head, with their length there.
    pub already_over: Vec<(String, usize)>,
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

    /// How many non-test code lines a file has at a commit.
    fn code_length(&mut self, path: &str, at: &str) -> Result<usize, String> {
        Ok(rules::code_lines(path, self.get(path, at)?))
    }

    /// A path's language at a commit: by its name, or with no extension, by
    /// its shebang there. No answer from GitHub is an error.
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
    let now = contents.language(info.file, head)?;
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
/// code file may grow and `file_size_allow` holds standing per-path waivers.
pub fn read(
    gh: &dyn GitHub,
    base: &str,
    head: &str,
    lines: usize,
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
    let mut diff = Diff::default();
    for f in files {
        let (status, file) = (text(f, "status"), text(f, "filename"));
        let previous = f["previous_filename"].as_str().unwrap_or(file);
        let added = f["additions"].as_i64().unwrap_or_default();
        let removed = f["deletions"].as_i64().unwrap_or_default();
        let new_file = matches!(status, "added" | "copied");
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
            lines,
            file_size_allow,
        )?;
    }
    Ok(diff)
}
