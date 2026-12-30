//! All filters bind parameters. SQL fragments below are fixed by the report,
//! never supplied by a caller. The window is [since, until).
pub fn queries(report: &str) -> Vec<(&'static str, String)> {
    let mut out = vec![];
    let mut add = |name, sql: &str| out.push((name, sql.to_owned()));
    if report == "status" {
        add("sources", SOURCES);
    }
    if matches!(
        report,
        "overview" | "status" | "ci" | "jobs" | "phases" | "compare"
    ) {
        add("coverage", COVERAGE);
    }
    if matches!(report, "overview" | "ci" | "compare") {
        add("workflows", &ci(false));
    }
    if matches!(report, "jobs" | "compare") {
        add("jobs", &ci(true));
    }
    if matches!(report, "phases" | "compare") {
        add("phases", PHASES);
    }
    if matches!(report, "overview" | "delivery") {
        add("delivery", DELIVERY);
    }
    if report == "review" {
        add("review", REVIEW);
    }
    if matches!(report, "overview" | "host") {
        add("commands", EVENTS);
        add("cache", CACHE);
        add("pressure", PRESSURE);
    }
    out
}

const SOURCES: &str = "
SELECT source,scope,ok,at AS attempted_at,last_ok AS success_at FROM sources
WHERE ?3 IS NULL OR scope IN ('',?3) OR instr(scope,'/')=0
ORDER BY ok,source,scope";

const COVERAGE: &str = "
WITH r AS (SELECT * FROM runs WHERE at>=?1 AND at<?2 AND (?3 IS NULL OR repo=?3)
           AND (?4 IS NULL OR sha=?4)),
j AS (SELECT j.* FROM jobs j JOIN r USING(repo,run,attempt))
SELECT count(*) AS attempts, max(at) AS latest_run_at,
  count(*) FILTER(WHERE result IS NULL) AS missing_attempts,
  count(*) FILTER(WHERE jobs_at>=0) AS pending_jobs,
  count(*) FILTER(WHERE jobs_at=-1) AS unavailable_jobs,
  (SELECT count(*) FROM j WHERE log_at>=0) AS pending_logs,
  (SELECT count(*) FROM j WHERE log_at=-1) AS unavailable_logs,
  (SELECT count(*) FROM j WHERE log_at=-2) AS logs_without_timings,
  (SELECT count(*) FROM sources WHERE source='actions' AND page>1 AND (?3 IS NULL OR scope=?3)) AS scanning_history,
  (SELECT count(*) FROM sources WHERE NOT ok AND
   (?3 IS NULL OR scope IN ('',?3) OR instr(scope,'/')=0)) AS failed_sources
FROM r";

