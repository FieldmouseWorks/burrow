# Operational history

Start with `burrow-stats status`. It shows the last successful collection per
source, any failed sources and how much history is still being scanned. Query
the affected repository or time window before drawing conclusions.

```sh
burrow-stats ci --repo org/project --since 14d
burrow-stats jobs --repo org/project --sha 528093c --json
burrow-stats phases --repo org/project
burrow-stats compare 528093c b630666 --repo org/project --since 30d --json
burrow-stats host --since 10m --until 2026-01-02T18:35:00Z
burrow-stats delivery --since 30d
burrow-stats review --repo org/project
```

The default is a seven-day overview. Durations are milliseconds. Windows
include the start and exclude the end. Use a relative duration (`m`, `h`, `d`)
or an RFC 3339 timestamp for `--since`. Percentiles are nearest rank over the
observations with that measurement. Missing values appear as `—` or JSON
`null`. A commit prefix must be unique within the repository and window.
Comparisons group each side by workflow, job and phase. Check the sample counts
on **both** sides. A single run can't establish a trend.

To investigate an opaque job name, use the JSON fields `slowest_run` and
`slowest_job` to open the corresponding observation at
`https://github.com/<repo>/actions/runs/<slowest_run>/job/<slowest_job>`.

## What the reports measure

- **CI and jobs.** Group completed attempts by GitHub workflow ID and jobs by
  their name digest within the workflow. Skips are excluded. Queue wait is
  creation to start, including any dependency wait. Workflow reruns have no
  reliable resubmission time, so their queue wait is unknown. Execution runs
  from start to completion (last update for workflows). The window uses the
  workflow attempt's completion. Failure percentage covers success, failure and
  timeout outcomes. Rerun and recovery percentages use distinct observed run IDs.
  An attempt number above one identifies a workflow rerun. A job rerun
  requires the same series in two attempts in the window.
  Recovery means failure or timeout followed by success on a later attempt of
  the same run and series. It is a flake proxy. Retries with a new run ID and
  retries within one step are invisible.
- **Phases.** Read selected Conary step logs for gate and negative judge
  timings. Match inspection workspace metrics to the judge's tree. Count
  materialization once per inspection. A judge `fail` means the test caught
  the old code. Catch rate is `fail / (fail + pass)`. Exclude `none` and errors.
  This report counts observed jobs, including those on changes that never land.
  Log-derived values are observations only. They never authorize a change.
- **Delivery.** Use GitHub's PR creation and merge times for lead time.
  The optional `conaryd` join uses only `change.get` and matches repository,
  PR number and landed revision head. Revert percentage covers matched
  landings. Prefer their class and attested negative result. Missing classes
  can use the latest gate class for that PR up to ten minutes after merge
  (`gate_classified`). This observation may describe an earlier revision.
  Missing judgments can use a logged judge result on the same head SHA.
  Unknown classes stay unclassified. The auto-undo proxy counts merged
  `conary/undo-green/<12 hex>-<12 hex>` branches among all merged PRs.
  Manual since-green runs can use the same branch pattern.
- **Review.** Count GitHub reviews submitted between opening and merging.
  Rounds count distinct reviewed heads. Report the wait to first submission,
  the span between first and last, and the final wait to merge. A truncated
  review history (over 100) or missing required fields makes those measures
  unknown. Local conversations, private review rounds and agent time are
  outside the data set.
- **Host.** Outer `heavy` admissions report slot wait separately from execution.
  A timeout has no execution. A child returning 75 still counts as executed.
  Switch time spans the privileged switch command, excluding confirmation.
  Cache slots are anonymous positions in the configured cache user list.
  Hits, misses and LRU evictions are differences between successive samples
  within the window, excluding resets and daemon changes. The first sample is
  a baseline. Capacity and size are the latest bytes. Pressure is the percent
  of time some task stalled on CPU, IO or memory, from the interval columns
  of `sadf -q PSI`. Each interval (up to one hour) belongs to its ending
  minute. The mean weights elapsed seconds, p95 uses populated minute means
  and peak uses individual samples.

## Operation

Enable `burrow.telemetry.enable` and persist `burrow.stateDir`. The local
listener accepts nonblocking, numeric Unix datagrams. Kernel credentials
restrict producers to root, `burrow.user`, cache users and `heavyUsers`. Only
root can report a switch. Each source account can send 60 events per minute.
A missing listener or full socket can lose events without delaying commands.
With `burrow.rustCache`, each cache user samples its own daemon every five
minutes. A small patch adds a count of actual disk LRU removals, including
the preprocessor cache. Set `saDirectory` to an existing readable directory
of daily `saDD` files to import pressure on the same cadence.

Network reads are opt-in. Set `owners` to the required GitHub App installation
owners and grant `burrow.user` access to `burrow.github.machinery`. The App
needs read access to repository metadata, Actions including logs, and PRs.
Set `conarySocket` to join local provenance. Conary remains independent.
No collector writes to the ledger or needs a signing key.

Every 15 minutes the sync visits enabled, unarchived installation repositories
pushed to within retention. It checks the newest 30 workflow runs per repo
and rotates through older pages. A completed scan of unchanged history is
revisited after six hours. The five-minute sync budget covers up to 80 job
lists and 30 targeted log downloads per pass. Job and log failures retry up to
three attempts. Logs over 8 MiB, expired logs and missing timings are visible
in coverage. Initial PR discovery reads up to 500 recent merges per repository
and flags truncation. Up to 250 ledger joins refresh per pass. Backfill can
take hours. Inspect `status` and the coverage in the report before interpreting
an empty result or a low rate.

The private SQLite WAL database is `telemetry/stats.sqlite` under
`burrow.stateDir`. The reader uses a read-only transaction and needs no
network or credentials. Pass `--db FILE` for another local database. Writers
expire data every five minutes after `retentionDays` (default 30, range 1–90),
keep at most the newest 100,000 command samples at cleanup, and cap the
database at 256 MiB plus WAL. Retention applies to the live database. Host
snapshots have their own policy.

Only identifiers needed to join measurements, fixed categories, counters and
timings survive parsing. `labels` permits selected literal workflow file stems
and job names for display. Other labels use workflow IDs and opaque job
digests. The collector discards raw responses and logs, PR and review text,
branch names, identities, prompts, command arguments, environment and tokens.
