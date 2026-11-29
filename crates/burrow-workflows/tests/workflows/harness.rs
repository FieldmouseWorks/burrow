//! What every workflow test does: read a workflow, and run one of its steps as
//! a runner runs it, in a scratch directory of its own with stand-ins first
//! on its PATH.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use tempfile::TempDir;
use yaml_serde::Value;

/// A file of the repo, by its path from the repo's root.
pub fn repo_file(path: &str) -> PathBuf {
    burrow_test::manifest_dir!().join("../..").join(path)
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub fn yaml(text: &str) -> Value {
    yaml_serde::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// A workflow (or any YAML file) of the repo, its anchors resolved.
pub fn workflow(path: &str) -> Value {
    yaml(&read(&repo_file(path)))
}

/// The step of a job with this id.
pub fn step<'a>(job: &'a Value, id: &str) -> &'a Value {
    steps(job)
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or_else(|| panic!("no step {id}"))
}

pub fn steps(job: &Value) -> &Vec<Value> {
    job["steps"].as_sequence().expect("a job with steps")
}

/// A step's script.
pub fn script(step: &Value) -> &str {
    assert_eq!(step["shell"], "bash", "{step:?}");
    step["run"].as_str().expect("a step that runs a script")
}

/// The most legs the gate splits across: burrow-flake-check's `MAX_LEGS`,
/// read from the gate that enforces it, a program with no library to link.
pub fn max_legs() -> usize {
    let path = repo_file("crates/burrow-flake-check/src/gate.rs");
    let file = syn::parse_file(&read(&path)).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    file.items
        .iter()
        .find_map(|item| match item {
            syn::Item::Const(c) if c.ident == "MAX_LEGS" => match &*c.expr {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Int(n),
                    ..
                }) => n.base10_parse().ok(),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("{}: no `const MAX_LEGS: usize = N`", path.display()))
}

/// A string value, or none.
pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v:?}"))
}

/// A process's output.
pub fn output(mut cmd: Command) -> Output {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn();
    child
        .and_then(|c| c.wait_with_output())
        .unwrap_or_else(|e| panic!("{cmd:?}: {e}"))
}

/// The first `name` on PATH.
pub fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("no {name} on PATH"))
}

/// A binary of the workspace's own. A test can't name another package's
/// binary, but `cargo test` from crates/ builds every package's that its
/// tests run, into target/PROFILE/NAME. The test binary sits somewhere
/// below that (target/PROFILE/deps/, or since cargo 1.100
/// target/PROFILE/build/PACKAGE/HASH/out/), so it's the nearest directory
/// above the test binary that holds NAME as a file.
pub fn workspace_bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(name))
        .find(|bin| bin.is_file())
        .unwrap_or_else(|| {
            panic!(
                "no {name} in any directory above {}: `cargo test` from crates/ builds it, as does `cargo build -p {name}`",
                exe.display()
            )
        })
}

/// Bash snippet for a `nix` stub that intercepts `.github/flake-check/run.sh`'s
/// `nix build ... "$repo#burrow-flake-check"` call and links the workspace's
/// compiled `burrow-flake-check` package, so workflow tests run the real runner
/// without rebuilding the repo flake inside the test sandbox.
pub fn runner_build_hook(s: &Scratch) -> String {
    let runner = s.join("runner");
    let bin = runner.join("bin");
    if !bin.join("burrow-flake-check").exists() {
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(
            workspace_bin("burrow-flake-check"),
            bin.join("burrow-flake-check"),
        )
        .unwrap();
    }
    let repo = repo_file(".").canonicalize().unwrap();
    format!(
        r#"if [ "$1" = build ] && [ "$#" = 7 ] && [ "$2" = --extra-experimental-features ] && [ "$3" = 'nix-command flakes' ] \
   && [ "$4" = --no-update-lock-file ] && [ "$5" = --out-link ] \
   && [ "$7" = '{repo}#burrow-flake-check' ]; then
  [ -d "${{6%/*}}" ] || exit 90
  ln -s '{runner}' "$6"
  exit 0
fi
"#,
        repo = repo.display(),
        runner = runner.display(),
    )
}

/// What a step did.
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// What it wrote to GITHUB_OUTPUT.
    pub outputs: String,
}

