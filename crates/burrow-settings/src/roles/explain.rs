//! What the role settings resolve to, read against the role registry
//! ([`crate::registry`]) and the roles this machine's flake declares
//! ([`Config::host_roles`]), changing nothing: `roles` lists each role's
//! engine, model and effort and the key each came from, `why ROLE
//! [OWNER/REPO]` walks one resolution step by step, and `check` tells what
//! would stop a turn (an error, and a failing exit) from what only deserves
//! a look (a notice). They name model ids, so only the CLI answers with
//! them: no issue door takes them ([`crate::valid_command`]).

use super::store::Document;
use super::{
    InForce, Key, Roles, check_removed_fallback, merge_offers_with_plugins, plugin_models_for,
    ranked,
};
use crate::Config;
use crate::registry::{self, UNREGISTERED};
use std::collections::{BTreeMap, BTreeSet};

/// A null model or effort, as these show it.
const OWN: &str = "engine's own";

fn shown(value: Option<&str>) -> &str {
    value.unwrap_or(OWN)
}

/// A role key's name, its repo aside.
fn name_of(key: &str) -> &str {
    key.split_once('@').map_or(key, |(name, _)| name)
}

/// The role names ROUTING's keys give that neither the registry nor HOST,
/// the roles this machine's flake declares, does, `*` aside.
fn unregistered<'a>(routing: &'a Roles, host: &[String]) -> BTreeSet<&'a str> {
    routing
        .roles
        .keys()
        .map(String::as_str)
        .chain(
            routing
                .models
                .keys()
                .filter_map(|k| k.split_once(' ').map(|(key, _)| key)),
        )
        .map(name_of)
        .filter(|name| *name != "*" && registry::check(name, host).is_err())
        .collect()
}

/// Whether a route key is set over the defaults or is the declared one.
fn route_origin(doc: &Document, key: &str) -> &'static str {
    if doc.routing.roles.contains_key(key) {
        "set"
    } else {
        "default"
    }
}

/// Whether a tuning key is set over the defaults or is the declared one.
fn tuning_origin(doc: &Document, key: &str, engine: &str) -> &'static str {
    if doc.routing.models.contains_key(&format!("{key} {engine}")) {
        "set"
    } else {
        "default"
    }
}

/// One line of `roles`: a role, maybe in one repo, and what it resolves to.
struct Row {
    label: String,
    class: &'static str,
    route: String,
    model: String,
    effort: String,
    from: String,
}

impl Row {
    fn of(
        cfg: &Config,
        (doc, force): (&Document, &InForce),
        label: String,
        role: &str,
        repo: Option<&str>,
    ) -> Self {
        let class = match registry::find(role) {
            Some(entry) => entry.class.name(),
            None if role == "*" => "every role",
            None if cfg.host_role(role) => "host",
            None => "unregistered",
        };
        let Some((key, route)) = force.route_entry(role, repo) else {
            return Self {
                label,
                class,
                route: "no route".into(),
                model: String::new(),
                effort: String::new(),
                from: "no key matches".into(),
            };
        };
        let mut from = format!("route {key} ({})", route_origin(doc, key));
        let tuning = force.tuning_entry(role, repo, &route.engine);
        match tuning {
            Some((tkey, _)) => {
                from += &format!(
                    ", tuning {tkey} {} ({})",
                    route.engine,
                    tuning_origin(doc, tkey, &route.engine)
                );
            }
            None => from += ", no tuning",
        }
        let tuned = tuning.map(|(_, t)| t);
        Self {
            label,
            class,
            route: route.text(),
            model: shown(tuned.and_then(|t| t.model.as_deref())).to_owned(),
            effort: shown(tuned.and_then(|t| t.effort.as_deref())).to_owned(),
            from,
        }
    }
}

fn table(rows: &[Row]) -> String {
    let head = ["ROLE", "CLASS", "ROUTE", "MODEL", "EFFORT", "FROM"];
    let cells = |r: &Row| {
        [
            r.label.clone(),
            r.class.to_owned(),
            r.route.clone(),
            r.model.clone(),
            r.effort.clone(),
            r.from.clone(),
        ]
    };
    let mut width = head.map(str::len);
    for row in rows {
        for (w, cell) in width.iter_mut().zip(cells(row)) {
            *w = (*w).max(cell.len());
        }
    }
    let line = |cells: [String; 6]| {
        let mut out = String::new();
        for (i, (cell, w)) in cells.iter().zip(width).enumerate() {
            if i + 1 == cells.len() {
                out += cell;
            } else {
                out += &format!("{cell:w$}  ");
            }
        }
        out.trim_end().to_owned() + "\n"
    };
    let mut out = line(head.map(str::to_owned));
    for row in rows {
        out += &line(cells(row));
    }
    out
}

