//! What a `Build` proof's prepare builds ahead of its proof (burrow#1590's
//! selection, which the steward's `proof_inputs.py` made): the unbuilt
//! derivations its derivation is built from that are no VM derivation and
//! hold none in their unbuilt closure. A VM derivation is one whose
//! `requiredSystemFeatures` hold `kvm` or `nixos-test`: a NixOS test, or
//! anything else that needs kvm, which is left for the proof, in its slot,
//! like the tests. The selection descends through any derivation whose
//! unbuilt closure holds one (such as a `linkFarm` of VM tests), and builds
//! what's below it that holds none.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The `requiredSystemFeatures` that make a derivation a VM's.
pub const VM_FEATURES: [&str; 2] = ["kvm", "nixos-test"];

/// What a dry run (`nix-store --realise --dry-run`) says it would build,
/// read a line at a time as it says it: a NixOS test's plan is far longer
/// than anything worth keeping whole, and its header comes first.
#[derive(Debug, Default)]
pub struct Plan {
    building: bool,
    pub pending: BTreeSet<String>,
}

impl Plan {
    pub fn line(&mut self, line: &str) {
        let line = line.trim();
        if line.contains("will be built:") {
            self.building = true;
        } else if line.contains("will be fetched") || line.contains("don't know how to build") {
            self.building = false;
        } else if self.building && line.starts_with('/') && line.ends_with(".drv") {
            self.pending.insert(line.to_owned());
        }
    }
}

/// The derivations a dry run said it would build, from all it printed.
pub fn pending(dry_run: &str) -> BTreeSet<String> {
    let mut plan = Plan::default();
    for line in dry_run.lines() {
        plan.line(line);
    }
    plan.pending
}

/// Each derivation's entry in what `nix derivation show` printed, by its
/// full path in `store` (newer nix names them by base name, under
/// `derivations`).
pub fn entries(shown: &str, store: &str) -> Result<BTreeMap<String, Value>, String> {
    let body: Value =
        serde_json::from_str(shown).map_err(|e| format!("nix derivation show: {e}"))?;
    let map = match body.get("derivations") {
        Some(Value::Object(map)) => map,
        _ => body
            .as_object()
            .ok_or("nix derivation show: not a JSON object")?,
    };
    Ok(map
        .iter()
        .map(|(k, v)| (full(k, store), v.clone()))
        .collect())
}

fn full(path: &str, store: &str) -> String {
    if path.contains('/') {
        path.to_owned()
    } else {
        format!("{store}/{path}")
    }
}

fn words(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => vec![],
    }
}

/// Whether a derivation's entry asks for a VM's features: in its
/// environment, its structured attributes, or their JSON in `__json`.
fn vm(entry: &Value) -> Result<bool, String> {
    let env = entry
        .get("env")
        .and_then(Value::as_object)
        .ok_or("nix derivation show: an entry has no env")?;
    let mut features = words(env.get("requiredSystemFeatures"));
    if let Some(attrs) = entry.get("structuredAttrs").and_then(Value::as_object) {
        features.extend(words(attrs.get("requiredSystemFeatures")));
    }
    if let Some(Value::String(raw)) = env.get("__json") {
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| format!("nix derivation show: its __json: {e}"))?;
        let parsed = parsed
            .as_object()
            .ok_or("nix derivation show: its __json isn't an object")?;
        features.extend(words(parsed.get("requiredSystemFeatures")));
    }
    Ok(features.iter().any(|f| VM_FEATURES.contains(&f.as_str())))
}

/// The derivations an entry is built from, by full path.
fn deps(entry: &Value, store: &str) -> Result<Vec<String>, String> {
    let drvs = entry
        .get("inputDrvs")
        .or_else(|| entry.get("inputs").and_then(|i| i.get("drvs")))
        .and_then(Value::as_object)
        .ok_or("nix derivation show: an entry has no input derivations")?;
    Ok(drvs.keys().map(|k| full(k, store)).collect())
}

