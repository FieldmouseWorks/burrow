//! burrow-usage-reset, as modules/usage-reset.nix runs it: one pass, with
//! USAGE_RESET_CONFIG naming its config. It books its own next pass in its
//! wake file, which burrow-events reads. Below the pipeline's `jobs` level a
//! pass does nothing and books nothing: the level's raise starts the next.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

use jiff::tz::TimeZone;
use serde::Deserialize;

use burrow_engine_anthropic::usage_reset::claude::ClaudeCode;
use burrow_engine_anthropic::usage_reset::meter::{METERED, Meter};
use burrow_engine_anthropic::usage_reset::now;
use burrow_engine_anthropic::usage_reset::pass::{FAILED, Notice, State, pass};
use burrow_engine_anthropic::usage_reset::store::write;
use burrow_settings::pipeline::Layer;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    /// The `claude` to run.
    claude: PathBuf,
    /// A tmux that keeps its panes in this unit.
    tmux: PathBuf,
    /// The reset is used once the week has less than this percent left.
    below: f64,
    /// Where the passes keep their state and wake file.
    state_dir: PathBuf,
    /// Where each engine's meter is kept (meter.rs).
    meters: PathBuf,
    /// HOST-notify, or "" for the journal only.
    notify: String,
    /// The pipeline switch (modules/pipeline.nix).
    pipeline: PathBuf,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-usage-reset: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    burrow_engine_anthropic::usage_reset::claude::install_stop_handler()?;
    let path = env::var_os("USAGE_RESET_CONFIG").ok_or("USAGE_RESET_CONFIG isn't set")?;
    let text = fs::read(&path).map_err(|e| format!("{}: {e}", path.to_string_lossy()))?;
    let cfg: Config =
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.to_string_lossy()))?;
    burrow_engine_anthropic::usage_reset::claude::set_pipeline(cfg.pipeline.clone());
    if let Err(why) = burrow_settings::pipeline::admit(&cfg.pipeline, Layer::Jobs) {
        eprintln!("burrow-usage-reset: no pass: {why}");
        return Ok(());
    }

    let state_file = cfg.state_dir.join("state.json");
    let state = match load(&state_file) {
        Ok(state) => state,
        Err(e) => {
            // What it kept may say this week's reset is spent: without it,
            // nothing is pressed.
            tell(
                &cfg.notify,
                Notice::Open(
                    FAILED,
                    "The usage watcher can't read what it kept".to_owned(),
                    format!(
                        "It won't use the banked Claude reset until it can, since what it kept may say this week's is spent: {e}. Look at it, and fix or remove it to start the watcher over."
                    ),
                ),
            );
            return Err(e);
        }
    };
    let dir = cfg.state_dir.join("claude");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let claude = ClaudeCode {
        claude: cfg.claude,
        tmux: cfg.tmux,
        dir,
    };
    let mut claude = Meter {
        inner: claude,
        dir: cfg.meters.clone(),
    };
    let now = now();
    let mut keep = |state: &State| save(&state_file, state);
    let outcome = pass(
        &mut claude,
        &mut keep,
        state,
        cfg.below,
        now,
        &local_time(now),
    );
    if burrow_engine_anthropic::usage_reset::claude::stopping() {
        burrow_engine_anthropic::usage_reset::claude::settle_refresh_lock();
        return Err("stopped by SIGTERM".to_owned());
    }

    save(&state_file, &outcome.state)?;
    write(
        &cfg.state_dir.join("wake.json"),
        serde_json::json!({ "": outcome.wake.min(now + METERED).round() })
            .to_string()
            .as_bytes(),
    )?;
    for notice in outcome.notices {
        tell(&cfg.notify, notice);
    }
    burrow_engine_anthropic::usage_reset::notify::ready();
    Ok(())
}

/// What the passes kept in FILE: nothing before the first, and an error for
/// one that can't be read or makes no sense.
fn load(file: &Path) -> Result<State, String> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// Keep STATE in FILE, on disk before this returns.
fn save(file: &Path, state: &State) -> Result<(), String> {
    write(file, &serde_json::to_vec(state).map_err(|e| e.to_string())?)
}

/// Hand a notice to HOST-notify, which never fails its caller; without it,
/// the journal has it.
fn tell(notify: &str, notice: Notice) {
    let args = match &notice {
        Notice::Open(key, title, body) => vec!["open", key, title, body],
        Notice::Close(key, how) => vec!["close", key, how],
    };
    if notify.is_empty() {
        eprintln!("{}", args.join(": "));
        return;
    }
    if let Err(e) = Command::new(notify).args(&args).status() {
        eprintln!("{notify}: {e}");
    }
}

/// A moment as the machine's clock (its time zone) says it, for the owner.
fn local_time(t: f64) -> String {
    match jiff::Timestamp::from_second(t.round() as i64) {
        Ok(at) => at
            .to_zoned_datetime(TimeZone::system())
            .strftime("%a %-I:%M %p %Z")
            .to_string(),
        Err(_) => format!("{} (epoch)", t.round()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_it_kept_or_nothing_but_never_garbage() {
        let dir = env::temp_dir().join(format!("usage-reset-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.json");
        let _ = fs::remove_file(&file);
        assert_eq!(load(&file), Ok(State::default()));
        let kept = State {
            pressed: true,
            ..State::default()
        };
        save(&file, &kept).unwrap();
        assert_eq!(load(&file), Ok(kept));
        // Cut short, or not its own: a spent week mustn't read as a new one.
        fs::write(&file, br#"{"pressed": tr"#).unwrap();
        assert!(load(&file).is_err());
        fs::write(&file, br#"{"pressed": "yes"}"#).unwrap();
        assert!(load(&file).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
