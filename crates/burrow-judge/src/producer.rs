//! The judge producer (Conary's `docs/m6-plugins.md`, J): `autoland-judge`,
//! a long-lived service with a user of its own, which the flow's judge
//! plugin forwards each judge request to, from the flow's controller alone
//! (burrow-producer's socket). It holds the signing key and the seal key it
//! shares with the flow, each a systemd credential.
//!
//! - A request is held to GitHub before any work: the PR open on its head,
//!   with the title and description it names (`against`), and its
//!   discussion's digest, by Conary's `flow::read_judging_context`, the
//!   request's `context`. Only the flow can ask, so `why` is the flow's.
//! - It allocates the next generation for the repo and PR, past any a
//!   verdict account has posted, and keeps it before anything goes out.
//!   One persisted and never published is burned.
//! - Every request is a new judgment: a look runs it in a fresh session
//!   ([`crate::look`]). The producer refuses its answer unless its
//!   session is independent (not the author's, a reviewer's or one judged
//!   before, by Conary's own `Sessions::accept`) and what ran is what the
//!   plugin offers and the flow chose.
//! - It holds the PR to GitHub again, then keeps the judgment, commits it,
//!   posts the sealed comment (`SealKey::judgment_by`, sealing `why` and
//!   `context`) and only then starts and completes `conary/judgment` over
//!   `judgment_receipt_by(revision, generation, verdict, provenance,
//!   basis)`. Abandoned before it commits, it publishes nothing and has no
//!   check run; committed, it's published whatever happens to its request.
//! - Conary reads a head's latest `conary/judgment` run, so that run is
//!   always the highest generation's: one PR's judgments are published one
//!   at a time, one whose publication failed goes out before that PR's
//!   next, at startup if a crash came between ([`Producer::reconcile`]),
//!   and one a later generation overtook while it was judged is refused.
//!   A head carries one PR's judgments: Conary picks a head's latest run
//!   whichever PR it's for, so another PR on the same commit is refused,
//!   before any work and again before its judgment commits.
//! - What ran is held to what the plugin offered when the request came,
//!   read once then, never to the settings read again later.
//!
//! A look is the producer's own unit, as a user systemd makes for it, and
//! its answer comes from a folder only the producer and that look can
//! write: no `burrow.user` process, which every authoring session is, can
//! answer in the judge's place.
use crate::admission;
use crate::discussion::{self, current, highest_generation};
use crate::inflight::{
    self, HeadClaim, Inflight, InflightPhase, InflightStore, read_claim, remove_claim_file,
    write_claim,
};
use crate::{Config, Read};
use burrow_github::{Api, call};
use burrow_producer::jobs::Offer;
use burrow_producer::publish::{self, RecordEnd};
use burrow_producer::records::{End, Record, Records, Target};
use burrow_producer::serve::Work;
use burrow_producer::sign::{Judgment, Signer};
use conary_core::plugin::{Answer, Context, Provenance, Request, Response, Sessions, Task};
use conary_github::flow::{Basis, SealKey, Settings};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

/// The check a judgment is published as.
pub const CHECK: &str = "conary/judgment";

/// A GitHub to write to, new for each request: the producer's App.
pub type GitHub = Box<dyn Fn() -> Box<dyn Api> + Send + Sync>;

