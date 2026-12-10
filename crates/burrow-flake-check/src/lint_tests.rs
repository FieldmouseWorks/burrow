//! What the runner's own source holds itself to, read with `syn` so a
//! comment or a doc never counts:
//! - every `nix eval` it starts comes from [`crate::evaluator::nix_eval`],
//!   so none runs without its collector tuned;
//! - every machine pool comes from [`crate::reserve::machine_pool`], whose
//!   pools in a test are the test's own, so no test reserves on the
//!   machine's coordinator or teaches it a peak (#2019).
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};

/// Every Rust file under `dir`, sorted.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Each source file, by its path under `src/`, parsed.
fn parsed() -> Vec<(String, syn::File)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&src, &mut files);
    files
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            let file = syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let name = path.strip_prefix(&src).unwrap().display().to_string();
            (name, file)
        })
        .collect()
}

/// Whether a file holds only tests: where the negative's layout keeps a
/// test-only module (`tests.rs`, `*_tests.rs`), and no other.
fn test_file(name: &str) -> bool {
    let file = name.rsplit('/').next().unwrap_or(name);
    file == "tests.rs" || file.ends_with("_tests.rs")
}

/// Whether these attributes make an item test-only.
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<syn::Meta>()
                    .is_ok_and(|m| matches!(m, syn::Meta::Path(p) if p.is_ident("test"))))
    })
}

/// How many `"eval"` literals and how many `Pool::machine*` paths a file
/// has, in its test-only items too when `tests` is set.
#[derive(Default)]
struct Found {
    tests: bool,
    evals: usize,
    machine_pools: usize,
}

impl<'ast> Visit<'ast> for Found {
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        if self.tests || !test_only(&m.attrs) {
            visit::visit_item_mod(self, m);
        }
    }
    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        if self.tests || !test_only(&f.attrs) {
            visit::visit_item_fn(self, f);
        }
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if self.tests || !test_only(&f.attrs) {
            visit::visit_impl_item_fn(self, f);
        }
    }
    fn visit_lit_str(&mut self, s: &'ast syn::LitStr) {
        if s.value() == "eval" {
            self.evals += 1;
        }
    }
    fn visit_path(&mut self, p: &'ast syn::Path) {
        let segments: Vec<String> = p.segments.iter().map(|s| s.ident.to_string()).collect();
        if let [.., pool, made] = &segments[..]
            && pool == "Pool"
            && (made == "machine" || made == "machine_for_key")
        {
            self.machine_pools += 1;
        }
        visit::visit_path(self, p);
    }
}

fn found(file: &syn::File, tests: bool) -> Found {
    let mut f = Found {
        tests,
        ..Found::default()
    };
    f.visit_file(file);
    f
}

/// A `nix eval` started anywhere but `evaluator.rs` runs with nix's
/// collector as it comes, and holds more for it.
#[test]
fn every_nix_eval_comes_from_the_evaluator() {
    let stray: Vec<String> = parsed()
        .iter()
        .filter(|(name, _)| name != "evaluator.rs" && !test_file(name))
        .filter_map(|(name, file)| {
            let n = found(file, false).evals;
            (n > 0).then(|| format!("{name}: {n}"))
        })
        .collect();
    assert!(
        stray.is_empty(),
        "start nix eval with evaluator::nix_eval, not cmd(\"nix\", &[\"eval\", ..]): {stray:?}"
    );
}

/// A machine pool made anywhere but `reserve::machine_pool` reaches the
/// machine's coordinator from a test (#2019); one in a test file does too.
#[test]
fn every_machine_pool_comes_from_reserve() {
    let stray: Vec<String> = parsed()
        .iter()
        .filter_map(|(name, file)| {
            let n = found(file, true).machine_pools;
            let allowed = usize::from(name == "reserve.rs");
            (n != allowed).then(|| format!("{name}: {n}"))
        })
        .collect();
    assert!(
        stray.is_empty(),
        "make a machine pool with reserve::machine_pool, the one Pool::machine call: {stray:?}"
    );
}
