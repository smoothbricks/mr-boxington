---
description: Run concurrent Cargo builds with separate target directories and one shared compiler budget.
---
# Parallel builds

Give independent Cargo commands their own target directories. mbx coordinates
their real compiler processes through a shared CPU and memory budget; Cargo
continues to plan dependencies within each build.

`check` and `clippy` need no setup. In a managed target directory, they
already write to their own [check lane](/managed-targets#check-lanes), so
`mbx clippy` runs beside `mbx build`. The rest of this page is for commands
that would otherwise share a target directory, such as two builds or several
lint configurations.

## Run independent tasks

Any task runner can start multiple mbx commands at the same time. For example,
mise runs these two lint configurations together:

```toml
# mise.toml
[tasks."lint:default"]
run = "mbx clippy --workspace -- -D warnings"
env.CARGO_TARGET_DIR = "target/clippy-default"

[tasks."lint:all"]
run = "mbx clippy --workspace --all-features --all-targets -- -D warnings"
env.CARGO_TARGET_DIR = "target/clippy-all"
```

```sh
mise run lint:default ::: lint:all
```

Separate target directories keep Cargo's directory lock from serializing the
commands. mbx shares one machine-wide compiler pool and deduplicates identical
work in flight without further configuration. See
[Machine-wide scheduling](/how-it-works#machine-wide-scheduling) for the
mechanism and [Parallel Cargo steps](/github-action#parallel-cargo-steps) for
the same setup in GitHub Actions.

## Machine-wide compile scheduling

Each Cargo process sets its own concurrency. Without coordination, several
builds can collectively start more compiler processes than the machine can
comfortably run. mbx coordinates them through a shared pool under the cache
directory. Scheduling is on by default; `MBX_SCHEDULER=0` disables it.

The pool has two independent budgets: CPU cores and memory bytes. The CPU
budget is `scheduler.cpus` (default: the machine's online logical CPUs, or a
lower CPU quota or cpuset on a parent cgroup) minus `scheduler.reserve_cpus`
(default: 0), with at least one core remaining.
The memory budget is `scheduler.memory`, which defaults to 85% of physical
memory. If a parent cgroup has a lower memory limit, the default is 85% of that
limit instead, because sibling cgroups under that parent share it. Each
container also has its own CPU and memory ceilings, described below.
Reserving CPUs does not reduce the memory budget.

A request must fit both budgets. CPU charges follow the compiler's thread
count, or a test's learned core use. Memory charges use predicted bytes from
past measurements. A compile predicted to use 24 GiB on one core therefore
leaves other cores available for work that fits the remaining memory.
Each budget allows an oversize request when no running request consumes that
resource: an oversize memory request still needs CPU room, and an oversize
CPU request still needs memory room.

For unmeasured work, the memory guess is one share: the memory ceiling of the
build's own domain divided by its CPU ceiling, rounded down. In a container,
these are the container's own ceilings, and the host budgets only limit what
all containers run together. `scheduler.reserve_cpus` comes off both the
shared pool and each build's own CPUs. Ordinary single-threaded compiles and
Cargo test binaries start at one such share, native links and unmeasured
nextest tests at two. A test binary's cold memory charge does not grow with
its thread count; higher compiler thread counts retain at least their old
memory guess.
Measurements refine later admissions and use raw predicted bytes, without
rounding to CPU shares. mbx measures compiler memory on Unix only, so on
Windows, compilations keep the starting guesses. Set
`scheduler.memory = "none"` for CPU-only scheduling.
Cargo's `-j` or `CARGO_BUILD_JOBS` adds a CPU ceiling for one build; it does
not impose another memory ceiling.

For compiles, mbx keeps separate histories for each set of emitted outputs,
crate types, explicit targets, test compilation, optimization, LTO, codegen
units, debug info, incremental compilation and compiler thread settings.
Repeated emit and crate-type flags are combined, sorted and deduplicated;
output paths and dep-info do not distinguish modes. With no emit flag, rustc
emits a link output. Clippy has separate modes. Links retain their existing
crate and code-generation-profile keys. Native C/C++ compiles keep their
never-lowered legacy maximum: their filename-only keys can collide across libraries, so small compiles must not
push another library’s heavy peak out of history. Other keys without a Rust
compile mode or link identity also retain the legacy rule.

Each Rust compile-mode or link key keeps the last **16 successful, unwrapped
peak-RSS measurements**.
The charge is the larger of the window maximum and
`window_max * exp(q)`. The calibration score is
`ln(actual_peak / admission_time_window_max)`, so a given percentage increase
has the same score for every key, regardless of its measured spread.

The target probability is **0.95**, selected by causal admission replay.
For each kind, the latest 256 scores calibrate `q` using finite-sample rank
`ceil(0.95 * (N + 1))`, clamped to the `N` available scores. Only successful,
unwrapped runs calibrate the estimate. Scores saved by older versions used a
different scale and are discarded; peak windows and sibling calibration remain.

Before 50 scores, mbx keeps its spread-based upper bound:
`exp(mean(log peaks) + t * s * sqrt(1 + 1/n))`, with the same window maximum
floor. Here `t` is a one-sided Student-t multiplier with `4 + n - 1` degrees
of freedom. The spread `s` shrinks the key's sample variance toward a pooled
spread with four prior degrees of freedom. The pool uses the median log-space
sample standard deviation over keys of the same kind with at least four
samples; fewer than ten qualifying keys use 0.5. This allows the bound to
exceed the measured peak even for a key with just one measurement. The key's reported `q` expresses this
bound as a log ratio to its window maximum.

Waiting requests that use the compiler ledger check it on each admission attempt and
re-predict their charge when the cached ledger reloads. The parsed ledger and prediction are reused until
the file changes, for at most one second.
On Unix, file identity also detects replacements with matching timestamps and sizes. When a request is admitted,
its prediction features are retained for calibration after the run, even if
other jobs update the ledger in the meantime. Nextest requests read their
separate per-test history directly and do not load the compiler ledger.

A compile mode without window samples first uses its retained legacy per-mode
entry, preserving the old headroom and crate-wide fallback rules. If that entry
is absent, mbx treats the new mode as another draw from its siblings' window
maxima: the estimate uses their mean and pooled between-mode spread, stays at
least the largest current sibling charge, and is capped at the previous
no-history charge (the legacy crate-wide maximum, or the default one-share
guess when the crate has none). The cap takes precedence over the floor. With
no sampled siblings it uses the legacy crate-wide maximum, then the default
one-share memory guess. A link without window samples first uses
its legacy per-key maximum, then its profile's recent link maximum if available (the global link window for links
without a profile), then the two-share link floor. Test-binary and nextest
histories keep their existing behavior.

Estimates can fall as old peaks roll out of the window. An OOM kill appends
its doubled measured peak, even for wrapped work, so the charge rises to at
least that value. Ordinary failures and wrapped successes do not teach the
new windows. Each window map is capped at 1024 keys, evicting the smallest
window maximum first. Legacy all-time peaks, compile sample counts and link
windows are still written with their original rules for older mbx versions.
Old ledgers read without migration; older writers can discard the new fields,
which makes new readers return to the cold-start hierarchy until they relearn.

`mbx stats --scheduler` shows each key's window size, window maximum, bound,
charge and source, alongside its legacy peak and sample count. It also shows
pooled spreads, score counts and log-ratio quantiles for each kind.
Before calibration the kind summary shows the cold-key log ratio (n=1);
JSON includes each measured key's actual log ratio. Sibling summaries keep
their standardized multipliers. Test-run charges still
defer to admission. Add `--json` for raw bytes. Without `--scheduler`, the
stats output omits this section. Charges use global scheduler settings;
a workspace `.mbx.toml` can change them for that workspace's builds.
The read-only activity snapshot shows each lease and waiter with its name, mode
key, build ID, pressure domain, age, and the charge it was really admitted or
queued with. Older records show unknown names; abandoned records can remain
visible until an admission reclaims them.

For repeated admission observation, use the lightweight activity-only projection:

```sh
mbx stats --scheduler --json --activity
```

Its version 2 JSON contains only `version`, `scheduler.activity`, and
`scheduler.first_admitted`, using the same read-only activity and
first-admission reads as the full report. It does not collect store, target or
sharing statistics, or read the memory ledger, accuracy observations or decision
histories. `--activity` requires both `--scheduler` and `--json`; other
combinations are usage errors. Full statistics keep their version 1 format.
In `mbx stats --scheduler --json`, each `scheduler.activity` row also includes
`pid`, `ticket`, `queue_position`, and `live`. A waiter exposes its recorded
process ID and ticket; the PID is recorded even with `events = false`.
`queue_position` is its 1-based position in ticket order among live pending
waiters, not filename order. Abandoned waiters have `live: false` and a null
position; a lock-probe failure gives `live: null` and a null position. Legacy
waiters without a recorded PID expose `pid: null`; their ticket is still shown.
Leases expose all four fields as null rather than reconstructing identity from
filenames. A waiter rewritten as a lease before being moved out of the queue
is no longer pending and is omitted from the waiter snapshot.
`scheduler.first_admitted` lists each active keyed interactive job's `job_id`,
`job_started_ms`, and `first_admitted_ms` on the pool clock (read-only, without
pruning), so an external supervisor can tell whether a job has been admitted and
when its interactive band expires.

Publishers take their record's exclusive lifetime lock while the newly created
file is still empty, then write the record without releasing that lock. Empty
or incomplete records are not activity rows, so observing a new record cannot
interfere with its publisher acquiring ownership.
The snapshot reads and probes each waiter through one read-only file descriptor,
without waiting, creating, truncating or reclaiming records; lease locks are
never taken. A successful probe briefly takes a shared lock on an abandoned
waiter and releases it when the file closes. A waiter whose queue path disappears
during inspection is omitted: admission or release is not an inspection failure.
Other inspection failures expose a null live status. The snapshot is not atomic
with admission or release, and `age_secs` is the opened file's modification age,
not a cumulative queue duration.

With memory weighting enabled, completed admitted compiles, links, test binaries,
and nextest tests append estimate-accuracy observations to
`<cache_dir>/scheduler/observations.jsonl`. The existing `events` setting gates
this log (on by default); `events = false` disables observations too. Each line
pairs the prediction and its source with charged CPU cores and memory bytes,
plus legacy admitted permits and bytes per permit,
measured child peak RSS (or null), outcome, wrapper status, and wait/run times.
Observations include build identity and applicable build and domain capacities.
`mbx reserve` records each reservation's CPU and memory charges, legacy weight,
wait and run times, and command
outcome; reservations have no peak measurement.
Peak RSS has the same child-process measurement limitations as the memory ledger.
Lines are smaller than 1 KiB; exceptionally long names, keys, or pressure domains
are shortened with a hash suffix to preserve distinct identities.

Before appending to a file over 8 MiB, a writer tries `observations.lock` without
waiting, then rotates to `observations.jsonl.1`, replacing the previous generation.
The usual retention bound is two approximately 8 MiB files. A busy rotation lock
can temporarily allow growth; concurrent appends and rotation can lose a few lines.
Observation failures are debug-logged and do not prevent the workload from running.

Admission transitions are recorded in `<cache_dir>/scheduler/decisions.jsonl`,
also gated by `events`, with the same best-effort 8 MiB rotation to `.1`.
Enqueue, dequeue (including gate or error reason), admission, and reclamation of
dead waiters record identity, resources, and wait age. A request gated before it
joins the queue records a `gated` event when its gate reason changes, rather than
on every retry. A dequeue records that reason too, so continued gating does not
repeat it. Request arrival time survives requeues. Admissions include whether
an older request was still waiting (`rule`: `ordered` or `passing`), free
resources in each scope, and the oldest overtaken waiters with the reason each
was passed. Events are collected while admission
is locked, then encoded and appended after the registrar is released. Concurrent
writers can therefore append events in a different order from their decisions;
use their timestamps and tickets to follow a request. An admission granted to a
waiting request by another process names that process in `granted_by`.

A waiter that releases its place empties its waiter file before unlocking it, so
a scan skips it instead of reporting it as abandoned. An abandoned event therefore
means the waiting process ended without releasing its place: it was killed,
exited without unwinding, or panicked (release builds abort on panic). Emptying
the file is best effort and has not been tested on Windows; if it fails, a normal
release can still be reported as abandoned. Abandoned events are incomplete: an
older mbx, or a process with `events = false`, can reclaim a dead waiter without
logging it. Logging errors and rotation can also lose events. In an abandoned
event, `waited_ms` is the age of the last queue stint, which a gate requeue
resets; `first_arrival_ms` gives the request's total age, and `mbx stats` uses it
to list abandoned waits over 15 minutes. With `events =
false`, admission does no decision-log work. Queue records still retain their
process ID for activity snapshots and are emptied on release.

Transitions are under 1 KiB; admission records fit within 4 KiB including the
newline and retain at most 16 overtaken waiters, oldest first. The total and
logged counts expose truncation. A normal append uses one write. After a short
write, the writer appends a newline to end the partial line; this is a separate
write, so a line from another process can still land in between and be lost.
`mbx stats --scheduler` summarizes admissions, overtakes, dequeues, gate reasons,
and abandoned waits over 15 minutes; its JSON retains all recorded ranked
overtakes. Missing entries make overtake reason counts and rankings incomplete.
Logging never changes admission policy.

The estimate-accuracy section of `mbx stats --scheduler` reads both generations,
ignoring malformed lines, and shows the retained time span as UTC dates and
times. Timestamp fields in `--json` are Unix milliseconds.
It shows total observations, reservation exceedances, the worst peak/reservation
ratio and its timestamp, and the 20 keys with the highest worst-case ratios.
`--json` includes all keys, counts, highest peaks, median and nearest-rank p90
peak/prediction ratios, and average reserved-but-unused bytes (clamped to zero
when a run exceeds its reservation). Failed and OOM-killed runs have separate
counts and still contribute to exceedances and worst cases; median, p90, and
unused-byte averages use only successful unwrapped measurements. Missing peaks
count as observations but do not contribute to measured statistics. Without
observations, this section shows a short empty-state line.

Identical compilations meet in `<cache_dir>/scheduler/inflight/`, apart from
admission: admission reads the lease and waiter directories and never lists
`inflight/`. Each compiler invocation has a lock file there, named by its
compiler adapter and invocation digest, plus an `.attempt` file each
compilation writes when it joins and a `.prediction` file holding the input
list a finished compilation leaves for the next build. Joining opens that one
path and never lists the directory, but each lookup gets slower as the
directory grows, which is why it is swept. The lock is an advisory file
lock, which the kernel releases when its holder exits or is killed; the files
stay behind for the next build of the same invocation.

The automatic collector and `mbx gc` list `inflight/` once per collection and
remove a flight whose lock nobody holds when none of its files has changed for
seven days. A flight with no `.prediction` goes after one hour instead: its
holder was killed, failed, or produced nothing cacheable, so it carries nothing
for the next build. The automatic collector removes these files at 200 a
second, a fifth of its pace for everything else, so a first sweep of about
250,000 files takes about 21 minutes. A sweep while a disk runs low, one a
build runs in the foreground, and an explicit `mbx gc` remove them at full
speed.

The pool admits requests in one order, band by band: `interactive` priority,
then `normal` (the land gate), then `low`. Within a band, a request that has
waited 30 seconds goes first, oldest first; every
other request goes in order of its predicted run time, shortest first, then by
arrival. A request's prediction is the median of its class's last eight
successful run times, kept in the memory ledger: a compile's crate, a link's
binary and profile, a test binary's or a nextest test's name, a reservation's
`--name`. A class with none takes the median of its kind's classes, and a
request whose kind has no history goes after every predicted request of its
band.

An `interactive` request decays from its job's first admitted ask when it
carries both a job identity (`MBX_SCHEDULER_JOB_ID`, `mbx reserve --job-id` or
a reservation's `job_id`) and a job start (`MBX_SCHEDULER_JOB_STARTED_MS`,
`mbx reserve --job-started` or a reservation's `job_started_ms`, in
milliseconds since the Unix epoch). Before any request of that
`(job_id, job_started_ms)` key is granted, the job keeps `interactive` even if
it waited past a bound before its first ask. On the first grant carrying that
key, mbx records `first_admitted_ms` in shared pool state beside leases and
waiters; every later ask carrying the key is admitted as `interactive` within
120 seconds of that first admission, as `normal` from 120 to 240 seconds, and
as `low` after that. The record expires with the last lease or waiter carrying
the key, so a later ask restarts the clock on its next grant. Without a
`job_id`, an `interactive` request with `job_started_ms` decays by the same
120 s and 240 s bounds from its job's start instead. The band is decided once,
when the request asks, and kept while it waits; one without a job start
(absent, or empty as cowshed sets it for every job that is not interactive, so
a nested job never inherits its caller's clock) stays `interactive`. Only an
`interactive` request reads its job identity or start, so a `normal` or `low`
request never decays. A decayed request's decision rows carry
`decayed: {from, to, elapsed_ms}`. A granted request's band no longer
matters: nothing admitted is preempted. A version that does not know a band
reads it as `low`.

A compiler or test process runs as many threads as it was charged for, so its
request starts only when all of its cores fit. An
[`mbx reserve`](#reserve-capacity-for-external-work) may start on fewer: as soon
as one core is free, or as many as its minimum names (below), it gets as many
of the cores it asked for as are free.
Memory is charged whole either way, since a process's predicted peak does not
shrink with its cores. A request that cannot start is passed by the requests
behind it that can, so a large compilation never leaves cores idle that smaller
work could use.

Passing is bounded by age. Once a request has waited 30 seconds and still
cannot start, the requests behind it in each scope it is short of wait
until it has started: every request when it is short of the shared pool, and
only the requests of its build or container when it is short of only that
build's `-j` or that container's ceiling. A large compilation therefore starts
once the pool has drained enough for it, however many small requests keep
arriving. Cancelling a waiter or killing its process releases its queue
position.

A reservation may name a minimum: `mbx reserve --min N`, or `min` on a
[served reservation](#serve-reservations-to-many-commands). Until it has
waited 30 seconds (the pool's aging bound, which the reservations endpoint
states as `aging_ms` in its `capabilities` answer), it starts only once that
many of its cores are free, and then at once on as many of the cores it asked
for as are free: `--cpus` stays a ceiling, not a target, and a grant never
grows after it starts or is taken back. The minimum is cut to the cores of the
smallest scope the reservation is charged in, so it never waits for cores no
scope has, and a minimum of one is no minimum. While it gathers, it keeps its
place in its band, and no request that asked after it or comes after it in the
order starts if it is `low` or belongs to the reservation's party: the other
reservations of the same `mbx reservations` server, which serves one Nx run,
or, for an `mbx reserve` run inside an mbx Cargo build, that build's compiles,
links and tests. Every other request passes it as it passes any request that
cannot start, and so does a request that asked after it but sorts ahead of it
and gathers toward a minimum of its own: two gathering reservations wait for
each other only in the order, never both for each other. A Cargo build's
compiles, links and tests carry that build's own id and nothing that names the
server, so a served reservation holds back only its server's reservations and
`low` work. At 30 seconds it starts on what is free, as a reservation without
a minimum does. Its decision rows carry `min`, and an admission that started
on fewer cores than its minimum carries `short_of_min: true`.

Each admission attempt serves the whole queue. Whichever process takes the
pool's lock admits, in that order, every waiting request these rules admit,
not only its own. On macOS and Linux, waiters block on lease-directory changes:
a release wakes admission scans, and a grant's rename wakes its holder. The
watch is registered before rechecking admission, so a release cannot be lost
between the check and the wait. Notifications never decide admission; the
registrar and these rules do. A request from another container is left to that
container's processes, since each container measures its own memory pressure,
but still takes its turn: the cores it could start on are left for its own
process to claim. A waiter from an older mbx keeps admitting only itself, by
its own rule.

A jittered one-to-one-and-a-half-second recheck notices memory-pressure changes
and refreshes normal-priority demand. Periodic waiters share admission passes
from their own pressure domain for two seconds rather than each rescanning the
whole queue. A holder that dies without removing its lease is therefore reclaimed
within three and a half seconds, apart from registrar contention and OS scheduling.
Lease changes trigger an immediate attempt; if the registrar is busy, the bounded
recheck still guarantees another attempt. If notifications are unavailable
or fail, waiters log the failure at debug level and use the same bounded recheck;
other platforms use that recheck too. No daemon or notification socket is needed.

Cache hits do not need compiler permits. If a process dies, the kernel
releases its permits. For the weighting and recovery details, see
[Machine-wide scheduling](/how-it-works#machine-wide-scheduling).

Live pressure control is on by default (`scheduler.pressure = true`). It
pauses further admissions, including compilations with no memory history, while
available memory is low or memory stalls show sustained pressure. The signals
mbx reads depend on the platform:

- Linux: available-memory headroom and pressure stall information (PSI), the
  kernel's measure of time lost waiting for memory
- macOS: available-memory headroom only
- Windows: neither, so pressure control does not pause admissions there

On Linux, available memory is the smaller of the host's `MemAvailable` and
the headroom of the process's memory cgroups. Headroom counts page cache, the
`active_file` and `inactive_file` figures in `memory.stat`, as available,
because the kernel can reclaim it for a compiler. A container whose limit is
filled by cached files is not short of memory. If reclaiming that cache does
slow processes down, PSI shows the stalls and pressure control pauses
admissions.

Pressure control waits only for compilations that use the memory that is
short. When a container's own limit is low or its own cgroup stalls, that
means the compilations inside that container, including any in nested
containers. Compilations in other containers sharing the cache do not keep
it waiting. When the host's memory is low or the host stalls, every
compilation in the pool counts. So at least one compilation can run in a
container that is short of its own memory, and at least one in the pool when
the host is short.

Host stalls count only while the kernel is reclaiming memory for the whole
machine, as shown by kswapd scans and direct-reclaim stalls in `/proc/vmstat`.
A cgroup that reclaims against its own `memory.high` or `memory.max`, such as
an unrelated service on a shared machine, stalls in the host's PSI too, but
another compilation would not add to that. Such stalls still count when they
are in one of the cgroups mbx runs in, and so does low headroom. Under
cgroup v1, or in the root cgroup, mbx has no stall figures of its own, so host
stalls always count there.

After five healthy
seconds, mbx admits at most one compilation every half second for five seconds,
then lifts that limit. Pressure control does not suspend running processes. To
freeze them, see
[Experimental Linux compiler supervision](#experimental-linux-compiler-supervision).

Containers that share a cache directory share permits, but mbx measures each
container's pressure from its own memory readings and pauses only that
container's admissions. Suspended work is the exception: while compiler
supervision in any container has frozen a compilation, every container sharing
the cache waits for it to resume.

Containers sharing a cache directory default to the machine's CPU and physical
memory budgets for their common pool. A CPU quota, cpuset, or memory limit set
on each container's own cgroup does not lower that pool; one on a parent cgroup above
the containers does. Explicit `scheduler.cpus` and
`scheduler.memory` settings override that host budget. For example:

```toml
[scheduler]
cpus = 64
memory = "256GiB"
```

mbx also enforces a separate ceiling for each container. The ceiling is the
container's available CPUs, less `scheduler.reserve_cpus`, and a memory
ceiling. With the default memory budget, the memory ceiling is 85% of the
container's memory limit. A configured budget larger than the limit is also
held to 85% of it; a configured budget that fits within the limit applies as
configured. All builds in that container share the
ceiling; other containers draw from their own ceilings and the common host pool.
Pressure control remains local to each container. During an upgrade, older
compiler leases without a container identity count against every container
until they finish. Records from older wrappers reserve their full legacy
weight in cores and that weight times their original memory share in bytes.
New wrappers still write the original weight and memory share for older readers;
new records carry exact CPU and memory charges as well. Older mbx versions
read the same single-number charge as today, including its cap at the writing
process's own capacity; new versions read the exact cores and bytes. Upgrade
all wrappers sharing the pool to admit everything by one rule.

Set `scheduler.pressure = false` (`MBX_SCHEDULER_PRESSURE=0`) to admit
compilations on permits and memory estimates alone. Disabling the scheduler or
setting `scheduler.memory = "none"` also disables pressure control. If the
pressure probes fail, scheduling falls back to the same permit and estimate
checks.

Use `scheduler.priority = "interactive"` (`MBX_SCHEDULER_PRIORITY=interactive`)
for work a person or agent waits on, such as an agent's edit-feedback test,
with `MBX_SCHEDULER_JOB_ID` and `MBX_SCHEDULER_JOB_STARTED_MS` set for its job,
and `scheduler.priority = "low"` for an editor's background check or CI on a
shared machine. A waiting request of a higher band goes before every one of a
lower band, so lower-band work starts only on room no waiting higher-band
request can use; with none waiting, it may use the whole budget. Nextest run
reservations and their slices stay within the container's own CPU and memory
ceilings, including when test history predicts greater resource use.

## Reserve capacity for external work

Use `mbx reserve` for a command whose work consumes the same host CPU or
memory but does not run through mbx, such as a build in a VM or container:

```sh
mbx reserve --memory 6GiB --cpus 4 -- ./run-windows-build-in-vm.sh
```

`--cpus` is a maximum. The command starts as soon as one core is free (or its
`--min` until it has waited 30 seconds), on as
many of the cores it asked for as are free then, and the reservation holds
those. Both `MBX_RESERVE_CPUS` and `MBX_RESERVED_CPUS` report the granted
count. Memory is reserved exactly, and the command waits until all of it
fits; an omitted resource reserves zero. Once the reservation is granted, a dedicated
worker holds it until the external command exits. Killing the invoking `mbx reserve`
process alone does not release capacity while that worker still waits for the
command. On Unix the worker also stays alive through HUP, INT, QUIT and TERM,
so ^C, a hangup, or a signal sent to the whole process group does not release
capacity until the command itself has exited. A crashed worker does release its lease
through the operating system.
For example, a runner can size its workers from its actual grant:

```sh
mbx reserve --cpus 4 -- sh -c 'gradle --max-workers "$MBX_RESERVED_CPUS" test'
```

A reservation that holds no cores, because `--cpus` is omitted or `0`, removes
both variables, including values inherited from an enclosing reservation.
The command must wait for work it launches: detached background processes can
outlive the reservation and are not covered after the command exits. That
includes a nested `mbx reserve`: run by a command a reservation already covers,
it runs its own command under the enclosing grant at once, without a lease of
its own, instead of queueing behind capacity its enclosing reservation holds;
both variables report the smaller of its `--cpus` and the enclosing grant's
count, or its `--cpus` when no enclosing grant names one.
`--memory` is measured against `scheduler.memory`; omit it when memory
scheduling is disabled. Use `--priority interactive` with `--job-id` and
`--job-started` for work someone waits on, and `--priority low` for background
work that should go after waiting normal-priority work; an admitted
reservation, like an admitted compiler, is never preempted or narrowed. `--grant-fd` tells a
supervisor when the reservation gets its capacity; see
[Tell a supervisor when work holds capacity](#tell-a-supervisor-when-work-holds-capacity).
`--name nx:<workspace>:<task>` names the reservation's class: the pool records
its run time under that name and orders it by the class's history. Without
`--name`, a reservation is named `mbx reserve` and predicted by the median of
the named classes. `--min N` names the fewest of its `--cpus` it starts on
before it has waited 30 seconds; see
[Machine-wide compile scheduling](#machine-wide-compile-scheduling).

### Serve reservations to many commands

`mbx reserve` spends a process, and the worker that holds its lease, on every
reservation. A runner that starts many short external commands, such as an Nx
run's tasks, starts `mbx reservations` once and asks it instead:

```sh
mbx reservations "$XDG_RUNTIME_DIR/reservations.sock"
```

mbx creates the socket readable and writable only by its user, prints
`listening` on standard output once it accepts connections, and serves until
its standard input closes, removing the socket as it exits. Start it with a
pipe on its standard input whose write end only the starter holds, so the
server, and every grant it serves, ends with the starter.

A client connects and writes one JSON object per line:

```text
→ {"type":"reserve","id":1,"cpus":4,"priority":"low"}
← {"type":"granted","id":1,"cpus":2}
→ {"type":"release","id":1}
```

`reserve` asks for at most `cpus` cores at a `priority`, with an optional
`memory` in bytes, an optional `name`, the class its run time is predicted
by, an optional `job_id` and `job_started_ms`, and an optional `min`, the
fewest of its cores it starts on before it has waited 30 seconds, and is
admitted exactly as
`mbx reserve --cpus --priority --memory --name --job-id --job-started --min`
is: the same pool, the same order, and as many of its cores as are free once
one is, or once its `min` are. Every reservation one server serves belongs to
that server's party. The answer is `granted` with the cores the request
holds, or `refused` with the pool's error, among them a `min` of 0, a `min`
above `cpus`, after which the connection keeps serving.
`release` gives a grant back, or withdraws a request that still waits; it has
no answer. One connection may hold many grants under distinct ids, answered in
the order the pool grants them, and an id is free again once released. Closing
the connection releases every grant it holds and withdraws every request it has
waiting, so a client that dies gives back what it had. A line that is not a
request, a second live request under one id, or a release of an id the
connection does not hold is answered `{"type":"error","error":"..."}`, and the
connection is closed with the same effect.

`{"type":"capabilities"}` is answered
`{"type":"capabilities","test_gate":true,"aging_ms":30000}` by an mbx whose test
runner asks a [test gate](#schedule-test-binaries) before it starts a nextest
test, with `aging_ms` stating the pool's aging bound, which a `min` gathers for
at most; an mbx that does not know the request answers an error and closes the
connection.

A served reservation runs no command, so mbx sets no `MBX_RESERVE_CPUS` and
announces nothing on a grant descriptor: the client hands the granted count to
the work it starts, as `mbx reserve` hands its command `MBX_RESERVE_CPUS`, and
runs that work with `MBX_SCHED_DISABLE=1` and an empty `MBX_SCHED_DIR`, so mbx
builds inside it run under the grant instead of queueing beside it.
`mbx reservations` refuses to start inside an enclosing reservation, and it
serves only a Unix socket.

## Schedule test binaries

By default, permits cover compilers only. When several test commands reach
their test runs together, each libtest harness can start threads across the
machine. Set `scheduler.tests = true` (`MBX_SCHEDULER_TESTS=1`) to run test
binaries through the same pool:

```sh
MBX_SCHEDULER_TESTS=1 mbx test --workspace   # this run
mbx settings set scheduler.tests true        # every run from now on
MBX_SCHEDULER_TESTS=1 mbx nextest run        # schedule each nextest test
```

mbx becomes Cargo's target runner for `cargo test` and `cargo nextest`, and
calls any runner you have configured. Cargo test binaries wait for permits as
a suite; `nextest run` holds cores for the whole run, and falls back to
waiting separately for each test when it cannot. Listing tests does not take a
permit.

For Cargo test, each test binary waits for permits before it starts:

- Once a binary has been measured, it asks for the average number of cores it
  kept busy: CPU time divided by wall time, rounded to the nearest core.
- Before a CPU observation exists, `--test-threads=N` or `RUST_TEST_THREADS=N`
  asks for the smaller of `N` and half the CPU budget, rounded up. Without a
  stated count, the binary asks for that half-budget. The harness still runs
  its configured `N` threads; this is a cold reservation estimate, not a
  harness thread limit. A measured CPU observation replaces the estimate on
  the next run, including when it exceeds half the CPU budget.
- Memory is charged separately using the binary's measured peak. Before a
  memory observation exists, one default memory share is charged once per
  binary, not once per harness thread.

This avoids a cold binary becoming a whole-machine head-of-line request. On
2026-10-29, PID 21674 requested 18 CPU and 116.8 GB for an unmeasured
18-thread binary, then waited 279 seconds behind a one-core compilation.
The binary ran for 50 ms and peaked at 18.4 MB. The cold bounds leave room for
other work while observations learn what that binary actually uses.

For Cargo test, only complete suite runs are measured; a run narrowed by a
test name, `--skip`, or `--ignored` is not. A run under a second is too short
to average, so the binary is recorded as one core. A recorded core count only goes up,
because a suite measured on a busy machine gets fewer cores than it would use.
mbx measures CPU and memory on Unix only. On Windows, a Cargo test binary
keeps these cold CPU and memory estimates. An unmeasured nextest test asks
for one core and, when memory scheduling is on, two default memory shares.

On Linux, a running test gives back cores it is not using. Every second, mbx
measures the CPU time of the test binary and every process it starts. It
charges the test's permit for the most cores the test kept busy in any second
of the last five, at least one, and the cores it gives up go to other builds
and tests. When the test needs more again, its charge rises at once, up to
what it was admitted for. The charge is bookkeeping, not a limit, so a test is
never slowed down. When it takes cores back that another build was admitted
into, the machine is briefly busier than the pool allows. If mbx stops
updating a lower charge, for example because it can no longer write it, the
test counts for all it was admitted for again within ten seconds. On other platforms,
a test keeps the cores it was admitted for until it exits.

A Cargo test binary that waits ten seconds for permits says so on stderr and
names what holds the pool:

```text
mbx: this test binary has waited 10s for scheduler capacity; held by app [test] (8 cores), 2 reservations (4 cores)
```

History is kept per Git repository, package, and test binary. Worktrees of one
repository share it; separate clones and unrelated projects do not. Outside
Git, projects that share a package and test name share history. A run with a
stated thread count keeps its history apart from runs at the default thread
count.

Nextest history is kept separately for each Git repository, nextest binary ID,
and test name. A test with history uses its own measurements. A new test uses
the largest measurements of other tests in that binary; when the binary has
no history, it starts with one core and, when memory scheduling is on, two
memory permits. Successful tests record their measured peak even when they use
less than one default memory share, so later runs can use a smaller estimate. On Unix, peak
memory is the largest single process reported by `rusage`; a descendant's
peak is folded in when it exits, but concurrent child processes are not added
together.

`cargo nextest run` waits for capacity once, before its first test. nextest
lists every test binary before it runs any test and does not time the listing,
so mbx holds the run's cores there: the number of tests nextest runs at once
(`--test-threads`, `-j`, or `NEXTEST_TEST_THREADS`; otherwise one per CPU)
times the cores a test in the run's first binary has used, never more than the
pool. The tests then draw from that reservation, not from the machine, so a
busy host never counts toward `slow-timeout` or `terminate-after`. If the pool
is busy, mbx says on stderr that the run is waiting and names what holds the
pool. On Linux, the reservation follows what the run's tests hold and wait
for. Once fewer tests are left than nextest runs at once, the cores the
finished ones held go back to the machine after five seconds. They are not
given back before the first test starts. When the reservation is
smaller than the run's demand, because the pool is smaller than
`--test-threads` times a test's cores, tests wait for one another's cores and
that wait does count. Lower `--test-threads` to match. The reservation is
released when the run ends, so another run can start only after it. Tests are
still measured, and their history sizes later runs.

Inside `mbx reserve`, or anywhere `MBX_SCHED_DISABLE` is set, `cargo nextest
run` takes no reservation of its own: the enclosing lease already pays for its
tests, which start without waiting. nextest still picks its own width, so pass
`--test-threads "$MBX_RESERVED_CPUS"` to keep it within the lease. Those runs
do not record test history.

A test run any other way, such as a run that nextest starts without listing
first, still waits for its own permits. nextest starts that test's clock when
it starts mbx's runner and offers no way to pause it, so the wait counts as
test time. The test can be reported as SLOW, and with `terminate-after` it can
be killed before it starts. After one second of waiting, mbx writes a note to
the test's stderr naming what holds the pool, which nextest shows beside the
report. In that case, leave room in `terminate-after`, or lower nextest's
`--test-threads`. A supervisor outside nextest, such as one that stops a test
run making no progress, can tell queued tests from running ones with a
[grant descriptor](#tell-a-supervisor-when-work-holds-capacity).

A supervisor that holds a reservation for a whole nextest run can admit its
tests itself. With `MBX_TEST_GATE=<unix socket>` in the run's environment,
mbx's runner connects to that socket before it starts each nextest test,
after the pool has admitted the test where the pool admits tests, writes one
line, `{"binary":"<NEXTEST_BINARY_ID>","test":"<NEXTEST_TEST_NAME>"}`, starts
the test when the line `go` answers, and keeps the connection open until the
test has exited, so the gate reads a test's end, or its death, as the
connection's end. A gate that cannot be reached, that closes before it
answers, or that answers anything else fails the test, naming the gate, and
the test does not start. The test's own processes do not inherit the
variable. The wait counts toward nextest's `slow-timeout` as a wait for
permits does. Cargo test binaries, listings and doctests ask no gate.

Builds a test starts, such as trybuild or compile-fail suites, are charged to
the test's permits and run without taking permits of their own.

These run unscheduled:

- doctests
- `cargo test --no-run`
- nextest test listings
- commands with `--config`, a `+toolchain` override, or a directory change
  (`-C`, `--directory`)
- tests run from `--archive-file` when their binaries target a triple other
  than the requested or host target
- test binaries run directly, without `cargo test` or `cargo nextest`
- other test runners

## Tell a supervisor when work holds capacity

A supervisor that stops work making no progress cannot tell a process waiting
for capacity from one that is running. A grant descriptor tells it: mbx writes
one byte to the descriptor for each event, `g` when a hold of capacity begins
and `r` when that hold is released.

Set `MBX_GRANT_FD` to a descriptor number, open that descriptor for writing,
and every admission mbx makes in the process tree announces itself there:
compilers, each Cargo test binary or nextest test, and `mbx reserve` without
`--grant-fd`. Each holder writes its own `g` and `r`, so a supervisor that
counts them knows whether any of its processes holds capacity, and can run its
clock only while one does:

```sh
MBX_GRANT_FD=5 mbx nextest run 5>"$SUPERVISOR_PIPE"
```

Every process in the tree inherits the descriptor, and work that runs under a
grant, such as a test's own builds, makes no admissions of its own. mbx ignores
the variable, logging why at debug level, when the descriptor is not open for
writing, is standard input, output or error, or is not one the process
inherited.

`mbx reserve --grant-fd N` announces one reservation on descriptor `N` in
place of `MBX_GRANT_FD`: `g` once capacity is granted, before the command
starts, and `r` after the command exits. The command does not inherit `N`, and
mbx closes it after `r`, so end of file without a `g` means mbx exited before
it got capacity. A reservation nested in another is granted at once. mbx
refuses a `--grant-fd` it cannot write to before it reserves anything, and runs
the command only once `g` is written.

A supervisor can also identify a queued request through the public activity
snapshot above. Positive queue evidence requires `kind: "waiter"`, `live: true`,
a recorded PID and ticket, and a positive `queue_position`. It must corroborate
the PID against its own task's live process group or descendants, never match a
name or infer queueing from silence. An abandoned row, a lease, an unavailable
probe or missing PID is not evidence of admission waiting. Recheck the snapshot
as work is admitted; the grant descriptor remains the capacity-hold signal.

A holder killed by a signal writes no `r`. Its supervisor then counts a hold
that never ends, and its clock keeps running as it would without a grant
descriptor. Grant descriptors are a Unix interface.

## Choose the scope of a limit

| Limit                                | Affects                                                    |
| ------------------------------------ | ---------------------------------------------------------- |
| `scheduler.cpus`, `scheduler.memory` | The shared compiler pool                                   |
| `scheduler.reserve_cpus`             | CPU cores left outside that pool                           |
| Cargo `-j` or `CARGO_BUILD_JOBS`     | CPU cores one build may hold                               |
| `scheduler.priority`                 | Whether a build goes before or after other waiting work    |
| `scheduler.tests = true`             | Whether Cargo test binaries and nextest tests take permits |

A memory budget schedules work using measurements; it is not an operating-system
memory limit. A compiler process can still exceed its estimate. For laptop
settings, see
[Keep a laptop responsive](/cookbook/local-development#keep-a-laptop-responsive).

## Experimental Linux compiler supervision

Pressure control only holds back new compilations. With supervision, mbx can
also freeze running compilers while memory is under pressure and resume them
when pressure recovers.

::: warning Experimental
Compiler supervision is experimental and off by default. It needs Linux and a
delegated cgroup v2 directory. If you enable it where delegation is unavailable
or on another platform, mbx warns once per build and continues with admission
scheduling.
:::

`scheduler.suspend = true` (`MBX_SCHEDULER_SUSPEND=1`) opts compiler processes
into cgroup supervision. Supervision also needs:

- `scheduler.cgroup_root` (`MBX_SCHEDULER_CGROUP_ROOT`) set to the absolute
  path of a writable, delegated cgroup v2 directory
- pressure control and memory scheduling, which are both on by default

Set `scheduler.suspend` and `scheduler.cgroup_root` in your global
configuration file or the environment. A repository's `.mbx.toml` cannot opt a
contributor into supervision or choose their delegated directory. mbx creates
its own cgroups inside the delegated directory and does not change limits on
it. Enabling supervision does not provision systemd units, grant permissions,
or modify host cgroup limits.

```toml
[scheduler]
suspend = true
cgroup_root = "/sys/fs/cgroup/my-delegated-builds"
```

After pressure persists for two seconds, mbx can freeze the newest eligible
compiler tree (the compiler and the processes it starts), at most one per
second. The oldest eligible compilation keeps running; when it finishes, mbx
resumes its successor to preserve progress. After pressure recovers, mbx
resumes suspended work oldest first, before it admits anything new. Frozen
compilers keep their permits. Freezing stops execution but keeps allocated
memory, so it cannot rescue a compilation that is too large to run alone.

Custom compiler wrappers, build-script binaries, test binaries, and compilers
nested inside a supervised compiler are not eligible.

mbx runs a supervisor and an independent watchdog outside the compiler cgroups.
Each watches the other's heartbeat, and the supervisor also checks its
pressure probes:

- If the supervisor's heartbeat stops, the watchdog thaws the supervisor's
  compilers and disables further suspension.
- If the watchdog's heartbeat stops, the supervisor does the same and starts a
  replacement watchdog for the compilers still running.
- If a pressure probe fails, the supervisor thaws its compilers and disables
  further suspension.

After suspension is disabled, mbx keeps cleaning up the cgroups it owns until
their compilations finish. Once an earlier supervisor's compilers have exited,
the next supervisor removes the cgroups and state it left behind.

When a compilation is cancelled, mbx thaws its cgroup before terminating any
leftover processes. Suspension itself never kills and retries a compilation;
mbx terminates orphaned descendants only to clean up after a cancellation.

mbx records suspend and resume events, plus each compilation's peak memory and
suspended time, under `scheduler/supervision-*/` in the cache directory. When a
suspended compilation finishes, mbx reports how long it spent suspended.