/// Where a judgment's work is done.
pub trait Judges: Send + Sync {
    /// Why `request` can't be judged here at all, asked before any work,
    /// so a request that can't be judged burns no generation.
    fn refuses(&self, _request: &Request) -> Result<(), String> {
        Ok(())
    }
    /// The judge's answer to `request`, for as long as `work` lasts.
    fn judge(&self, request: &Request, work: &Work) -> Result<Response, String>;
    /// Like [`judge`], persisting phase transitions via `on_phase` and
    /// optionally resuming a re-adopted [`InflightPhase`] without launching a
    /// duplicate build or look unit.
    fn judge_tracked(
        &self,
        request: &Request,
        work: &Work,
        _on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
        _resumed: Option<InflightPhase>,
    ) -> Result<Response, String> {
        self.judge(request, work)
    }
    /// Inspect and adopt a surviving look/build unit for `inflight` during
    /// startup reconciliation. Returns `Ok(true)` if live and adopted.
    fn adopt_inflight(&self, _inflight: &Inflight) -> Result<bool, String> {
        Ok(false)
    }
    /// Stop and clean up a startup-rejected inflight unit. Returns `Ok(true)`
    /// once confirmed stopped (invoking `on_stopped`), or `Ok(false)` if
    /// `stop` failed transiently and a background retry was scheduled (which
    /// invokes `on_stopped` once `stop` succeeds).
    fn reject_inflight(
        &self,
        _inflight: &Inflight,
        on_stopped: Box<dyn Fn() + Send + Sync>,
    ) -> Result<bool, String> {
        on_stopped();
        Ok(true)
    }
    /// Stop and clean up a previously adopted unit.
    fn stop_adopted(&self, _phase: &InflightPhase) -> Result<(), String> {
        Ok(())
    }
    /// Whether `phase`'s look or build unit is still tracked by pause watching
    /// (for example because stopping it failed and retries are still active).
    fn is_tracked(&self, _phase: &InflightPhase) -> bool {
        false
    }
    /// Attach `on_stopped` (e.g. removing the inflight file) to an active
    /// stop-retry entry for `phase`, returning `true` if the unit is still
    /// tracked or `false` if it has already stopped.
    fn attach_stop_retry(
        &self,
        _phase: &InflightPhase,
        _on_stopped: Box<dyn Fn() + Send + Sync>,
    ) -> bool {
        false
    }
    /// Stop any loaded look/build units not in `kept_looks`/`kept_builds` and
    /// remove orphaned `looks/` and `runs/` folders.
    fn cleanup_orphans(
        &self,
        _kept_looks: &HashSet<String>,
        _kept_builds: &HashSet<String>,
    ) -> Result<usize, String> {
        Ok(0)
    }
}

struct AdoptedJudgment {
    inflight: Inflight,
    record: Record<Judgment>,
}

pub struct Producer {
    pub cfg: Config,
    pub read: Read,
    pub github: GitHub,
    pub judges: Box<dyn Judges>,
    signer: Signer,
    seal: SealKey,
    records: Records,
    inflight: InflightStore,
    /// Re-adopted live judgments from before a restart, keyed by [`pr_key`].
    adopted: Mutex<HashMap<String, AdoptedJudgment>>,
    /// Every judge session it has accepted, so none judges twice.
    sessions: Sessions,
    /// Held while a generation is allocated.
    generations: Mutex<()>,
    /// Held while a judgment is published, with each PR's committed
    /// judgment whose publication failed, by [`pr_key`]: finished before
    /// that PR's next one goes out, so the latest `conary/judgment` run on
    /// a head is always the highest generation's, the one Conary reads.
    publishing: Mutex<HashMap<String, Record<Judgment>>>,
}

/// A PR's key among the judgments waiting to be published.
fn pr_key(repo: &str, pr: u64) -> String {
    format!("{}#{pr}", repo.to_lowercase())
}

/// The flow's seal key, from the systemd credential named `name`: 64
/// lowercase hex characters.
pub fn seal_key(name: &str) -> Result<SealKey, String> {
    let bytes = burrow_producer::credential::read(name)?;
    let text = String::from_utf8(bytes).map_err(|_| format!("{name} isn't text"))?;
    SealKey::from_hex(text.trim()).map_err(|e| format!("{name}: {e}"))
}

/// The sealed comment judgment `j` is posted as: its reasons, with nothing
/// in them that could read as a marker, and then its issuance.
pub fn comment(seal: &SealKey, j: &Judgment) -> Result<String, String> {
    let verdict = j.verdict.ok_or("a judgment holds no verdict")?;
    let provenance = j
        .provenance
        .clone()
        .ok_or("a judgment holds no provenance")?;
    let basis = j.basis.clone().ok_or("a judgment holds no basis")?;
    let issued = seal
        .judgment_by(
            &j.repo,
            j.pr,
            verdict,
            &j.revision,
            j.generation,
            provenance,
            basis,
        )
        .map_err(str::to_owned)?;
    let reasons = j.reasons.trim().replace("<!--", "&lt;!--");
    Ok(format!("{reasons}\n\n{issued}"))
}