/// Problems that would stop ROLE's turn with nothing set for its repo.
fn resolution_problems(force: &InForce, role: &str) -> Vec<String> {
    let Some((key, route)) = force.route_entry(role, None) else {
        return vec!["no route key matches".into()];
    };
    let mut problems = Vec::new();
    for engine in route.engines() {
        if !force.offers.contains_key(engine) {
            problems.push(format!(
                "route {key} names {engine}, which this machine doesn't offer"
            ));
            continue;
        }
        if let Some((tkey, t)) = force.tuning_entry(role, None, engine)
            && let Err(e) = force.validate_choice(engine, t.model.as_deref(), t.effort.as_deref())
        {
            problems.push(format!("tuning {tkey} {engine}: {e}"));
        }
    }
    problems
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

fn check_entries(
    doc: &Document,
    engines: &[String],
    errors: &mut Vec<String>,
    notices: &mut Vec<String>,
) {
    let offered = match merge_offers_with_plugins(&doc.offers, engines, &doc.plugins) {
        Ok(offered) => offered,
        Err(e) => {
            errors.push(format!("offers: {e}"));
            return;
        }
    };
    // Each key alone, so every one that's wrong is said.
    let pm = plugin_models_for(&doc.offers, &doc.plugins);
    let one = |roles: BTreeMap<_, _>, models: BTreeMap<_, _>| {
        Roles { roles, models }.check_with_plugins(&offered, &pm)
    };
    for (key, route) in &doc.routing.roles {
        let alone = BTreeMap::from([(key.clone(), route.clone())]);
        errors.extend(one(alone, BTreeMap::new()).err());
    }
    for (key, tuning) in &doc.routing.models {
        let alone = BTreeMap::from([(key.clone(), tuning.clone())]);
        errors.extend(one(BTreeMap::new(), alone).err());
    }
    for (removed, fallback) in &doc.removed_fallbacks {
        errors.extend(check_removed_fallback(removed, fallback, &offered).err());
    }
    for (name, setup) in &doc.setups.saved {
        if let Err(e) = setup.check_with_plugins(&offered, &pm) {
            notices.push(format!("setup {name} can't be put in force now: {e}"));
        }
    }
    if let Some(Err(e)) = doc
        .setups
        .previous
        .as_ref()
        .map(|p| p.check_with_plugins(&offered, &pm))
    {
        notices.push(format!(
            "what engines use back would put in force can't be now: {e}"
        ));
    }
}

impl Config {
    /// `roles`: every registered role, then every one this machine's flake
    /// declares, then every other name the role settings key, each with its
    /// class, the engines its turns take, its
    /// model and effort on the first, and the keys they came from. A role
    /// set for one repo has a line of its own there.
    pub fn role_list(&self) -> Result<String, String> {
        let (doc, force) = self.roles_in_force()?;
        let keys: BTreeSet<&str> = force
            .route_keys()
            .map(|(k, _)| k)
            .chain(
                force
                    .models
                    .keys()
                    .filter_map(|k| k.split_once(' ').map(|(key, _)| key)),
            )
            .collect();
        let scoped = |name: &str| -> Vec<&str> {
            keys.iter()
                .filter_map(|k| k.split_once('@'))
                .filter(|(n, _)| *n == name)
                .map(|(_, repo)| repo)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let mut rows = Vec::new();
        let names = registry::REGISTRY
            .iter()
            .map(|e| e.name)
            .chain(self.host_role_names())
            .chain(unregistered(&doc.routing, &self.host_roles))
            .chain(["*"]);
        for name in names {
            rows.push(Row::of(self, (&doc, &force), name.to_owned(), name, None));
            for repo in scoped(name) {
                rows.push(Row::of(
                    self,
                    (&doc, &force),
                    format!("{name}@{repo}"),
                    name,
                    Some(repo),
                ));
            }
        }
        Ok(table(&rows))
    }

    /// `why ROLE [OWNER/REPO]`: how ROLE's turn in REPO is routed and tuned
    /// now, step by step: what the registry, or this machine's flake, says
    /// of it, each key that
    /// matches it closest first, and on each engine of its route the
    /// tuning that matches and whether the engine offers it.
    pub fn role_why(&self, role: &str, repo: Option<&str>) -> Result<String, String> {
        if role.contains('@') || Key::parse(role).is_err() {
            return Err(format!(
                "why ROLE [OWNER/REPO]: {role:?} isn't a role name (a repo goes after it)"
            ));
        }
        if let Some(r) = repo
            && !burrow_github::repo_name(r)
        {
            return Err(format!("why ROLE [OWNER/REPO]: {r:?} isn't OWNER/REPO"));
        }
        let repo = repo.map(str::to_ascii_lowercase);
        let repo = repo.as_deref();
        let (doc, force) = self.roles_in_force()?;
        let mut out = match repo {
            Some(r) => format!("why {role} in {r}\n"),
            None => format!("why {role}, in a repo with nothing of its own\n"),
        };
        out += &format!("1. registry: {}\n", self.describe_role(role));
        let routes = ranked(force.route_keys(), role, repo);
        out += "2. route: the keys that match, closest first:\n";
        for (i, (key, route)) in routes.iter().enumerate() {
            let mark = if i == 0 { "  <- in force" } else { "" };
            out += &format!(
                "   {key} ({}): {}{mark}\n",
                route_origin(&doc, key),
                route.text()
            );
        }
        let Some((key, route)) = routes.first() else {
            return Err(format!("{out}   no key matches: a turn can't be routed"));
        };
        if name_of(key) == "*" && role != "*" {
            out += &format!("   no key names {role}: it falls through to {key}\n");
        }
        if !route.over.is_empty() {
            out += &format!(
                "   a turn starts on {} and goes on along the route only when its meters say so, as it starts\n",
                route.engine
            );
        }
        for (step, engine) in route.engines().enumerate() {
            out += &format!("{}. on {engine}:\n", step + 3);
            let tunings = ranked(force.tuning_keys(engine), role, repo);
            if tunings.is_empty() {
                out += &format!("   no key tunes it on {engine}: the {OWN} model and effort\n");
            }
            for (i, (tkey, t)) in tunings.iter().enumerate() {
                let mark = if i == 0 { "  <- in force" } else { "" };
                out += &format!(
                    "   {tkey} {engine} ({}): model {}, effort {}{mark}\n",
                    tuning_origin(&doc, tkey, engine),
                    shown(t.model.as_deref()),
                    shown(t.effort.as_deref()),
                );
            }
            out += &if !force.offers.contains_key(engine) {
                format!("   offer: this machine doesn't offer {engine}: a turn on it fails\n")
            } else {
                let t = tunings.first().map(|(_, t)| *t);
                match force.validate_choice(
                    engine,
                    t.and_then(|t| t.model.as_deref()),
                    t.and_then(|t| t.effort.as_deref()),
                ) {
                    Ok(()) => format!("   offer: {engine} offers it\n"),
                    Err(e) => format!("   offer: {e}: a turn on it fails\n"),
                }
            };
        }
        Ok(out)
    }

    /// `check`: the role settings in force and the saved setups, as errors
    /// (what would stop a turn: settings that don't read or resolve, an
    /// engine not offered, a model or effort its engine doesn't offer) and
    /// notices (unregistered role names, setups that can't be put in force
    /// now, known roles whose route falls through to `*`). It fails
    /// with the report when there's an error, and answers it when there are
    /// only notices.
    pub fn role_check(&self) -> Result<String, String> {
        let doc = self.roles_doc()?;
        let mut errors = Vec::new();
        let mut notices = Vec::new();
        if let Err(e) = self.ready_doc(&doc, false) {
            errors.push(e);
        }
        check_entries(&doc, &self.engines, &mut errors, &mut notices);
        match doc.routing.in_force_with_plugins(
            &doc.offers,
            &self.engines,
            &doc.plugins,
            &doc.removed_fallbacks,
        ) {
            // A turn reads them so: whatever the keys alone said, this stops it.
            Err(e) if errors.is_empty() => errors.push(e),
            Err(_) => {}
            Ok(force) => {
                let mut problems: BTreeMap<String, Vec<&str>> = BTreeMap::new();
                let mut fall = Vec::new();
                let names = registry::REGISTRY
                    .iter()
                    .map(|e| e.name)
                    .chain(self.host_role_names())
                    .chain(unregistered(&doc.routing, &self.host_roles));
                for name in names {
                    for problem in resolution_problems(&force, name) {
                        problems.entry(problem).or_default().push(name);
                    }
                    if self.known_role(name)
                        && force.route_entry(name, None).is_some_and(|(k, _)| k == "*")
                    {
                        fall.push(name);
                    }
                }
                for (problem, names) in problems {
                    errors.push(format!("{problem} (for {})", names.join(", ")));
                }
                if !fall.is_empty() {
                    notices.push(format!(
                        "no key names {}: their routes fall through to *",
                        fall.join(", ")
                    ));
                }
            }
        }
        for name in unregistered(&doc.routing, &self.host_roles) {
            notices.push(format!("role {name} is {UNREGISTERED}"));
        }
        for (setup, saved) in &doc.setups.saved {
            for name in unregistered(saved, &self.host_roles) {
                notices.push(format!("setup {setup} names role {name}, unregistered"));
            }
        }
        let mut out = String::new();
        for e in &errors {
            out += &format!("error: {e}\n");
        }
        for n in &notices {
            out += &format!("notice: {n}\n");
        }
        out += &format!(
            "{}, {}\n",
            plural(errors.len(), "error"),
            plural(notices.len(), "notice")
        );
        if errors.is_empty() {
            Ok(out)
        } else {
            Err(out.trim_end().to_owned())
        }
    }
}

#[cfg(test)]
mod tests;
