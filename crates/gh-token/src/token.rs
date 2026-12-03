//! The App's tokens minted directly from its key (`app-key` under systemd's
//! `CREDENTIALS_DIRECTORY`) and kept only in memory.

use std::path::Path;

use crate::app::{App, Minted};
use crate::error::Error;
use crate::target::Target;

/// What the App has for an owner: a token, or none because it isn't
/// installed there, which is GitHub's answer rather than a failure to ask.
pub enum Token {
    Minted(Minted),
    NotInstalled,
}

/// The App with its key from `creds` (`CREDENTIALS_DIRECTORY`), at `api`,
/// reached through `proxy` or straight.
pub fn app(api: &str, id: u64, creds: &Path, proxy: Option<ureq::Proxy>) -> Result<App, Error> {
    let key = creds.join("app-key");
    let pem = std::fs::read(&key)
        .map_err(|e| Error::refused(format!("the App's key, {}: {e}", key.display())))?;
    App::new(api, proxy, id, &pem)
}

/// A token for `owner`'s repos, at `now` (Unix seconds).
pub fn token(app: &App, owner: &str, now: i64) -> Result<Token, Error> {
    let target = Target::parse(owner)
        .filter(|t| t.repo.is_none())
        .ok_or_else(|| Error::refused(format!("{owner:?} isn't an owner")))?;
    Ok(match app.mint(&target, now)? {
        Some(m) => Token::Minted(m),
        None => Token::NotInstalled,
    })
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