impl Producer {
    pub fn new(
        cfg: Config,
        read: Read,
        github: GitHub,
        judges: Box<dyn Judges>,
        signer: Signer,
        seal: SealKey,
    ) -> Result<Self, String> {
        let records = Records::open(&cfg.state.join("records")).map_err(|e| e.to_string())?;
        let inflight = InflightStore::open(&cfg.state.join("inflight"))?;
        Ok(Self {
            cfg,
            read,
            github,
            judges,
            signer,
            seal,
            records,
            inflight,
            adopted: Mutex::default(),
            sessions: Sessions::default(),
            generations: Mutex::new(()),
            publishing: Mutex::default(),
        })
    }

    /// At startup: re-adopt live surviving look/build units recorded in
    /// `inflight/`, stop any orphaned or paused units, finish committed
    /// judgments (comment if absent, then check run), and withdraw orphaned
    /// uncommitted records. How many records it finished.
    pub fn reconcile(&self) -> Result<usize, String> {
        let mut candidates = Vec::new();
        let mut keep_records = HashSet::new();
        let mut kept_looks = HashSet::new();
        let mut kept_builds = HashSet::new();
        for entry in self.inflight.read_all()? {
            if admission::repo_admitted(&self.cfg.settings, &entry.repo).is_ok()
                && self.judges.adopt_inflight(&entry)?
            {
                keep_records.insert(entry.record_id.clone());
                match &entry.phase {
                    InflightPhase::Looking { look_id, .. } => {
                        kept_looks.insert(look_id.clone());
                    }
                    InflightPhase::Building { build_id, .. } => {
                        kept_builds.insert(build_id.clone());
                    }
                }
                candidates.push(entry);
            } else {
                let store = self.inflight.clone();
                let remove_id = entry.id.clone();
                let stopped = self.judges.reject_inflight(
                    &entry,
                    Box::new(move || {
                        store.remove(&remove_id);
                    }),
                )?;
                if !stopped {
                    // Stop failed transiently and is being retried in the
                    // background by `VacateWatcher`; keep the folder/unit out
                    // of synchronous `cleanup_orphans` so startup completes
                    // while retries continue with the inflight record intact.
                    match &entry.phase {
                        InflightPhase::Looking { look_id, .. } => {
                            kept_looks.insert(look_id.clone());
                        }
                        InflightPhase::Building { build_id, .. } => {
                            kept_builds.insert(build_id.clone());
                        }
                    }
                }
            }
        }
        let _ = self.judges.cleanup_orphans(&kept_looks, &kept_builds)?;

        let mut api = (self.github)();
        let seal = &self.seal;
        let finished = publish::reconcile_adopting_with::<Judgment>(
            &mut *api,
            &self.records,
            &self.signer,
            &keep_records,
            &mut |api, record| {
                let j = record
                    .data()
                    .ok_or_else(|| format!("record {} holds no judgment", record.id()))?;
                let _ = self.promote_claim(&j.repo, j.pr, &j.revision.head, record.id());
                let body = comment(seal, j)?;
                if !posted(api, &j.repo, j.pr, &body)? {
                    post(api, &j.repo, j.pr, &body)?;
                }
                Ok(())
            },
            &mut |api, end_of, mut adopted_records| {
                self.reconcile_claims(end_of, &keep_records)?;
                let mut adopted = self
                    .adopted
                    .lock()
                    .map_err(|_| "the adopted lock is poisoned")?;
                for entry in &candidates {
                    if let Some(record) = adopted_records.remove(&entry.record_id) {
                        let key = pr_key(&entry.repo, entry.pr);
                        if let Some(mut prev) = adopted.remove(&key)
                            && let Err(why) = self.retire_adopted(api, &mut prev)
                        {
                            adopted.insert(key, prev);
                            return Err(why);
                        }
                        adopted.insert(
                            key,
                            AdoptedJudgment {
                                inflight: entry.clone(),
                                record,
                            },
                        );
                    } else {
                        let store = self.inflight.clone();
                        let remove_id = entry.id.clone();
                        let _ = self.judges.reject_inflight(
                            entry,
                            Box::new(move || {
                                store.remove(&remove_id);
                            }),
                        )?;
                    }
                }
                Ok(())
            },
        )?;
        Ok(finished)
    }