/// Of the `pending` derivations, each `shown`, the ones `roots` are built
/// from that prepare builds: none a VM derivation, nor holding one in
/// their pending closure. A root is never one, nor is anything the
/// selection descends through.
pub fn select(
    roots: &[String],
    pending: &BTreeSet<String>,
    shown: &BTreeMap<String, Value>,
    store: &str,
) -> Result<Vec<String>, String> {
    let mut graph: BTreeMap<&str, (bool, Vec<String>)> = BTreeMap::new();
    for drv in pending {
        let entry = shown
            .get(drv)
            .ok_or_else(|| format!("nix derivation show: {drv} is missing"))?;
        let inner = deps(entry, store)?
            .into_iter()
            .filter(|d| pending.contains(d))
            .collect();
        graph.insert(drv, (vm(entry)?, inner));
    }
    // Whether each holds a VM derivation, itself or below: children first.
    let mut holds: BTreeMap<&str, bool> = BTreeMap::new();
    for start in graph.keys().copied() {
        let mut stack = vec![(start, false)];
        while let Some((node, done)) = stack.pop() {
            if holds.contains_key(node) {
                continue;
            }
            let (own, children) = &graph[node];
            if done {
                let below = children.iter().any(|c| holds[c.as_str()]);
                holds.insert(node, *own || below);
            } else {
                stack.push((node, true));
                stack.extend(
                    children
                        .iter()
                        .filter(|c| !holds.contains_key(c.as_str()))
                        .map(|c| (c.as_str(), false)),
                );
            }
        }
    }
    let roots: BTreeSet<&str> = roots.iter().map(String::as_str).collect();
    let mut built = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut queue: Vec<&str> = roots
        .iter()
        .copied()
        .filter(|r| graph.contains_key(r))
        .collect();
    while let Some(node) = queue.pop() {
        if !seen.insert(node) {
            continue;
        }
        for child in &graph[node].1 {
            if roots.contains(child.as_str()) || holds[child.as_str()] {
                queue.push(child);
            } else {
                built.insert(child.clone());
            }
        }
    }
    Ok(built.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: &str = "/nix/store";
    const TOP: &str = "/nix/store/02140hkmdbfnvrrnibrvjs6f8qa9crx5-top.drv";

    /// nix 2.34's own words, for a derivation `top` built from `vm` (a
    /// NixOS test's features, built from `pkg`), `sa` (kvm, in structured
    /// attributes) and `plain2`.
    fn fixture() -> (BTreeSet<String>, BTreeMap<String, Value>) {
        let pending = pending(include_str!("fixtures/dry-run.txt"));
        let shown = entries(include_str!("fixtures/derivation-show.json"), STORE).unwrap();
        (pending, shown)
    }

    fn named(drvs: &[String]) -> Vec<&str> {
        drvs.iter()
            .map(|d| d.rsplit_once('-').unwrap().1.trim_end_matches(".drv"))
            .collect()
    }

    #[test]
    fn a_dry_run_names_what_it_would_build() {
        let (pending, _) = fixture();
        assert_eq!(pending.len(), 5);
        assert!(pending.contains(TOP));
        let fetched = "these 2 paths will be fetched:\n  /nix/store/a-x.drv\nthis derivation will be built:\n  /nix/store/b-y.drv\n";
        assert_eq!(
            super::pending(fetched),
            BTreeSet::from(["/nix/store/b-y.drv".to_owned()])
        );
    }

    #[test]
    fn prepare_builds_no_vm_derivation_and_descends_through_one() {
        let (pending, shown) = fixture();
        let built = select(&[TOP.into()], &pending, &shown, STORE).unwrap();
        // Not `vm` (a NixOS test), not `sa` (kvm, not a test): both are left
        // for the proof. `pkg`, below `vm`, is built.
        assert_eq!(named(&built), ["plain2", "pkg"]);
    }

    #[test]
    fn features_count_wherever_nix_keeps_them() {
        use serde_json::json;
        let entry = |env: Value, extra: Value| {
            let mut e = json!({ "env": env, "inputs": { "drvs": {} } });
            if let (Some(e), Some(x)) = (e.as_object_mut(), extra.as_object()) {
                e.extend(x.clone());
            }
            e
        };
        assert!(
            vm(&entry(
                json!({"requiredSystemFeatures": "big-parallel kvm"}),
                json!({})
            ))
            .unwrap()
        );
        assert!(
            vm(&entry(
                json!({}),
                json!({"structuredAttrs": {"requiredSystemFeatures": ["nixos-test"]}})
            ))
            .unwrap()
        );
        assert!(
            vm(&entry(
                json!({"__json": "{\"requiredSystemFeatures\":[\"kvm\"]}"}),
                json!({})
            ))
            .unwrap()
        );
        assert!(
            !vm(&entry(
                json!({"requiredSystemFeatures": "big-parallel"}),
                json!({})
            ))
            .unwrap()
        );
        assert!(vm(&json!({"inputs": {}})).is_err(), "no env");
    }

    #[test]
    fn nothing_pending_builds_nothing_and_a_missing_entry_is_an_error() {
        let (pending, shown) = fixture();
        assert!(
            select(&[TOP.into()], &BTreeSet::new(), &shown, STORE)
                .unwrap()
                .is_empty()
        );
        let mut less = shown.clone();
        less.retain(|k, _| !k.ends_with("-pkg.drv"));
        assert!(select(&[TOP.into()], &pending, &less, STORE).is_err());
    }
}