impl Ran {
    /// Everything it printed (the job's log).
    pub fn said(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

/// A scratch directory: the runner's machine for one test.
pub struct Scratch {
    dir: TempDir,
    /// This process's PATH as the runner's: the machine's own tools, but no
    /// heavy (see [`hide`]).
    host_path: String,
}

impl Default for Scratch {
    fn default() -> Self {
        let dir = tempfile::tempdir().expect("a scratch directory");
        fs::create_dir(dir.path().join("bin")).unwrap();
        let host_path = hide(
            "heavy",
            &std::env::var_os("PATH").unwrap_or_default(),
            &dir.path().join("path"),
        );
        Scratch { dir, host_path }
    }
}

/// `path` with every `name` on it hidden: each directory that has one is
/// replaced by a directory under `shadows` that links to all it holds but
/// that. The gate step takes a heavy slot when there's a heavy on its PATH,
/// so a machine's own heavy (burrow.cpu's, on remi) would make a runner with
/// no slots one with them, and wait on the machine's real slots, its own
/// test's included. A case that wants slots puts its own heavy first.
pub fn hide(name: &str, path: &std::ffi::OsStr, shadows: &Path) -> String {
    let dirs: Vec<PathBuf> = std::env::split_paths(path)
        .enumerate()
        .map(|(i, d)| {
            if !d.join(name).exists() {
                return d;
            }
            let shadow = shadows.join(i.to_string());
            fs::create_dir_all(&shadow).unwrap();
            for entry in fs::read_dir(&d).unwrap_or_else(|e| panic!("{}: {e}", d.display())) {
                let entry = entry.unwrap();
                if entry.file_name() != name {
                    std::os::unix::fs::symlink(entry.path(), shadow.join(entry.file_name()))
                        .unwrap();
                }
            }
            shadow
        })
        .collect();
    std::env::join_paths(dirs)
        .expect("a PATH")
        .into_string()
        .expect("a PATH that's UTF-8")
}

impl Scratch {
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn join(&self, path: &str) -> PathBuf {
        self.path().join(path)
    }

    /// A new, empty directory in it.
    pub fn mkdtemp(&self) -> PathBuf {
        tempfile::tempdir_in(self.path()).unwrap().keep()
    }

    /// A stand-in on the steps' PATH: a bash script.
    pub fn stub(&self, name: &str, body: &str) {
        executable(&self.join("bin").join(name), body);
    }

    /// PATH with the stand-ins first, then the machine's (with no heavy).
    pub fn path_var(&self) -> String {
        format!("{}:{}", self.join("bin").display(), self.host_path)
    }

    /// A command with nothing of this process's environment but PATH: HOME
    /// and TMPDIR are the scratch directory, and git reads no system config.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", self.path_var())
            .env("HOME", self.path())
            .env("TMPDIR", self.path())
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    /// A step's script, run in `cwd` as GitHub runs `shell: bash`, with the
    /// step's environment on top of [`Scratch::command`]'s.
    pub fn bash(&self, script: &str, cwd: &Path, env: &[(&str, &str)]) -> Ran {
        let (cmd, outputs) = self.step_command(script, cwd, env);
        let out = output(cmd);
        Ran {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            outputs: read(&outputs),
        }
    }

    /// A step's script started as [`Scratch::bash`] runs it, for a test to
    /// watch while it runs: all it prints goes to `log`.
    pub fn start(&self, script: &str, cwd: &Path, env: &[(&str, &str)], log: &Path) -> Child {
        let (mut cmd, _) = self.step_command(script, cwd, env);
        let to = fs::File::create(log).unwrap();
        cmd.stdin(Stdio::null())
            .stdout(to.try_clone().unwrap())
            .stderr(to);
        cmd.spawn().unwrap_or_else(|e| panic!("{cmd:?}: {e}"))
    }

    /// The command that runs a step's script, and its GITHUB_OUTPUT file.
    fn step_command(&self, script: &str, cwd: &Path, env: &[(&str, &str)]) -> (Command, PathBuf) {
        let dir = self.mkdtemp();
        let (file, outputs) = (dir.join("step.sh"), dir.join("output"));
        fs::write(&file, script).unwrap();
        fs::write(&outputs, "").unwrap();
        let mut cmd = self.command("bash");
        cmd.args(["--noprofile", "--norc", "-eo", "pipefail"])
            .arg(&file)
            .current_dir(cwd)
            .env("GITHUB_OUTPUT", &outputs)
            .envs(env.iter().copied());
        (cmd, outputs)
    }

    /// git, as a test sets repos up: it fails the test if git fails, and
    /// gives what git printed, trimmed.
    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = self.command("git");
        cmd.args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.org",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(cwd);
        let out = output(cmd);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Writes `text` to `file` in `repo` and commits it: the commit.
    pub fn commit(&self, repo: &Path, file: &str, text: &str) -> String {
        write(&repo.join(file), text);
        self.git(repo, &["add", file]);
        self.git(repo, &["commit", "-qm", file]);
        self.git(repo, &["rev-parse", "HEAD"])
    }
}

/// A bash script installed through the workspace fixture helper.
pub fn executable(path: &Path, body: &str) {
    burrow_test::executable(path, format!("#!{}\n{body}", which("bash").display()));
}

/// Writes a file, making its directory.
pub fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A directory with a heavy is swapped for one with all the rest; one
/// without is left as it is.
#[test]
fn heavy_is_hidden_from_the_runners_path() {
    let t = tempfile::tempdir().unwrap();
    let (with, without) = (t.path().join("with"), t.path().join("without"));
    for d in [&with, &without] {
        fs::create_dir(d).unwrap();
        executable(&d.join("jq"), "exit 0\n");
    }
    executable(&with.join("heavy"), "exit 0\n");
    let path = std::env::join_paths([&with, &without]).unwrap();
    let hidden = hide("heavy", &path, &t.path().join("shadows"));
    let dirs: Vec<PathBuf> = std::env::split_paths(&hidden).collect();
    assert_eq!(dirs.len(), 2, "{hidden}");
    assert_ne!(dirs[0], with, "{hidden}");
    assert!(
        dirs[0].join("jq").exists() && !dirs[0].join("heavy").exists(),
        "{hidden}"
    );
    assert_eq!(dirs[1], without, "{hidden}");
}