    fn retire_adopted(&self, api: &mut dyn Api, stale: &mut AdoptedJudgment) -> Result<(), String> {
        self.judges.stop_adopted(&stale.inflight.phase)?;
        publish::withdraw(api, &self.records, &mut stale.record)?;
        let _ = self.release_claim_for(
            &stale.inflight.repo,
            stale.inflight.pr,
            &stale.inflight.revision.head,
            stale.record.id(),
        );
        self.inflight.remove(&stale.inflight.id);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn adopted_len(&self) -> usize {
        self.adopted.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// One request: its answer, or why there's none.
    pub fn handle(&self, request: Request, work: &Work) -> Result<Response, String> {
        crate::held(&request)?;
        let Task::Judge {
            repo,
            pr,
            head,
            against,
            context,
            ..
        } = &request.task
        else {
            return Err("the judge judges alone".into());
        };
        admission::repo_admitted(&self.cfg.settings, repo)?;
        let req_key = inflight::request_key(&request)?;
        let pk = pr_key(repo, *pr);
        let taken = self
            .adopted
            .lock()
            .map_err(|_| "the adopted lock is poisoned")?
            .remove(&pk);
        if let Some(mut existing) = taken {
            if existing.inflight.key == req_key {
                return self.handle_joined(&request, work, existing);
            }
            let mut api = (self.github)();
            if let Err(why) = self.retire_adopted(&mut *api, &mut existing) {
                self.adopted
                    .lock()
                    .map_err(|_| "the adopted lock is poisoned")?
                    .insert(pk, existing);
                return Err(why);
            }
        }
        // What the plugin offers, read once, now, next to the flow's
        // describe: what ran is held to this, whatever the settings say by
        // the time the look starts or answers.
        let offer = burrow_producer::jobs::offered(&self.cfg.settings, &self.cfg.role)?;
        let choice = request.execution.as_ref().and_then(|e| e.choice.as_ref());
        burrow_producer::jobs::chosen(choice)?;
        burrow_producer::jobs::runnable(&self.cfg.settings, &self.cfg.role, repo, &offer, choice)?;
        self.judges.refuses(&request)?;
        // Before any work: a head another PR's judgment is on can't take
        // this one's.
        self.held_by(repo, *pr, head)?;
        let flow = self.cfg.flow(repo)?;
        let authors = &flow.settings.verdict_authors;
        if authors.is_empty() {
            return Err(format!(
                "the flow in {repo} reads verdicts from no account, so no judgment of its would count"
            ));
        }
        if !self.sealed_alike(&flow.settings) {
            return Err(format!(
                "the flow in {repo} doesn't read judgments under this producer's seal key"
            ));
        }
        let source = (self.read)()?;
        let (_, revision) = current(&*source, repo, *pr, head, against)?;
        if discussion::context(&*source, repo, *pr)? != *context {
            return Err(format!(
                "{repo}#{pr}'s discussion isn't the one the judgment was asked on"
            ));
        }
        let tree = discussion::tree(&*source, repo, head)?;
        let comments = source
            .comments(repo, *pr)
            .map_err(|e| format!("{repo}#{pr}'s comments: {e}"))?;
        let generation = self.allocate(repo, *pr, highest_generation(&comments, authors))?;
        drop(source);

        let mut api = (self.github)();
        let record = self
            .records
            .begin::<Judgment>(Target {
                repo: repo.clone(),
                head: head.clone(),
                check: CHECK.into(),
            })
            .map_err(|e| e.to_string())?;
        self.issue(
            &mut *api,
            &request,
            work,
            record,
            &offer,
            &req_key,
            (revision, tree, generation),
            None,
        )
    }

    fn handle_joined(
        &self,
        request: &Request,
        work: &Work,
        mut joined: AdoptedJudgment,
    ) -> Result<Response, String> {
        let offer = Offer {
            engine: joined.inflight.offer_engine.clone(),
            models: joined.inflight.offer_models.clone(),
        };
        let mut api = (self.github)();
        let flow = match self.cfg.flow(&joined.inflight.repo) {
            Ok(f) if !f.settings.verdict_authors.is_empty() && self.sealed_alike(&f.settings) => f,
            Ok(_) => {
                if let Err(why) = self.retire_adopted(&mut *api, &mut joined) {
                    let pk = pr_key(&joined.inflight.repo, joined.inflight.pr);
                    if let Ok(mut map) = self.adopted.lock() {
                        map.insert(pk, joined);
                    }
                    return Err(why);
                }
                return Err(format!(
                    "the flow in {} no longer accepts this producer's judgments",
                    joined.inflight.repo
                ));
            }
            Err(why) => {
                if let Err(retire_err) = self.retire_adopted(&mut *api, &mut joined) {
                    let pk = pr_key(&joined.inflight.repo, joined.inflight.pr);
                    if let Ok(mut map) = self.adopted.lock() {
                        map.insert(pk, joined);
                    }
                    return Err(retire_err);
                }
                return Err(why);
            }
        };
        let _ = flow;
        self.issue(
            &mut *api,
            request,
            work,
            joined.record,
            &offer,
            &joined.inflight.key,
            (
                joined.inflight.revision,
                joined.inflight.tree,
                joined.inflight.generation,
            ),
            Some(joined.inflight.phase),
        )
    }

    /// The judgment `record` is for, judged, held to GitHub again and
    /// published. Until it's committed, an error withdraws it (unless the
    /// producer is draining for a deploy restart, which preserves both the
    /// record and its `inflight` entry for re-adoption).
    #[allow(clippy::too_many_arguments)]
    fn issue(
        &self,
        api: &mut dyn Api,
        request: &Request,
        work: &Work,
        mut record: Record<Judgment>,
        offer: &Offer,
        req_key: &str,
        judged: (conary_github::flow::Revision, String, u64),
        resumed: Option<InflightPhase>,
    ) -> Result<Response, String> {
        let Task::Judge { repo, pr, .. } = &request.task else {
            return Err("the judge judges alone".into());
        };
        let rec_id = record.id().to_owned();
        let last_phase: Mutex<Option<InflightPhase>> = Mutex::new(resumed.clone());
        let on_phase = |phase: InflightPhase| {
            *last_phase.lock().unwrap_or_else(|e| e.into_inner()) = Some(phase.clone());
            self.inflight.write(&Inflight {
                id: rec_id.clone(),
                key: req_key.to_owned(),
                record_id: rec_id.clone(),
                repo: repo.clone(),
                pr: *pr,
                revision: judged.0.clone(),
                tree: judged.1.clone(),
                generation: judged.2,
                offer_engine: offer.engine.clone(),
                offer_models: offer.models.clone(),
                phase,
            })
        };
        let (judgment, response) =
            match self.judge(request, work, offer, judged.clone(), &on_phase, resumed) {
                Ok(done) => done,
                Err(why) => {
                    if !work.draining() {
                        let last = last_phase.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        let attached = last.as_ref().is_some_and(|phase| {
                            let store = self.inflight.clone();
                            let remove_id = rec_id.clone();
                            self.judges.is_tracked(phase)
                                && self.judges.attach_stop_retry(
                                    phase,
                                    Box::new(move || {
                                        store.remove(&remove_id);
                                    }),
                                )
                        });
                        if !attached {
                            self.inflight.remove(&rec_id);
                        }
                        let _ = publish::withdraw(api, &self.records, &mut record);
                    }
                    return Err(why);
                }
            };
        self.inflight.remove(&rec_id);
        let body = comment(&self.seal, &judgment)?;
        let key = pr_key(&judgment.repo, judgment.pr);
        let (repo, pr, generation) = (judgment.repo.clone(), judgment.pr, judgment.generation);
        let head = judgment.revision.head.clone();
        let mut pending = self
            .publishing
            .lock()
            .map_err(|_| "the publishing lock is poisoned")?;
        // What an earlier judgment of this PR left goes out first, so this
        // one's run is the newest.
        let earlier = match pending.remove(&key) {
            Some(mut earlier) => self.finish(api, &mut earlier).inspect_err(|_| {
                pending.insert(key.clone(), earlier);
            }),
            None => Ok(()),
        };
        let superseded = earlier
            .and_then(|()| admission::repo_admitted(&self.cfg.settings, &repo))
            .and_then(|()| self.superseded(&repo, pr, generation));
        if let Err(why) = superseded {
            let _ = publish::withdraw(api, &self.records, &mut record);
            return Err(why);
        }
        if let Err(why) = self.records.keep(&mut record, judgment) {
            let _ = publish::withdraw(api, &self.records, &mut record);
            return Err(why);
        }
        if work.cancelled() {
            let _ = publish::withdraw(api, &self.records, &mut record);
            return Err("its request was abandoned: it publishes nothing".into());
        }
        // The head is this PR's from here on: no other PR's judgment
        // publishes a run on it. Written as a provisional claim tied to
        // `record.id()` until `commit()` succeeds, so a crash before commit
        // rolls back the uncommitted claim at startup without ever disturbing
        // an already-committed claim.
        if let Err(why) = self.claim(&repo, pr, &head, record.id()) {
            let _ = publish::withdraw(api, &self.records, &mut record);
            return Err(why);
        }
        // Past here what goes out stands: what fails is finished before this
        // PR's next judgment goes out, or at startup.
        if let Err(why) = self.records.commit(&mut record) {
            let _ = self.release_claim_for(&repo, pr, &head, record.id());
            let _ = publish::withdraw(api, &self.records, &mut record);
            return Err(why);
        }
        let _ = self.promote_claim(&repo, pr, &head, record.id());
        let published = post(api, &repo, pr, &body)
            .and_then(|()| publish::complete(api, &self.records, &self.signer, work, &mut record));
        if let Err(why) = published {
            pending.insert(key, record);
            return Err(why);
        }
        Ok(response)
    }

    /// A committed judgment published: its comment, unless it's there, and
    /// then its check run.
    fn finish(&self, api: &mut dyn Api, record: &mut Record<Judgment>) -> Result<(), String> {
        let j = record
            .data()
            .ok_or_else(|| format!("record {} holds no judgment", record.id()))?;
        let body = comment(&self.seal, j)?;
        let (repo, pr) = (j.repo.clone(), j.pr);
        if !posted(api, &repo, pr, &body)? {
            post(api, &repo, pr, &body)?;
        }
        publish::publish(api, &self.records, &self.signer, record).map(drop)
    }

    /// Why generation `generation` would no longer be the latest on
    /// `repo`'s PR `pr`: a verdict account posted it or a later one while
    /// it was judged. Its run would then hide that one's receipt.
    fn superseded(&self, repo: &str, pr: u64, generation: u64) -> Result<(), String> {
        let flow = self.cfg.flow(repo)?;
        let source = (self.read)()?;
        let comments = source
            .comments(repo, pr)
            .map_err(|e| format!("{repo}#{pr}'s comments: {e}"))?;
        if highest_generation(&comments, &flow.settings.verdict_authors) >= generation {
            return Err(format!(
                "{repo}#{pr} has a judgment of a later generation than {generation} now, so this one is superseded"
            ));
        }
        Ok(())
    }

    /// The file that says which PR's judgments `repo`'s head `head` carries.
    fn head_file(&self, repo: &str, head: &str) -> PathBuf {
        self.cfg
            .state
            .join("heads")
            .join(format!("{}+{head}", repo.to_lowercase().replace('/', "+")))
    }

    /// Whether a flow with `settings` reads judgments under this
    /// producer's seal key: given inline, it's the producer's own; given as
    /// a file, it's the file the module makes of the producer's own key
    /// for the flow's controller, which the producer can't read itself.
    /// Neither, or both (which Conary refuses to load), it doesn't.
    fn sealed_alike(&self, settings: &Settings) -> bool {
        match (&settings.judge_key, &settings.judge_key_file) {
            (Some(key), None) => *key == self.seal,
            (None, Some(file)) => *file == self.cfg.flow_key,
            _ => false,
        }
    }

    /// Why `repo`'s PR `pr` can't have a judgment on `head`: another PR's
    /// judgment was committed on it. Conary reads only a head's latest
    /// `conary/judgment` run, whichever PR it's for, so a second PR's run
    /// on a head would hide the first's receipt, and the first's
    /// judgment would no longer verify.
    fn held_by(&self, repo: &str, pr: u64, head: &str) -> Result<(), String> {
        let path = self.head_file(repo, head);
        let Some(claim) = read_claim(&path)? else {
            return Ok(());
        };
        let held = claim.pr();
        if held != pr {
            return Err(format!(
                "{repo}'s commit {head} carries #{held}'s judgment, and Conary reads one judgment's run a commit: #{pr} needs a commit of its own to be judged"
            ));
        }
        Ok(())
    }

    /// `head` made `repo`'s PR `pr`'s, kept before its judgment commits,
    /// unless another PR's it is. Called with the publishing lock held, so
    /// two PRs on one head can't both claim it. If no claim exists yet,
    /// writes a provisional claim bound to `record_id` that is promoted on
    /// commit and rolled back on crash before commit.
    fn claim(&self, repo: &str, pr: u64, head: &str, record_id: &str) -> Result<(), String> {
        self.held_by(repo, pr, head)?;
        let path = self.head_file(repo, head);
        if path.exists() {
            return Ok(());
        }
        write_claim(&path, &format!("{pr} {record_id}"))
    }

    /// Promote a provisional claim bound to `record_id` into a permanent
    /// committed claim (`"<pr>"`). No-op if already committed or absent.
    fn promote_claim(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
        record_id: &str,
    ) -> Result<(), String> {
        let path = self.head_file(repo, head);
        if matches!(
            read_claim(&path)?,
            Some(HeadClaim::Provisional { pr: p, record_id: r }) if p == pr && r == record_id
        ) {
            write_claim(&path, &pr.to_string())?;
        }
        Ok(())
    }

    /// Remove a provisional claim only if it still belongs to `(pr, record_id)`.
    /// Committed claims (`"<pr>"`) and claims for other records are never touched.
    fn release_claim_for(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
        record_id: &str,
    ) -> Result<(), String> {
        let path = self.head_file(repo, head);
        if matches!(
            read_claim(&path)?,
            Some(HeadClaim::Provisional { pr: p, record_id: r }) if p == pr && r == record_id
        ) {
            remove_claim_file(&path)?;
        }
        Ok(())
    }

    /// Reconcile provisional head claims left behind by a crash between
    /// `claim()` and `commit()`/`promote_claim()`. Committed claims are never
    /// disturbed; provisional claims whose record ended `Published` are
    /// promoted, while provisional claims for withdrawn/uncommitted records
    /// not in `keep_records` are removed.
    fn reconcile_claims(
        &self,
        end_of: &RecordEnd<'_>,
        keep_records: &HashSet<String>,
    ) -> Result<(), String> {
        let dir = self.cfg.state.join("heads");
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let Some(HeadClaim::Provisional { pr, record_id }) = read_claim(&path)? else {
                continue;
            };
            if keep_records.contains(&record_id) {
                continue;
            }
            match end_of(&record_id).map_err(|e| format!("record {record_id}: {e}"))? {
                Some(End::Published) => write_claim(&path, &pr.to_string())?,
                Some(End::Withdrawn) | None => remove_claim_file(&path)?,
            }
        }
        Ok(())
    }

    /// A look's judgment of `request`, held to the request, to the
    /// flow's choice and to GitHub again, ready to keep, and the answer
    /// the flow gets.
    fn judge(
        &self,
        request: &Request,
        work: &Work,
        offer: &Offer,
        (revision, tree, generation): (conary_github::flow::Revision, String, u64),
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
        resumed: Option<InflightPhase>,
    ) -> Result<(Judgment, Response), String> {
        let Task::Judge {
            repo,
            pr,
            head,
            against,
            why,
            context,
            ..
        } = &request.task
        else {
            return Err("the judge judges alone".into());
        };
        let answer = self
            .judges
            .judge_tracked(request, work, on_phase, resumed)?;
        if work.cancelled() {
            return Err("its request was abandoned: it publishes nothing".into());
        }
        if answer.contract != request.contract {
            return Err("the look answered in another contract".into());
        }
        let Answer::Judge {
            verdict,
            why: reasons,
        } = answer.answer
        else {
            return Err("the look's answer isn't a judgment".into());
        };
        if reasons.trim().is_empty() {
            return Err("the judge gave no reasons".into());
        }
        let execution = answer
            .execution
            .filter(|e| e.context == Context::Fresh)
            .ok_or("the judge's answer doesn't say it ran fresh")?;
        if answer.by.session.as_deref() == Some(crate::FIXTURE_SESSION) {
            return Err("the judge's answer names the plugin's fixture session".into());
        }
        // Conary's own fresh-judge rule, before anything is published: never
        // the author's session, a reviewer's, or one that judged before.
        self.sessions
            .accept(&request.task, &Context::Fresh, &answer.by)
            .map_err(|e| format!("the judge's session can't judge this: {e}"))?;
        // What ran is what the plugin offered when the request came and the
        // flow chose, before it's sealed: Conary would refuse the answer,
        // but not what went out.
        burrow_producer::jobs::ran_as(
            offer,
            request.execution.as_ref().and_then(|e| e.choice.as_ref()),
            &answer.by.engine,
            &execution,
        )?;
        let provenance = Provenance {
            by: answer.by.clone(),
            execution: execution.clone(),
        };
        if !provenance.valid() {
            return Err("the judge's answer doesn't say what ran, in which session".into());
        }

        // GitHub again, before anything goes out: the same head, base,
        // description and discussion as it was asked on.
        let source = (self.read)()?;
        let (_, now) = current(&*source, repo, *pr, head, against)?;
        if now != revision {
            return Err(format!("{repo}#{pr} moved while it was judged"));
        }
        if discussion::context(&*source, repo, *pr)? != *context {
            return Err(format!(
                "{repo}#{pr}'s discussion changed while it was judged"
            ));
        }
        drop(source);

        let judgment = Judgment {
            repo: repo.clone(),
            pr: *pr,
            revision,
            tree,
            generation,
            verdict: Some(verdict),
            provenance: Some(provenance),
            basis: Some(Basis {
                why: why.clone(),
                context: context.clone(),
            }),
            reasons: reasons.clone(),
        };
        let response = Response {
            contract: request.contract.clone(),
            by: answer.by,
            execution: Some(execution),
            answer: Answer::Judge {
                verdict,
                why: reasons,
            },
        };
        Ok((judgment, response))
    }

    /// The next generation for `repo`'s PR `pr`, past every one it issued
    /// and `highest`, the most any verdict account posted: kept before it's
    /// returned, so none is ever issued twice.
    fn allocate(&self, repo: &str, pr: u64, highest: u64) -> Result<u64, String> {
        let _held = self
            .generations
            .lock()
            .map_err(|_| "the generations' lock is poisoned")?;
        let dir = self.cfg.state.join("generations");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(format!("{}+{pr}", repo.to_lowercase().replace('/', "+")));
        let kept = match std::fs::read_to_string(&path) {
            Ok(text) => text
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("{} isn't a generation", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let next = kept
            .max(highest)
            .checked_add(1)
            .ok_or_else(|| format!("{repo}#{pr} has no generation left"))?;
        let write = || -> std::io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            file.write_all(next.to_string().as_bytes())?;
            file.as_file().sync_all()?;
            file.persist(&path).map_err(|e| e.error)?;
            std::fs::File::open(&dir)?.sync_all()
        };
        write().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(next)
    }
}

/// Whether a comment saying exactly `body` is on `repo`'s PR `pr`.
fn posted(api: &mut dyn Api, repo: &str, pr: u64, body: &str) -> Result<bool, String> {
    let pages = burrow_github::pages(
        api,
        &format!("repos/{repo}/issues/{pr}/comments?per_page=100"),
    )?;
    Ok(pages
        .iter()
        .flat_map(|p| p.as_array().cloned().unwrap_or_default())
        .any(|c| c["body"].as_str() == Some(body)))
}

fn post(api: &mut dyn Api, repo: &str, pr: u64, body: &str) -> Result<(), String> {
    call(
        api,
        "POST",
        &format!("repos/{repo}/issues/{pr}/comments"),
        Some(&json!({ "body": body })),
        None,
    )
    .map(drop)
    .map_err(|e| format!("couldn't post {repo}#{pr}'s sealed comment: {e}"))
}