fn ci(jobs: bool) -> String {
    // GitHub numbers workflow attempts. A job may run for the very first
    // time on a retry of the workflow, so require two observations there.
    let first = if jobs { "min(attempt) OVER w" } else { "1" };
    let (observations, job, group) = if jobs {
        ("SELECT r.repo,r.run,r.attempt,r.workflow,r.label,j.job,j.name,j.series,j.result,j.wait_ms,j.run_ms
           FROM filtered r JOIN jobs j USING(repo,run,attempt)",
        "coalesce(max(name),'job-'||series) AS job,
         max(job) FILTER(WHERE slowest=1 AND run_ms IS NOT NULL) AS slowest_job,",",series")
    } else {
        (
            "SELECT repo,run,attempt,workflow,label,result,wait_ms,run_ms,NULL AS job FROM filtered",
            "",
            "",
        )
    };
    format!("
    WITH filtered AS (SELECT * FROM runs WHERE result IS NOT NULL AND at>=?1 AND at<?2
                        AND (?3 IS NULL OR repo=?3) AND (?4 IS NULL OR sha=?4)),
    observations AS ({observations}),
    attempts AS (
      SELECT *, {first} AS first_attempt,
        row_number() OVER (PARTITION BY repo,workflow{group}
          ORDER BY run_ms DESC,run DESC,attempt DESC,job DESC) AS slowest,
        min(attempt) FILTER(WHERE result IN ('failure','timed_out')) OVER w AS first_failure
      FROM observations WHERE result!='skipped'
      WINDOW w AS (PARTITION BY repo,run{group})
    )
    SELECT repo,coalesce(max(label),'workflow-'||workflow) AS workflow,workflow AS workflow_id,{job}
      max(run) FILTER(WHERE slowest=1 AND run_ms IS NOT NULL) AS slowest_run,
      max(attempt) FILTER(WHERE slowest=1 AND run_ms IS NOT NULL) AS slowest_attempt,
      count(DISTINCT run) AS runs,count(*) AS attempts,
      count(run_ms) AS timed,p50(run_ms) AS p50_ms,p95(run_ms) AS p95_ms,
      count(wait_ms) AS queued,p50(wait_ms) AS wait_p50_ms,p95(wait_ms) AS wait_p95_ms,
      count(*) FILTER(WHERE result IN ('failure','timed_out')) AS failures,
      round(100.0*avg(result IN ('failure','timed_out'))
        FILTER(WHERE result IN ('success','failure','timed_out')),2) AS failure_pct,
      count(DISTINCT run) FILTER(WHERE attempt>first_attempt) AS reruns,
      round(100.0*count(DISTINCT run) FILTER(WHERE attempt>first_attempt)/count(DISTINCT run),2) AS rerun_pct,
      count(DISTINCT run) FILTER(WHERE result='success' AND attempt>first_failure) AS recovered,
      round(100.0*count(DISTINCT run) FILTER(WHERE result='success' AND attempt>first_failure)
        /count(DISTINCT run),2) AS flake_proxy_pct
    FROM attempts GROUP BY repo,workflow{group} ORDER BY p95_ms DESC,repo,workflow")
}

const PHASES: &str = "
WITH timed AS (
  SELECT p.*,j.run,row_number() OVER (PARTITION BY p.repo,p.phase
    ORDER BY p.ms DESC,p.job DESC,p.seq) AS slowest
  FROM phases p JOIN jobs j USING(repo,job) JOIN runs r USING(repo,run,attempt)
  WHERE r.at>=?1 AND r.at<?2 AND (?3 IS NULL OR p.repo=?3) AND (?4 IS NULL OR r.sha=?4)
)
SELECT p.repo,p.phase,count(*) AS samples,p50(p.ms) AS p50_ms,p95(p.ms) AS p95_ms,
  max(p.run) FILTER(WHERE slowest=1) AS slowest_run,max(p.job) FILTER(WHERE slowest=1) AS slowest_job,
  max(p.ms) AS max_ms,round(avg(p.requests),1) AS mean_api_requests,
  count(*) FILTER(WHERE p.verdict IN ('pass','fail')) AS judged,
  count(*) FILTER(WHERE p.verdict='fail') AS caught,
  round(100.0*avg(p.verdict='fail') FILTER(WHERE p.verdict IN ('pass','fail')),2) AS catch_pct,
  count(*) FILTER(WHERE p.verdict='error') AS errors
FROM timed p
GROUP BY p.repo,p.phase ORDER BY p95_ms DESC,p.repo,p.phase";

// Lack of a classification is not R0. Prefer the actual landed revision in
// conaryd. Gate observations are explicitly counted as a secondary source.
const DELIVERY: &str = "
WITH observed AS (
  SELECT p.*,
    coalesce(p.risk,(SELECT f.risk FROM phases f JOIN jobs j USING(repo,job)
        JOIN runs r USING(repo,run,attempt)
        WHERE f.repo=p.repo AND f.pr=p.pr AND f.risk IS NOT NULL AND r.at<=p.at+600000
        ORDER BY r.at DESC,f.seq DESC LIMIT 1)) AS class,
    coalesce(p.negative,(SELECT f.verdict FROM runs r JOIN jobs j USING(repo,run,attempt)
        JOIN phases f USING(repo,job)
        WHERE r.repo=p.repo AND r.sha=p.sha AND f.phase='judge'
        ORDER BY r.at DESC LIMIT 1)) AS verdict
  FROM pulls p WHERE p.at>=?1 AND p.at<?2 AND (?3 IS NULL OR p.repo=?3)
)
SELECT repo,count(*) AS landed,count(reverted) AS ledger_joined,
  p50(lead_ms) AS lead_p50_ms,p95(lead_ms) AS lead_p95_ms,
  count(*) FILTER(WHERE class='R0') AS r0,count(*) FILTER(WHERE class='R1') AS r1,
  count(*) FILTER(WHERE class='R2') AS r2,count(*)-count(class) AS unclassified,
  count(class)-count(risk) AS gate_classified,
  count(*) FILTER(WHERE verdict IN ('pass','fail')) AS judged,
  count(*) FILTER(WHERE verdict='fail') AS caught,
  round(100.0*avg(verdict='fail') FILTER(WHERE verdict IN ('pass','fail')),2) AS catch_pct,
  count(negative) AS attested_negative,
  sum(reverted) AS reverted,round(100.0*avg(reverted),2) AS revert_pct,
  sum(undo_green) AS since_green,round(100.0*avg(undo_green),2) AS auto_undo_proxy_pct
FROM observed GROUP BY repo ORDER BY landed DESC,repo";

const REVIEW: &str = "
SELECT repo,count(*) AS landed,count(reviews) AS complete,count(first_ms) AS reviewed,
  sum(reviews) AS submissions,sum(rounds) AS reviewed_heads,
  p50(rounds) FILTER(WHERE rounds>0) AS rounds_p50,
  p95(rounds) FILTER(WHERE rounds>0) AS rounds_p95,
  p50(revisions) AS ledger_revisions_p50,
  p50(first_ms) AS open_to_first_p50_ms,p95(first_ms) AS open_to_first_p95_ms,
  p50(lead_ms-first_ms-after_ms) AS review_span_p50_ms,
  p50(after_ms) AS last_to_land_p50_ms,p95(after_ms) AS last_to_land_p95_ms
FROM pulls WHERE at>=?1 AND at<?2 AND (?3 IS NULL OR repo=?3)
GROUP BY repo ORDER BY reviewed DESC,repo";

const EVENTS: &str = "
SELECT kind,count(*) AS calls,count(run_ms) AS executed,
  count(*) FILTER(WHERE run_ms IS NULL) AS timeouts,
  count(*) FILTER(WHERE run_ms IS NOT NULL AND exit!=0) AS failed,
  p50(wait_ms) AS wait_p50_ms,p95(wait_ms) AS wait_p95_ms,
  p50(run_ms) AS run_p50_ms,p95(run_ms) AS run_p95_ms,max(at) AS latest_at
FROM events WHERE at>=?1 AND at<?2 GROUP BY kind";

// A lifetime counter's first sample is a baseline, never a window delta.
// Socket recreation (epoch) and counter resets break the series.
const CACHE: &str = "
WITH samples AS (
  SELECT *,row_number() OVER (PARTITION BY slot ORDER BY at DESC) AS recent,
     hits-lag(hits) OVER w AS h, misses-lag(misses) OVER w AS m,
     evictions-lag(evictions) OVER w AS e
  FROM cache WHERE at>=?1 AND at<?2
  WINDOW w AS (PARTITION BY slot,epoch ORDER BY at)
), deltas AS (SELECT *, h>=0 AND m>=0 AND e>=0 AS valid FROM samples)
SELECT slot,count(*) AS samples,max(at) AS latest_at,
  sum(h) FILTER(WHERE valid) AS hits,sum(m) FILTER(WHERE valid) AS misses,
  round(100.0*sum(h) FILTER(WHERE valid)/sum(h+m) FILTER(WHERE valid),2) AS hit_pct,
  sum(e) FILTER(WHERE valid) AS evictions,
  max(bytes) FILTER(WHERE recent=1) AS bytes,max(capacity) FILTER(WHERE recent=1) AS capacity
FROM deltas GROUP BY slot ORDER BY slot";

const PRESSURE: &str = "
SELECT count(*) AS minutes,sum(seconds) AS sampled_seconds,max(at) AS latest_at,
  round(sum(cpu*seconds)/sum(seconds),2) AS cpu_mean_pct,round(p95(cpu),2) AS cpu_p95_pct,max(cpu_peak) AS cpu_peak_pct,
  round(sum(io*seconds)/sum(seconds),2) AS io_mean_pct,round(p95(io),2) AS io_p95_pct,max(io_peak) AS io_peak_pct,
  round(sum(memory*seconds)/sum(seconds),2) AS memory_mean_pct,round(p95(memory),2) AS memory_p95_pct,
  max(memory_peak) AS memory_peak_pct
FROM pressure WHERE at>=?1 AND at<?2";
