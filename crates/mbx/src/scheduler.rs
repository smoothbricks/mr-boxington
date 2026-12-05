//! Machine-wide scheduling of real compiler processes.
//!
//! Cargo plans one build at a time: three simultaneous worktree builds each
//! believe they own the machine and multiply `-j`. The shims sit in front of
//! every expensive process across all of those builds at once, so this module
//! coordinates what Cargo cannot -- a permit pool under the cache directory
//! that real compilations draw from. Cache hits never touch it, and Cargo
//! keeps its own dependency scheduling; only the processes that actually cost
//! CPU and memory wait their turn. With `scheduler.tests`, the test binaries
//! `cargo test` and `cargo nextest` run draw from the same pool (see
//! `cli::test_runner`).
//!
//! The pool is a directory of *lease* files, one per admitted compilation,
//! each held under an OS file lock for the life of the compile. The kernel
//! releases those locks when their holder dies, so a killed shim can never
//! leak capacity; a lease whose lock can be taken is stale and is reclaimed
//! by the next admission scan. Admission itself serializes on one registrar
//! lock, held only long enough to scan and grant. Whoever holds it grants
//! every queued request the pool rule admits, in the pool's order, not only
//! its own: a granted waiter's queue record becomes its lease, renamed into
//! the leases directory under the lock its holder already keeps, and the
//! holder finds it when a lease-directory notification wakes it. It starts as
//! soon as any participant sees room for it.
//!
//! CPU cores and predicted memory bytes are independent budgets. A request
//! must fit both, with an empty-scope exception on each dimension so oversize
//! work can make progress. Peak-RSS history supplies the memory prediction;
//! unmeasured work keeps the original permit-based memory guess. The legacy
//! weight and permit size remain in records for older wrappers.
//!
//! Concurrent sessions may be configured with different capacities; each
//! enforces its own bound against the same leases, so the loosest
//! configuration wins and nothing deadlocks. Every failure here degrades to
//! compiling without a permit -- the pool is a courtesy, never a dependency.
//!
//! This sits above Cargo's jobserver rather than beside it. A shim waiting
//! for a permit is holding the implicit jobserver token Cargo gave it, so the
//! two systems do hold each other's resources -- but they cannot deadlock,
//! because rustc never needs a *second* token to finish: it keeps the
//! implicit one and falls back to compiling its codegen units on fewer
//! threads. The worst case is a permit holder running single-threaded, which
//! costs time and always ends.
//!
//! Beside the pool live the *flights*: one lock per invocation identity, so
//! concurrent builds that reach the same compilation deduplicate it instead
//! of merely pacing it -- see [`Flight`]. The lock ordering between the two
//! is fixed and acyclic: a flight is joined before its permit is requested,
//! never around the other way, and a waiter blocked on a flight holds no
//! permit.

#[path = "scheduler_accuracy.rs"]
mod accuracy;
pub(crate) use accuracy::Admission;
#[path = "scheduler_decisions.rs"]
mod decisions;
#[path = "scheduler_grant.rs"]
pub(crate) mod grant;
#[path = "scheduler_memory.rs"]
mod memory;
#[path = "scheduler_wait.rs"]
mod wait;

use crate::config::{Config, SchedulerPriority};
use eyre::{Context, Result};
use log::debug;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Directory under the cache root holding the pool.
const SCHEDULER_DIR: &str = "scheduler";
/// Subdirectory holding one locked lease file per admitted compilation.
const LEASES_DIR: &str = "leases";
/// Subdirectory holding one locked record per request waiting for capacity.
pub(crate) const WAITERS_DIR: &str = "waiters";
/// Subdirectory holding what each running test's lease is charged for now,
/// one file per lease, named after it. Kept out of `leases`, where a file
/// nobody holds a lock on is a dead holder's lease.
const CHARGES_DIR: &str = "charges";
/// How long a charge counts without being written again. Its follower writes
/// it every second, so one it can no longer write -- a failed write, a stuck
/// or dead follower -- lapses, and the lease counts its full grant again.
const CHARGE_LAPSE: Duration = Duration::from_secs(10);
/// How far ahead of the clock a charge may be dated and still count, for a
/// file system whose clock runs a little ahead. A charge counts for at most
/// `CHARGE_LAPSE` after it was written, however it is dated within this.
const CHARGE_SKEW: Duration = Duration::from_secs(1);
/// Subdirectory holding one locked flight file per compiling invocation.
const INFLIGHT_DIR: &str = "inflight";
/// Registrar lock serializing admission scans.
const POOL_LOCK: &str = "pool.lock";
/// Stamp every admission pass touches: something is serving the queue.
const SERVED_STAMP: &str = "served";
/// First-admission timestamps of active interactive jobs, kept under `POOL_LOCK`.
const FIRST_ADMITTED_FILE: &str = "first_admitted.json";
/// Ledger of peak compiler RSS by crate name.
const LEDGER_FILE: &str = "memory.json";
/// Lock serializing ledger updates.
const LEDGER_LOCK: &str = "memory.lock";
/// Per-test history, kept apart from the shared suite ledger.
const TEST_HISTORY_DIR: &str = "tests";
/// Magic and version for the compact per-test history format.
const TEST_HISTORY_MAGIC: &[u8; 8] = b"mbxtest\x01";
/// Bytes in a per-test history header.
const TEST_HISTORY_HEADER_LEN: u64 = 32;
/// Bytes in one per-test history record.
const TEST_HISTORY_RECORD_LEN: u64 = 24;
/// Lock serializing per-test history updates, for every binary at once.
///
/// One lock rather than one per history file, because a lock file can never
/// be removed safely: a writer already waiting on the removed file would lock
/// it while a newcomer locks its replacement. Writes are rare -- a test's
/// history changes only when a measurement exceeds it -- so they can share.
const TEST_HISTORY_LOCK: &str = "tests.lock";

/// Where the pool lives; empty means the session turned scheduling off.
pub(crate) const SCHED_DIR_ENV: &str = "MBX_SCHED_DIR";
/// Keep scheduler shims off for work already covered by an outer reservation.
///
/// A nested `mbx` command otherwise constructs a new session and re-resolves
/// configuration, which would replace an inherited empty `MBX_SCHED_DIR`.
pub(crate) const SCHED_DISABLE_ENV: &str = "MBX_SCHED_DISABLE";

/// Whether an enclosing reservation, such as `mbx reserve`, already pays for
/// this process's work, so nothing it does on a Cargo command's behalf should
/// take capacity of its own. The marker is trusted whatever its value.
pub(crate) fn covered_by_enclosing_reservation() -> bool {
    std::env::var_os(SCHED_DISABLE_ENV).is_some()
}
/// Machine-wide CPU budget after reserving cores for other work.
pub(crate) const SCHED_SLOTS_ENV: &str = "MBX_SCHED_SLOTS";
/// Configured CPU count before reserve_cpus, for the local CPU ceiling.
const SCHED_CPUS_ENV: &str = "MBX_SCHED_CPUS";
/// Exact memory budget, independent of legacy permit rounding.
const SCHED_MEMORY_BYTES_ENV: &str = "MBX_SCHED_MEMORY_BYTES";
/// `1` when the memory budget is the machine default rather than configured.
const SCHED_MEMORY_DEFAULT_ENV: &str = "MBX_SCHED_MEMORY_DEFAULT";
/// Legacy memory share; zero disables memory predictions.
pub(crate) const SCHED_SLOT_BYTES_ENV: &str = "MBX_SCHED_SLOT_BYTES";
/// Permit priority of this build's compilations.
pub(crate) const SCHED_PRIORITY_ENV: &str = "MBX_SCHED_PRIORITY";
/// Identity of the job this build's compilations run for, paired with
/// [`SCHED_JOB_STARTED_ENV`] to key its first-admission clock.
pub(crate) const SCHED_JOB_ID_ENV: &str = "MBX_SCHED_JOB_ID";
/// When the job this build's compilations run for started, on the pool clock.
pub(crate) const SCHED_JOB_STARTED_ENV: &str = "MBX_SCHED_JOB_STARTED_MS";
/// Identity shared by every compiler shim in one Cargo build.
const SCHED_PRESSURE_ENV: &str = "MBX_SCHED_PRESSURE";
/// The session's resolved events gate, including workspace overrides.
const SCHED_EVENTS_ENV: &str = "MBX_SCHED_EVENTS";
const SCHED_BUILD_ID_ENV: &str = "MBX_SCHED_BUILD_ID";
/// Whether compiler supervision may move compilers into their own cgroups.
const SCHED_SUSPEND_ENV: &str = "MBX_SCHED_SUSPEND";
/// Names the build whose permit an ancestor compiler process already holds.
/// A wrapper such as `cargo-llvm-cov` can run another `mbx-rustc` beneath the
/// one that holds a permit; asking for a second permit there deadlocks once
/// every slot is held by a parent waiting on its own child.
const SCHED_PERMIT_HELD_ENV: &str = "MBX_SCHED_PERMIT_HELD";
/// Most CPU cores one Cargo build may hold at once.
const SCHED_BUILD_SLOTS_ENV: &str = "MBX_SCHED_BUILD_SLOTS";

/// Schema version of one lease record.
const LEASE_VERSION: u8 = 1;
/// Schema version of the active interactive jobs' first-admission record.
const FIRST_ADMITTED_VERSION: u8 = 1;
/// Schema version of one flight record.
const FLIGHT_VERSION: u8 = 1;
/// Largest prediction one finished compilation leaves behind for the next.
///
/// A payload is one crate's input list, tens of kilobytes for anything real;
/// this cap is not a budget but a refusal to persist something that has
/// plainly stopped being that.
const MAX_FLIGHT_PAYLOAD: usize = 4 * 1024 * 1024;
/// Schema version of the peak-RSS ledger.
const LEDGER_VERSION: u8 = 1;
/// Most crates the ledger retains; the smallest are dropped first.
const MAX_LEDGER_ENTRIES: usize = 1024;
/// Link measurements the window keeps, newest last.
///
/// Small on purpose: it stands for what *this* machine's links cost lately,
/// and a window long enough to remember a toolchain ago would keep quoting a
/// number nothing here produces any more.
const MAX_LINK_SAMPLES: usize = 16;
/// Trust threshold used only by the independent old-reader test reference.
#[cfg(test)]
const MIN_LINK_SAMPLES: usize = 3;
/// Permits a native link costs before it has ever been measured.
///
/// Links are the out-of-memory class -- rust-lang/cargo#12912 is about little
/// else -- so they start heavy rather than waiting for history to say so.
const LINK_WEIGHT: u64 = 2;
/// Permits an unmeasured test starts with when memory scheduling is on.
///
/// Tests can allocate most of their working set at runtime, so allowing many
/// cold tests to start together can exhaust memory before history is learned.
const UNMEASURED_TEST_WEIGHT: u64 = 2;
/// How old a history file's timestamp may get before a reader refreshes it.
///
/// History is written only when a measurement rises, so a binary whose tests
/// run every day at the same cost would otherwise look unused to `mbx gc`.
/// Refreshing at most once a day keeps that one metadata write per binary
/// per day, rather than one per test.
const TEST_HISTORY_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
/// How long nextest history no test binary has updated is kept for.
const TEST_HISTORY_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Most test names retained for one nextest binary.
const MAX_TEST_HISTORY_ENTRIES: usize = 16_384;
/// How recently an admission pass must have run for a queued request to
/// leave the registrar to whoever holds it rather than wait to hold it.
const SERVED_FRESHNESS: Duration = Duration::from_secs(1);
/// Periodic waiters share a scan for two seconds; lease events bypass this.
const RECHECK_FRESHNESS: Duration = Duration::from_secs(2);
/// How long one compilation waits before saying so in the debug log.
const SLOW_WAIT_NOTICE: Duration = Duration::from_secs(60);
/// How long the available-memory gate may defer one compilation.
///
/// The gate exists to avoid piling predicted-heavy work onto a machine that is
/// already short, but a machine that stays short must not starve a build
/// forever: past this deadline the permit arithmetic alone decides.
const GATE_DEADLINE: Duration = Duration::from_secs(120);

/// The lease this process was granted most recently in each pool; see
/// `relocate_lease`.
#[cfg(any(target_os = "linux", test))]
static LAST_GRANT: std::sync::Mutex<BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Distinguishes leases created by one process, which may hold several.
static LEASE_NONCE: AtomicU64 = AtomicU64::new(0);

fn next_lease_nonce() -> u64 {
    LEASE_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// Names tried before giving up on finding an unused one.
///
/// A collision needs two processes to draw the same token, so one retry
/// already makes it vanishingly unlikely; the rest are for the pathological
/// case where the token source is not what it claims to be.
const LEASE_NAME_ATTEMPTS: usize = 8;

/// A token drawn once, distinguishing this process from one that shares its
/// pid in another namespace.
fn process_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| crate::util::random_string(8))
}

/// What one compilation, test suite, or nextest test asks the pool for.
pub(crate) struct Demand {
    /// Demand name, also keying compiler and suite history.
    name: String,
    /// Whether the invocation links a native program.
    links: bool,
    /// Compiler threads, or a test harness's configured width. A cold test
    /// reservation caps this at half the pool until CPU use is measured.
    threads: Option<u64>,
    /// Whether the ledger's record of cores this process kept busy replaces
    /// `threads`. Only test binaries are measured; a compiler is one thread.
    learns_cpu: bool,
    /// The code-generation settings of a link, which key its window of recent
    /// measurements: a release link's peaks must not stand in for a dev
    /// link that has none of its own yet.
    profile: Option<String>,
    /// A nextest test whose measurements belong in its separate history file.
    per_test: Option<TestIdentity>,
    compile_mode: Option<String>,
    /// Another wrapper may have returned a cache hit without running rustc.
    count_compile_samples: bool,
    observation: std::cell::Cell<Option<accuracy::Admission>>,
    /// Refreshed while waiting, then retained for completion calibration.
    memory_features: std::cell::Cell<Option<memory::Features>>,
    /// Frozen only for sibling-sourced admissions; never own-window features.
    sibling_features: std::cell::Cell<Option<memory::Features>>,
}

#[derive(Debug, Clone)]
struct TestIdentity {
    binary: String,
    test: String,
    /// What history said about this test when it was planned, so a finished
    /// test whose measurements raise nothing records without taking the
    /// history lock or reading the file again. `None` until planned.
    known: std::cell::Cell<Option<TestMeasurement>>,
}

impl Demand {
    pub(crate) fn new(name: &str, links: bool) -> Self {
        Self {
            name: name.to_string(),
            links,
            threads: Some(1),
            learns_cpu: false,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: None,
        }
    }

    /// Remember links by code-generation profile and non-links by compile mode.
    ///
    /// A release build with fat LTO and one codegen unit peaks several times
    /// higher than a dev link of the same binary, and the ledger never lowers
    /// a recorded peak, so without this one release build would charge every
    /// later dev link its memory. Read from the rustc flags rather than the
    /// profile name, since a custom profile inherits from `release`.
    pub(crate) fn with_link_profile(mut self, arguments: &[std::ffi::OsString]) -> Self {
        if self.links {
            let profile = link_profile(arguments);
            self.name = format!("{} [{profile}]", self.name);
            self.profile = Some(profile);
        } else {
            self.compile_mode = Some(format!(
                "{} [compile {}]",
                self.name,
                compile_profile(arguments)
            ));
        }
        self
    }

    /// Build the mode from the effective compiler flags, including a private
    /// flag appended by mbx after argument parsing. Wrapper RSS can raise a
    /// peak, but cannot establish a successful real-compiler sample.
    pub(crate) fn with_compiler_execution(
        mut self,
        arguments: &[std::ffi::OsString],
        appended_flag: Option<&std::ffi::OsStr>,
        wrapped: bool,
        clippy: bool,
    ) -> Self {
        let mut effective = arguments.to_vec();
        effective.extend(appended_flag.map(std::ffi::OsStr::to_os_string));
        self.count_compile_samples = !wrapped;
        let mut demand = self.with_link_profile(&effective);
        // Clippy runs lint passes a plain check does not, so it learns its own
        // estimate rather than borrowing one from `cargo check`.
        if clippy && demand.compile_mode.is_some() {
            demand.compile_mode = Some(format!(
                "{} [compile clippy {}]",
                demand.name,
                compile_profile(&effective)
            ));
        }
        demand
    }

    #[cfg(test)]
    pub(crate) fn compile_mode_key(&self) -> Option<&str> {
        self.compile_mode.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn counts_compile_samples(&self) -> bool {
        self.count_compile_samples
    }

    /// A test binary, remembered apart from the crate that compiled it.
    ///
    /// A cold reservation takes at most half the pool, even when the harness
    /// names a wider thread count. Most suites spend much of their time
    /// waiting; reserving the whole pool would leave capacity idle behind a
    /// large head-of-line request. Measured CPU use replaces the cold guess.
    ///
    /// A binary run with a stated thread count is remembered apart from the
    /// same binary at its default width: the two keep different numbers of
    /// cores busy.
    pub(crate) fn test(name: &str, threads: Option<u64>) -> Self {
        Self {
            // The suffix cannot collide with a crate name, for the reason
            // `ledger_key` gives.
            name: match threads {
                Some(threads) => format!("{name} [test, {threads} threads]"),
                None => format!("{name} [test]"),
            },
            links: false,
            threads,
            learns_cpu: true,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: None,
        }
    }

    /// One nextest test, remembered apart from its binary's other tests.
    pub(crate) fn nextest(binary: &str, test: &str) -> Self {
        Self {
            name: format!("{binary} {test} [nextest]"),
            links: false,
            threads: Some(1),
            learns_cpu: true,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: Some(TestIdentity {
                binary: binary.to_owned(),
                test: test.to_owned(),
                known: std::cell::Cell::new(None),
            }),
        }
    }

    /// What this demand's run times are kept and predicted by: its kind, and
    /// its class within that kind.
    fn run_class(&self) -> (RunKind, String) {
        let kind = if self.learns_cpu {
            RunKind::Test
        } else if self.links {
            RunKind::Link
        } else {
            RunKind::Compile
        };
        (kind, ledger_key(&self.name, self.links))
    }
}

/// One admitted compilation's capacity, released on drop or process death.
pub(crate) struct Permit {
    /// Taken before the file is removed. Windows refuses to delete a file
    /// anyone still holds open, so closing the handle -- not merely unlocking
    /// it -- is what lets the lease go away rather than accumulate.
    lock: Option<fslock::LockFile>,
    path: PathBuf,
    /// The build whose permit this is, when children should be told so.
    held_for_build: Option<String>,
    /// Whether this hold was announced on an inherited grant descriptor,
    /// which then hears of its release too.
    announced: bool,
    /// The cores this permit was admitted for; `None` for a waiter's record.
    granted_cpu: Option<u64>,
}

/// Leases of one name, and the cores they are charged for together.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Holder {
    /// The demand's name, or `None` for a reservation, which has none.
    pub(crate) name: Option<String>,
    pub(crate) cpu: u64,
    pub(crate) leases: usize,
}

impl Permit {
    /// The cores this permit was admitted for, which `charge_cpu` never
    /// exceeds.
    pub(crate) fn granted_cpu(&self) -> Option<u64> {
        self.granted_cpu
    }

    /// Charge this permit for `cpu` cores from now on, at least one and never
    /// more than it was admitted for. Its memory charge stays as admitted.
    ///
    /// A running test that keeps fewer cores busy than it was admitted for
    /// gives the rest back this way, and takes them again when it needs them.
    /// The lease record is never rewritten: the charge goes in a file of its
    /// own, replaced whole by a rename, so a scan reads either the old charge
    /// or the new one. A charge below the grant lapses unless it is written
    /// again within `CHARGE_LAPSE`, so one that can no longer be written gives
    /// way to the full grant. When the charge cannot be written, it is also
    /// removed, which restores the full grant at once.
    pub(crate) fn charge_cpu(&self, cpu: u64) -> Result<()> {
        let granted = self
            .granted_cpu
            .ok_or_else(|| eyre::eyre!("only an admitted permit can be charged"))?;
        let cpu = cpu.clamp(1, granted.max(1));
        let (charge, staged) = charge_paths(&self.path)
            .ok_or_else(|| eyre::eyre!("{} is not in a pool", self.path.display()))?;
        if cpu == granted.max(1) {
            // No charge is the full grant.
            return match std::fs::remove_file(&charge) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error).wrap_err_with(|| format!("failed to remove {}", charge.display()))
                }
                _ => Ok(()),
            };
        }
        let written = charge
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&staged, cpu.to_string()))
            .and_then(|()| std::fs::rename(&staged, &charge));
        written.or_else(|error| {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(&charge);
            Err(error).wrap_err_with(|| format!("failed to write {}", charge.display()))
        })
    }

    /// Tell a compiler this permit pays for that it need not ask for another.
    /// A wrapper such as `cargo-llvm-cov` can run a second `mbx-rustc` beneath
    /// it; that process does the same work, so it must not wait for a slot
    /// its own parent holds.
    pub(crate) fn mark_held(&self, command: &mut std::process::Command) {
        if let Some(build) = &self.held_for_build {
            command.env(SCHED_PERMIT_HELD_ENV, build);
        }
    }

    /// Announce this hold on the grant descriptor this process inherited,
    /// if it has one.
    pub(crate) fn announce(&mut self) {
        self.announced = grant::announce(grant::Event::Granted);
    }

    /// What the pool granted this hold, as its lease records it: the cores
    /// and memory it holds, fewer cores than it asked for when its request
    /// was moldable, and the legacy scalar older readers charge.
    pub(crate) fn granted(&self) -> Result<(Resources, u64)> {
        let bytes = std::fs::read(&self.path)
            .wrap_err_with(|| format!("failed to read lease {}", self.path.display()))?;
        let lease: Lease = serde_json::from_slice(&bytes)
            .wrap_err_with(|| format!("failed to parse lease {}", self.path.display()))?;
        Ok((lease.resources(), lease.weight))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Unlocking and closing makes the lease stale to anyone scanning,
        // which is exactly what it is: its holder has finished. The worst a
        // concurrent scan does is remove it first.
        // The charge goes first: a scan that still finds the lease then
        // counts all it was admitted for, never a charge left by nobody.
        if self.granted_cpu.is_some() {
            remove_charge(&self.path);
        }
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.path);
        if self.announced {
            grant::announce(grant::Event::Released);
        }
    }
}

/// One lease record, stored beside the lock that proves its holder is alive.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lease {
    version: u8,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode_key: Option<String>,
    weight: u64,
    #[serde(default)]
    cpu: Option<u64>,
    #[serde(default)]
    memory_bytes: Option<u64>,
    priority: String,
    #[serde(default)]
    build_id: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    /// The memory cgroups the holder sits in, named as in
    /// `cgroup::identities`. `None` for older leases and holders whose
    /// cgroups were not visible, which may sit anywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cgroups: Option<Vec<String>>,
    #[serde(default)]
    bytes_per_permit: u64,
    /// When the holder recorded `cgroups`; `None` in leases from older
    /// versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written: Option<crate::util::Stamp>,
    /// Identity of the interactive job this lease belongs to, paired with
    /// `job_started_ms` to keep its first-admission clock alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    /// Start timestamp of the interactive job this lease belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_started_ms: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Waiting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_arrival_ms: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode_key: Option<String>,
    /// The run time its class is predicted to take, which orders it among
    /// the requests of its priority that have not aged. Absent for a class
    /// with no history and from versions before that order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    predicted_ms: Option<u64>,
    ticket: u64,
    weight: u64,
    #[serde(default)]
    cpu: Option<u64>,
    #[serde(default)]
    memory_bytes: Option<u64>,
    priority: String,
    domain: String,
    /// A handoff charges the waiter's cgroups, not the registrar holder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cgroups: Option<std::borrow::Cow<'static, [String]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written: Option<crate::util::Stamp>,
    domain_capacity: u64,
    #[serde(default)]
    global_capacity: Option<u64>,
    #[serde(default)]
    cpu_cap: Option<u64>,
    #[serde(default)]
    mem_cap: Option<u64>,
    #[serde(default)]
    domain_memory_cap: Option<u64>,
    #[serde(default)]
    domain_cpu_cap: Option<u64>,
    bytes_per_permit: u64,
    build: Option<(String, u64)>,
    /// What another registrar holder needs to grant this request on its
    /// holder's behalf. Absent from versions that admit only themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff: Option<Handoff>,
    /// How many of its cores it may start on; `None` from a version before
    /// the pool rule, which orders its own requests by ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shape: Option<Shape>,
    /// The band it was declared at and the age of its job when it asked,
    /// when that age put it in a band below the declared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decayed: Option<Decayed>,
    /// The fewest cores a moldable request starts on before it has waited
    /// [`AGING_MS`]: until then it gathers freed cores toward it. Absent, it
    /// starts on one, as a request did before minimums.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min: Option<u64>,
    /// Who asked, when that is more than this one process: the
    /// `mbx reservations` server (one Nx run) a reservation was served by, or
    /// the Cargo build an `mbx reserve` runs in. A request gathering toward
    /// its minimum is not passed by a later request of its party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    party: Option<String>,
    /// Identity of the interactive job this ask belongs to, paired with
    /// `job_started_ms` to key its first-admission clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    /// Start timestamp of the interactive job this ask belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_started_ms: Option<u64>,
}

/// What any registrar holder needs to admit a queued request on its holder's
/// behalf: the global budget its holder judges itself against, and the
/// available-memory gate it is still subject to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Handoff {
    budget: Resources,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gate: Option<Gate>,
}

/// Predicted bytes the available-memory gate compares, until its deadline on
/// the pool clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Gate {
    bytes: u64,
    until_ms: u64,
}

/// How many of its cores a request may start on: Feitelson's rigid and
/// moldable jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Shape {
    /// All of them or none: a compiler or test process runs every thread it
    /// was charged for, whatever it is granted.
    #[default]
    Rigid,
    /// Any number from one up: the command `mbx reserve` runs reads the cores
    /// it was granted from `MBX_RESERVE_CPUS` and runs on them.
    Moldable,
}

struct QueueEntry {
    record: Option<Waiting>,
    ticket: u64,
    serialized_record: Vec<u8>,
    /// The charge the published record asks for, which is what a pass grants.
    resources: Resources,
    weight: u64,
    _guard: Permit,
}

impl QueueEntry {
    fn mark_released(&self) {
        // fslock unlocks before truncating. Empty the record while we still
        // hold its lock so a graceful release cannot look like a dead holder.
        // On Windows fslock locks a range far beyond the record's bytes, so
        // truncating through another handle should work there too, but that is
        // untested. If truncation fails, the old classification race remains.
        if let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .open(&self._guard.path)
        {
            let _ = file.set_len(0);
        }
    }
}

impl Drop for QueueEntry {
    fn drop(&mut self) {
        self.mark_released();
        #[cfg(test)]
        decisions::after_queue_release(self);
    }
}

/// Whether an ask's interactive decay has been decided yet.
///
/// Decided once when the request first asks, and kept while it waits. A
/// keyed interactive ask decides on its first pass under `POOL_LOCK`, after
/// pruning expired records; every other ask decides immediately.
#[derive(Clone, Debug)]
enum DecayState {
    Pending,
    Decided(Option<Decayed>),
}

struct AdmissionState {
    queued: Option<QueueEntry>,
    /// When the request first asked, on the pool clock: the age that orders
    /// it once it reaches the aging bound.
    first_arrival_ms: u64,
    shape: Shape,
    /// When the available-memory gate stops applying, on the pool clock.
    gate_until_ms: u64,
    last_gate: Option<&'static str>,
    /// The charge a pass granted this request, once it has claimed it.
    claimed: Option<(Resources, u64)>,
    /// A timeout may share a recent admission pass; a lease event must not.
    periodic: bool,
    /// What its class is predicted to run for, read once when it asks.
    predicted_ms: Option<u64>,
    /// Key of the interactive job this ask belongs to, when keyed.
    job: Option<JobKey>,
    /// The band below its declared one its job's decay put it in when it
    /// asked, decided once: a request keeps the band it asked with.
    decay: DecayState,
    /// The fewest cores it starts on before it ages, when it names one.
    min: Option<u64>,
}

impl AdmissionState {
    fn new(now_ms: u64, shape: Shape) -> Self {
        Self {
            queued: None,
            first_arrival_ms: now_ms,
            shape,
            gate_until_ms: now_ms
                .saturating_add(u64::try_from(GATE_DEADLINE.as_millis()).unwrap_or(u64::MAX)),
            last_gate: None,
            claimed: None,
            periodic: false,
            predicted_ms: None,
            job: None,
            decay: DecayState::Decided(None),
            min: None,
        }
    }

    fn with_job(
        mut self,
        priority: SchedulerPriority,
        job_id: Option<&str>,
        job_started_ms: Option<u64>,
        now_ms: u64,
    ) -> Self {
        if let Some(key) = interactive_job_key(priority, job_id, job_started_ms) {
            self.job = Some(key);
            self.decay = DecayState::Pending;
        } else {
            self.decay = DecayState::Decided(decayed(priority, job_started_ms, now_ms));
        }
        self
    }

    fn decayed(&self) -> Option<&Decayed> {
        match &self.decay {
            DecayState::Pending => None,
            DecayState::Decided(decayed) => decayed.as_ref(),
        }
    }
}

fn fits(used: u64, weight: u64, capacity: u64) -> bool {
    used == 0
        || used
            .checked_add(weight)
            .is_some_and(|total| total <= capacity)
}

/// Physical resources. A zero memory ceiling means unlimited memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Resources {
    cpu: u64,
    memory_bytes: u64,
}

impl Resources {
    fn fits(self, used: Self, request: Self) -> bool {
        // Each dimension grants its own empty-scope exception. An oversize
        // CPU request still needs memory room, and vice versa.
        fits(used.cpu, request.cpu, self.cpu)
            && (self.memory_bytes == 0
                || fits(used.memory_bytes, request.memory_bytes, self.memory_bytes))
    }
}

/// The only legacy conversion: old records reserve their full weight on both
/// axes. Keep zero as a real value for new memory-only/CPU-only reservations.
fn record_resources(cpu: Option<u64>, memory: Option<u64>, weight: u64, unit: u64) -> Resources {
    Resources {
        cpu: cpu.unwrap_or(weight),
        memory_bytes: memory.unwrap_or_else(|| weight.saturating_mul(unit)),
    }
}

impl Lease {
    fn resources(&self) -> Resources {
        record_resources(
            self.cpu,
            self.memory_bytes,
            self.weight,
            self.bytes_per_permit,
        )
    }

    fn matches_job(&self, key: &JobKey) -> bool {
        self.job_id.as_deref() == Some(key.job_id.as_str())
            && self.job_started_ms == Some(key.job_started_ms)
    }
}

impl Waiting {
    /// The party a request belongs to: the one it names, or else its Cargo
    /// build, whose compiles, links and tests carry its id.
    fn party(&self) -> Option<&str> {
        self.party
            .as_deref()
            .or_else(|| self.build.as_ref().map(|(id, _)| id.as_str()))
    }
    fn job_key(&self) -> Option<JobKey> {
        let job_id = self.job_id.as_deref().filter(|id| !id.is_empty())?;
        let job_started_ms = self.job_started_ms?;
        Some(JobKey {
            job_id: job_id.to_owned(),
            job_started_ms,
        })
    }
    fn matches_job(&self, key: &JobKey) -> bool {
        self.job_id.as_deref() == Some(key.job_id.as_str())
            && self.job_started_ms == Some(key.job_started_ms)
    }
    fn resources(&self) -> Resources {
        record_resources(
            self.cpu,
            self.memory_bytes,
            self.weight,
            self.bytes_per_permit,
        )
    }
    fn global_budget(&self, fallback: Resources) -> Resources {
        Resources {
            cpu: self
                .cpu_cap
                .or(self.global_capacity)
                .unwrap_or(fallback.cpu),
            memory_bytes: self.mem_cap.unwrap_or_else(|| {
                self.global_capacity.map_or(fallback.memory_bytes, |cap| {
                    cap.saturating_mul(self.bytes_per_permit)
                })
            }),
        }
    }
    fn domain_budget(&self) -> Resources {
        Resources {
            cpu: self.domain_cpu_cap.unwrap_or(self.domain_capacity),
            memory_bytes: self
                .domain_memory_cap
                .unwrap_or_else(|| self.domain_capacity.saturating_mul(self.bytes_per_permit)),
        }
    }
}

impl From<&Waiting> for Lease {
    /// The lease a granted request holds: the charge and identity its record
    /// asked for.
    fn from(record: &Waiting) -> Self {
        Self {
            version: LEASE_VERSION,
            name: record.name.clone(),
            mode_key: record.mode_key.clone(),
            weight: record.weight,
            cpu: record.cpu,
            memory_bytes: record.memory_bytes,
            priority: record.priority.clone(),
            build_id: record.build.as_ref().map(|(id, _)| id.clone()),
            domain: Some(record.domain.clone()),
            cgroups: record.cgroups.as_deref().map(<[String]>::to_vec),
            written: record.written,
            bytes_per_permit: record.bytes_per_permit,
            job_id: record.job_id.clone(),
            job_started_ms: record.job_started_ms,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    resources: Resources,
    weight: u64,
    predicted: Option<u64>,
    source: &'static str,
}

fn scope_used<'a>(leases: impl Iterator<Item = &'a Lease>) -> Resources {
    leases.fold(Resources::default(), |used, lease| {
        let charge = lease.resources();
        Resources {
            cpu: used.cpu.saturating_add(charge.cpu),
            memory_bytes: used.memory_bytes.saturating_add(charge.memory_bytes),
        }
    })
}

/// Whether a live compilation holds memory that `short` says is short.
///
/// The memory gates wait only for compilations whose finishing would return
/// that memory. When cgroups are short (`Some`), that means the compilations
/// inside any of them: one in another container sharing the pool frees
/// nothing here, and waiting for it would stall this container for as long as
/// any other keeps compiling. When the host is short (`None`), every
/// compilation uses that memory and all of them count. A lease that does not
/// say where its holder sits counts too, as it might be anywhere.
///
/// So under lasting pressure each cgroup still runs one compilation at a time
/// rather than none, and a host short of memory still runs one in the pool.
fn holds_short_memory(
    pool: &Path,
    live: &[Lease],
    short: Option<&[String]>,
    contains: CgroupContains,
) -> bool {
    live.iter().any(|lease| match (short, &lease.cgroups) {
        (Some(scopes), Some(cgroups)) => scopes
            .iter()
            .any(|scope| contains(pool, scope, cgroups, lease.written)),
        _ => true,
    })
}

/// Whether a process that recorded `cgroups` at a time is charged to a scope.
type CgroupContains = fn(&Path, &str, &[String], Option<crate::util::Stamp>) -> bool;

/// See `cgroup::contains`. Without cgroups, nothing can be ruled out.
fn cgroup_contains(
    pool: &Path,
    scope: &str,
    cgroups: &[String],
    written: Option<crate::util::Stamp>,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::cgroup::contains(pool, scope, cgroups, written)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pool, scope, cgroups, written);
        true
    }
}

/// The memory cgroups this process sits in; see `cgroup::identities`.
fn memory_cgroups() -> &'static [String] {
    #[cfg(target_os = "linux")]
    {
        crate::cgroup::identities()
    }
    #[cfg(not(target_os = "linux"))]
    {
        &[]
    }
}

fn domain_used(live: &[Lease], domain: &str) -> Resources {
    scope_used(
        live.iter()
            .filter(|lease| lease.domain.as_deref().is_none_or(|id| id == domain)),
    )
}

fn build_fits(live: &[Lease], build: &Option<(String, u64)>, cpu: u64) -> bool {
    build.as_ref().is_none_or(|(id, capacity)| {
        fits(
            scope_used(
                live.iter()
                    .filter(|lease| lease.build_id.as_ref() == Some(id)),
            )
            .cpu,
            cpu,
            *capacity,
        )
    })
}

/// How a grant stood to the requests queued before it, for the decision log.
#[derive(Debug, PartialEq, Eq)]
enum AdmissionDecision {
    /// No older request was waiting.
    Ordered,
    /// It started while an older request waited.
    Passing,
}

fn priority_exception(older: &Waiting, request: &Waiting) -> bool {
    band(&older.priority) > band(&request.priority)
}

fn older_exception(live: &[Lease], older: &Waiting, request: &Waiting) -> Option<&'static str> {
    if priority_exception(older, request) {
        return Some("exception:priority");
    }
    if !build_fits(live, &older.build, older.resources().cpu) {
        return (older.build.as_ref().map(|(id, _)| id)
            != request.build.as_ref().map(|(id, _)| id))
        .then_some("exception:build");
    }
    if !older
        .domain_budget()
        .fits(domain_used(live, &older.domain), older.resources())
    {
        return (older.domain != request.domain).then_some("exception:domain");
    }
    None
}

/// Who one grant of an admission pass went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grantee {
    /// The queued record at this index, admitted on its holder's behalf.
    Queued(usize),
    /// The request of the process running the pass.
    Request,
}

struct PassGrant {
    grantee: Grantee,
    decision: AdmissionDecision,
    /// How many of the pass's leases were live when this grant was decided;
    /// the grant's own lease is the next one.
    live_before: usize,
    trace: Option<decisions::Trace>,
}

#[derive(Clone, Copy)]
struct MemoryGate<'a> {
    available: &'a crate::util::Available,
    dir: &'a Path,
    contains: CgroupContains,
}

impl MemoryGate<'_> {
    fn blocks(self, live: &[Lease], needed: u64) -> bool {
        !live.is_empty()
            && self.available.bytes < needed
            && holds_short_memory(
                self.dir,
                live,
                self.available.short_of(needed).as_deref(),
                self.contains,
            )
    }
}

/// What an admission pass reads besides the leases and the queue.
#[derive(Clone, Copy)]
struct PassContext<'a> {
    now_ms: u64,
    /// The reading every request's available-memory gate compares.
    available_memory: Option<MemoryGate<'a>>,
    /// Pressure recovery or resuming suspended work spaces admissions out:
    /// the pass grants one request at most.
    single: bool,
}

/// One admission pass, as `admission_pass` judged it.
struct Pass {
    /// The leases before the pass, then one per grant in grant order.
    live: Vec<Lease>,
    /// The queue as judged: a record the pass may grant carries the budget
    /// its holder would judge itself against now.
    queue: Vec<Waiting>,
    /// The caller's request, judged the same way.
    request: Waiting,
    grants: Vec<PassGrant>,
}

/// How long a request waits before it goes ahead of the fresher requests of
/// its priority and, unable to start even so, holds back the requests behind
/// it in the scopes it is short of: the starvation bound.
pub(crate) const AGING_MS: u64 = 30_000;

/// How long after its job's first admitted ask (or its job's start when
/// unkeyed) an `interactive` request still asks as `interactive`; until
/// [`NORMAL_UNTIL_MS`] it asks as `normal`, then as `low`. The bounds of the
/// decay Danny set (tg#19152, tg#19154), moved to where the measured admission
/// sweep put them: against 30 s and 120 s, its p95 fell 27 s and 0.85 pp more
/// runs finished within the 240 s warm-cache window, and 120 s and 240 s sit
/// inside its flat optimum.
const INTERACTIVE_FOR_MS: u64 = 120_000;
const NORMAL_UNTIL_MS: u64 = 240_000;

/// Job identity and start timestamp a reservation carries for interactive decay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Job<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) started_ms: Option<u64>,
}

/// Key for an interactive job's first-admission clock.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct JobKey {
    job_id: String,
    job_started_ms: u64,
}

fn interactive_job_key(
    priority: SchedulerPriority,
    job_id: Option<&str>,
    job_started_ms: Option<u64>,
) -> Option<JobKey> {
    if priority != SchedulerPriority::Interactive {
        return None;
    }
    let job_id = job_id.filter(|id| !id.is_empty())?;
    let job_started_ms = job_started_ms?;
    Some(JobKey {
        job_id: job_id.to_owned(),
        job_started_ms,
    })
}

/// One active interactive job's first admission on the pool clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FirstAdmittedEntry {
    job_id: String,
    job_started_ms: u64,
    first_admitted_ms: u64,
}

/// On-disk record of active interactive jobs' first admissions.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FirstAdmittedLedger {
    version: u8,
    #[serde(default)]
    entries: Vec<FirstAdmittedEntry>,
}

/// Active interactive jobs' first-admission timestamps, kept beside `leases`
/// and `waiters` under `POOL_LOCK`.
///
/// On the first grant of an `interactive` request carrying `(job_id,
/// job_started_ms)`, mbx records `first_admitted_ms` here; every later ask
/// carrying that key decays by `now - first_admitted_ms`. Before any grant,
/// the job keeps `interactive`. The record expires with the last live lease
/// or waiter carrying the key.
///
/// A lost pool state (such as an mbx or host restart that clears the
/// scheduler directory) loses only the band of jobs already running past
/// their bound: such a job's next ask finds no record and starts its clock
/// again at its next grant.
#[derive(Debug, Default)]
struct FirstAdmitted {
    entries: BTreeMap<JobKey, u64>,
    had_file: bool,
    dirty: bool,
}

impl FirstAdmitted {
    fn read(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => {
                let entries = serde_json::from_slice::<FirstAdmittedLedger>(&bytes)
                    .ok()
                    .map(|ledger| {
                        ledger
                            .entries
                            .into_iter()
                            .filter(|entry| !entry.job_id.is_empty())
                            .map(|entry| {
                                (
                                    JobKey {
                                        job_id: entry.job_id,
                                        job_started_ms: entry.job_started_ms,
                                    },
                                    entry.first_admitted_ms,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Self {
                    entries,
                    had_file: true,
                    dirty: false,
                }
            }
            Err(_) => Self::default(),
        }
    }

    fn get(&self, key: &JobKey) -> Option<u64> {
        self.entries.get(key).copied()
    }

    fn record_if_absent(&mut self, key: JobKey, now_ms: u64) {
        if let std::collections::btree_map::Entry::Vacant(slot) = self.entries.entry(key) {
            slot.insert(now_ms);
            self.dirty = true;
        }
    }

    fn prune(&mut self, live: &[Lease], waiters: &[Waiting]) {
        if self.entries.is_empty() {
            return;
        }
        let before = self.entries.len();
        self.entries.retain(|key, _| {
            live.iter().any(|lease| lease.matches_job(key))
                || waiters.iter().any(|waiter| waiter.matches_job(key))
        });
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    fn remove(&mut self, key: &JobKey) {
        if self.entries.remove(key).is_some() {
            self.dirty = true;
        }
    }

    fn save(&self, path: &Path) {
        if !self.dirty {
            return;
        }
        if self.entries.is_empty() {
            if self.had_file {
                let _ = std::fs::remove_file(path);
            }
            return;
        }
        let ledger = FirstAdmittedLedger {
            version: FIRST_ADMITTED_VERSION,
            entries: self
                .entries
                .iter()
                .map(|(key, &first_admitted_ms)| FirstAdmittedEntry {
                    job_id: key.job_id.clone(),
                    job_started_ms: key.job_started_ms,
                    first_admitted_ms,
                })
                .collect(),
        };
        if let Ok(mut contents) = serde_json::to_vec(&ledger) {
            contents.push(b'\n');
            if let Err(error) = crate::util::write_advisory(path, &contents) {
                debug!("first-admission state was not saved: {error:#}");
            }
        }
    }
}

/// The band a published priority is admitted in, the lower first: the pool's
/// one lane order. A spelling this version does not know, a newer version's,
/// goes with `low`, so no record fails the pass.
fn band(priority: &str) -> u8 {
    match SchedulerPriority::named(priority) {
        Some(SchedulerPriority::Interactive) => 0,
        Some(SchedulerPriority::Normal) => 1,
        Some(SchedulerPriority::Low) | None => 2,
    }
}

/// An `interactive` request that asked in a lower band because its job had
/// run past a bound: what its records and decision rows name. Spelled as
/// published priorities are, so any version reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Decayed {
    from: String,
    to: String,
    elapsed_ms: u64,
}

/// The band below `declared` a request asking at `asked_ms` is admitted in,
/// `None` when it keeps its declared one. Only `interactive` decays, and only
/// once its decay clock has started (`clock_start_ms`: the job's first
/// admission when keyed, or its job start when unkeyed); a grant is never
/// re-ranked, since nothing granted is preempted.
fn decayed(
    declared: SchedulerPriority,
    clock_start_ms: Option<u64>,
    asked_ms: u64,
) -> Option<Decayed> {
    if declared != SchedulerPriority::Interactive {
        return None;
    }
    let elapsed_ms = asked_ms.saturating_sub(clock_start_ms?);
    let to = if elapsed_ms < INTERACTIVE_FOR_MS {
        return None;
    } else if elapsed_ms < NORMAL_UNTIL_MS {
        SchedulerPriority::Normal
    } else {
        SchedulerPriority::Low
    };
    Some(Decayed {
        from: declared.as_str().into(),
        to: to.as_str().into(),
        elapsed_ms,
    })
}

/// One admission pass: the pool rule over every live queued request and the
/// caller's own (`POOL_RULE` of SmoothBricks' admission simulator, the
/// reference policy, over mbx's scopes and request shapes).
///
/// - **Order.** `interactive`, then `normal`, then `low` ([`band`]). Within a priority, requests that have
///   waited [`AGING_MS`] go first, oldest first, then by ticket; the rest go
///   shortest predicted run time first, a request with no prediction after
///   every predicted one, then by ticket. This is the order of the proven
///   model, SmoothBricks' `specs/cowshed/laws/admission.bend` (Spt), which
///   `scheduler_bend_tests` runs this pass against.
/// - **Grant.** Each request is judged against what the grants before it
///   leave of every scope it is charged in: the global pool, its memory
///   domain and its build. A rigid request starts when all of it fits; a
///   moldable one as soon as one core is free, on as many of its cores as are
///   free. Memory is charged whole either way: a process's predicted peak
///   does not shrink with its cores. A request that cannot start is passed by
///   the requests behind it that can, so no core idles while a request that
///   could start on it waits.
/// - **Hold.** An aged request that cannot start holds back the requests
///   behind it in each scope it is short of, which bounds its wait: every
///   request when it is short of the global pool, only those of its domain or
///   its build when it is short of only that ceiling.
/// - **Gather.** A moldable request that names a minimum ([`least_cores`])
///   and has not aged starts only once that many of its cores are free, then
///   on as many as are free; it holds its place meanwhile. While it waits, no
///   request of its party or of the `low` band that comes after it in this
///   order starts, nor one that asked after it unless it gathers too; other
///   requests pass it as before. Two gatherers so wait only in this order,
///   and none holds back one that holds it back. At the aging bound it starts
///   on what is free, as a request without one does.
///
/// A queued request is admitted as soon as any participant sees room for it,
/// not when its own process next wins the registrar. One from another memory
/// domain, whose pressure this process does not see, is left to its own
/// process, but still takes its turn: the room it could start on is left for
/// that process to claim. One from a version before this rule, which orders
/// by ticket and would wait for ours, is left to that version when this
/// process may not grant it.
fn admission_pass(
    live: Vec<Lease>,
    queue: &[Waiting],
    request: Waiting,
    handoff: Handoff,
    context: PassContext<'_>,
    trace: bool,
) -> Pass {
    // A record as its holder would judge itself: against its holder's budget.
    let judge = |record: &Waiting, handoff: Handoff| Waiting {
        global_capacity: Some(handoff.budget.cpu),
        cpu_cap: Some(handoff.budget.cpu),
        mem_cap: Some(handoff.budget.memory_bytes),
        handoff: Some(handoff),
        ..record.clone()
    };
    let request = judge(&request, handoff);
    let queue: Vec<Waiting> = queue
        .iter()
        .map(|record| {
            record
                .handoff
                .map_or_else(|| record.clone(), |handoff| judge(record, handoff))
        })
        .collect();
    // The caller's own published record, when it has one, is superseded by
    // its request.
    let mut waiting: Vec<bool> = queue
        .iter()
        .map(|record| record.ticket != request.ticket)
        .collect();
    let mut request_waiting = true;
    let record_of = |grantee: Grantee| match grantee {
        Grantee::Queued(index) => &queue[index],
        Grantee::Request => &request,
    };
    let since = |record: &Waiting| record.first_arrival_ms.unwrap_or(context.now_ms);
    let aged = |record: &Waiting| context.now_ms.saturating_sub(since(record)) >= AGING_MS;
    let gathers = |record: &Waiting| {
        (!aged(record))
            .then(|| least_cores(record, handoff.budget))
            .flatten()
    };
    let mut order: Vec<Grantee> = std::iter::once(Grantee::Request)
        .chain(
            (0..queue.len())
                .filter(|&index| waiting[index])
                .map(Grantee::Queued),
        )
        .collect();
    order.sort_unstable_by_key(|&grantee| {
        let record = record_of(grantee);
        let aged = aged(record);
        (
            band(&record.priority),
            !aged,
            if aged { since(record) } else { 0 },
            if aged {
                0
            } else {
                record.predicted_ms.unwrap_or(u64::MAX)
            },
            record.ticket,
        )
    });
    // The requests gathering toward a minimum, each with its place in the order.
    let gatherers: Vec<(usize, Grantee)> = order
        .iter()
        .enumerate()
        .filter(|&(_, &grantee)| gathers(record_of(grantee)).is_some())
        .map(|(place, &grantee)| (place, grantee))
        .collect();
    let mut live = live;
    // What this pass leaves to the requests it may not grant.
    let mut left: Vec<Lease> = Vec::new();
    // The scopes aged requests that could not start hold back.
    let mut held: Vec<Scope<'_>> = Vec::new();
    let mut grants = Vec::new();
    for (place, grantee) in order.into_iter().enumerate() {
        if context.single && !grants.is_empty() {
            break;
        }
        let record = record_of(grantee);
        if held.iter().any(|scope| scope.covers(record)) {
            continue;
        }
        // Asking later holds back only a request that does not gather itself:
        // two gatherers wait in order, so neither holds the other back.
        let gathers_too = gatherers.iter().any(|&(_, gatherer)| gatherer == grantee);
        let passes_a_gatherer = gatherers.iter().any(|&(at, gatherer)| {
            let still_waiting = match gatherer {
                Grantee::Queued(index) => waiting[index],
                Grantee::Request => request_waiting,
            };
            let gathering = record_of(gatherer);
            gatherer != grantee
                && still_waiting
                && (at < place || (!gathers_too && gathering.ticket < record.ticket))
                && (band(&record.priority) == band(SchedulerPriority::Low.as_str())
                    || gathering
                        .party()
                        .is_some_and(|party| record.party() == Some(party)))
        });
        if passes_a_gatherer {
            continue;
        }
        let grantable = grantee == Grantee::Request
            || (record.handoff.is_some() && record.domain == request.domain);
        if !grantable && record.shape.is_none() {
            continue;
        }
        // Only this domain's reading can judge an available-memory gate.
        // Another domain's process takes its request out of the queue while
        // its gate applies.
        let gated = grantable
            && record
                .handoff
                .and_then(|handoff| handoff.gate)
                .is_some_and(|gate| {
                    context.now_ms < gate.until_ms
                        && context
                            .available_memory
                            .is_some_and(|memory| memory.blocks(&live, gate.bytes))
                });
        if gated {
            continue;
        }
        let want = record.resources();
        let shape = record.shape.unwrap_or_default();
        let scopes = scopes(record, live.iter().chain(&left), handoff.budget);
        // One gathering toward a minimum starts only on at least that many.
        let least = gathers(record);
        let Some(charge) = grant(
            want,
            shape,
            scopes.clone().map(|(_, budget, used)| (budget, used)),
        )
        .filter(|charge| least.is_none_or(|least| charge.cpu >= least)) else {
            if aged(record) {
                held.extend(
                    scopes
                        .filter(|&(_, budget, used)| grant(want, shape, [(budget, used)]).is_none())
                        .map(|(scope, ..)| scope),
                );
            }
            continue;
        };
        if !grantable {
            left.push(granted_lease(record, charge));
            continue;
        }
        let mut older = queue
            .iter()
            .zip(&waiting)
            .filter_map(|(other, &waiting)| waiting.then_some(other))
            .chain(request_waiting.then_some(&request))
            .filter(|other| other.ticket < record.ticket)
            .peekable();
        let decision = if older.peek().is_none() {
            AdmissionDecision::Ordered
        } else {
            AdmissionDecision::Passing
        };
        let trace = trace.then(|| {
            let older: Vec<&Waiting> = older.collect();
            let mut trace = decisions::Trace::default();
            trace.initialize(&older, &live, record);
            trace.started_on(record, charge.cpu);
            trace
        });
        grants.push(PassGrant {
            grantee,
            decision,
            live_before: live.len(),
            trace,
        });
        live.push(granted_lease(record, charge));
        match grantee {
            Grantee::Queued(index) => waiting[index] = false,
            Grantee::Request => request_waiting = false,
        }
    }
    Pass {
        live,
        queue,
        request,
        grants,
    }
}

/// The scopes a request is charged in, with its budget in each and what the
/// leases use of it.
type Scopes<'r> = std::iter::Chain<
    std::array::IntoIter<(Scope<'r>, Resources, Resources), 2>,
    std::option::IntoIter<(Scope<'r>, Resources, Resources)>,
>;
/// A scope a request is charged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope<'a> {
    Global,
    Domain(&'a str),
    Build(&'a str),
}

impl Scope<'_> {
    /// Whether `record` is charged in this scope, and so held back with it.
    fn covers(&self, record: &Waiting) -> bool {
        match *self {
            Scope::Global => true,
            Scope::Domain(domain) => record.domain == domain,
            Scope::Build(build) => record
                .build
                .as_ref()
                .is_some_and(|(id, _)| id.as_str() == build),
        }
    }
}

/// Every scope `record` is charged in, with its budget there and what
/// `leases` use of it: the global pool; its memory domain, where a lease of
/// no domain counts in every domain; and its build's cores. `fallback` is the
/// global budget of a record from a version that names none.
fn scopes<'r, 'l>(
    record: &'r Waiting,
    leases: impl Iterator<Item = &'l Lease>,
    fallback: Resources,
) -> Scopes<'r> {
    let add = |sum: Resources, charge: Resources| Resources {
        cpu: sum.cpu.saturating_add(charge.cpu),
        memory_bytes: sum.memory_bytes.saturating_add(charge.memory_bytes),
    };
    let build = record
        .build
        .as_ref()
        .map(|(id, ceiling)| (id.as_str(), *ceiling));
    let (mut global, mut domain, mut build_cpu) = (Resources::default(), Resources::default(), 0);
    for lease in leases {
        let charge = lease.resources();
        global = add(global, charge);
        if lease.domain.as_deref().is_none_or(|id| id == record.domain) {
            domain = add(domain, charge);
        }
        if build.is_some_and(|(id, _)| lease.build_id.as_deref() == Some(id)) {
            build_cpu += charge.cpu;
        }
    }
    [
        (Scope::Global, record.global_budget(fallback), global),
        (
            Scope::Domain(&record.domain),
            record.domain_budget(),
            domain,
        ),
    ]
    .into_iter()
    .chain(build.map(|(id, ceiling)| {
        (
            Scope::Build(id),
            Resources {
                cpu: ceiling,
                memory_bytes: 0,
            },
            Resources {
                cpu: build_cpu,
                memory_bytes: 0,
            },
        )
    }))
}

/// What `want` starts on in scopes with these budgets and uses: all of it,
/// or for a moldable request as many of its cores as every scope has free,
/// at least one; `None` when it cannot start. Memory is charged whole, and a
/// zero memory budget is unbounded. An axis nobody in a scope holds takes any
/// request there, so an oversize request runs alone: a rigid one whole, a
/// moldable one on the scope's whole budget.
fn grant(
    want: Resources,
    shape: Shape,
    scopes: impl IntoIterator<Item = (Resources, Resources)>,
) -> Option<Resources> {
    let mut cpu = want.cpu;
    for (budget, used) in scopes {
        if budget.memory_bytes > 0
            && !fits(used.memory_bytes, want.memory_bytes, budget.memory_bytes)
        {
            return None;
        }
        let free = budget.cpu.saturating_sub(used.cpu);
        cpu = match shape {
            Shape::Rigid if used.cpu == 0 => cpu,
            Shape::Moldable if used.cpu == 0 => cpu.min(free.max(1)),
            Shape::Rigid | Shape::Moldable => cpu.min(free),
        };
    }
    let least = match shape {
        Shape::Rigid => want.cpu,
        Shape::Moldable => want.cpu.min(1),
    };
    (cpu >= least).then_some(Resources { cpu, ..want })
}

/// The cores a moldable `record` that names a minimum gathers before it
/// starts, while it has not aged: its `min`, cut to what it asks for and to
/// what each scope it is charged in holds, so it never waits for cores no
/// scope has. `None` when that is one core or none: it starts as soon as one
/// is free, as a request without a minimum does. `fallback` is the global
/// budget of a record that names none.
fn least_cores(record: &Waiting, fallback: Resources) -> Option<u64> {
    let min = record.min?;
    if record.shape != Some(Shape::Moldable) {
        return None;
    }
    let most = scopes(record, std::iter::empty(), fallback)
        .fold(record.resources().cpu, |cpu, (_, budget, _)| {
            cpu.min(budget.cpu.max(1))
        });
    Some(min.min(most)).filter(|&least| least > 1)
}

/// The lease a grant of `charge` to `record` holds: the one its record asks
/// for when the grant is whole. A narrower grant holds fewer cores, and the
/// legacy scalar older readers charge counts what it holds on either axis,
/// never more than the whole request's.
fn granted_lease(record: &Waiting, charge: Resources) -> Lease {
    let lease = Lease::from(record);
    if charge == record.resources() {
        return lease;
    }
    let memory_permits = match record.bytes_per_permit {
        0 => 0,
        unit => charge.memory_bytes.div_ceil(unit),
    };
    Lease {
        cpu: Some(charge.cpu),
        memory_bytes: Some(charge.memory_bytes),
        weight: record.weight.min(charge.cpu.max(memory_permits)),
        ..lease
    }
}

/// What one finished compilation leaves in its flight file: the prediction
/// that lets whoever comes next rebuild the action key and restore instead of
/// compiling.
#[derive(Debug, Serialize, Deserialize)]
struct FlightRecord {
    version: u8,
    adapter: String,
    invocation: String,
    payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt: Option<String>,
}

/// Exclusive occupancy of one invocation identity, machine-wide.
///
/// Concurrent builds duplicate work the permit pool can only pace: four CI
/// jobs compiling the same dependency graph run the same `rustc` invocation
/// four times, each burning a permit on a result the store is about to hold
/// anyway. A flight is a lock keyed by the invocation digest, taken just
/// before a real compilation starts. Whoever holds it compiles; anyone else
/// arriving at the same invocation blocks on the lock instead of the
/// compiler, then tries to restore the published result. Invocations can share
/// arguments while their input contents differ, so a restore can miss.
///
/// The handoff needs more than the lock, because a cold waiter has no way to
/// build the action key on its own: the key hashes inputs only the compiler's
/// dependency output names. So the holder leaves its input prediction in the
/// flight file when it publishes, and the waiter rehashes those inputs to
/// rebuild the key -- the same validation a manifest prediction gets, so a
/// stale or foreign record can only miss, never restore the wrong thing. The
/// file outlives the flight: a later build of the same invocation finds the
/// prediction even when its own manifest carries nothing, which is what turns
/// jobs that merely overlap -- rather than collide -- into hits.
///
/// Like the pool, this degrades to compiling: every failure returns `None`
/// and the compilation proceeds as if flights did not exist. A holder that
/// dies releases the lock with its process; a holder that publishes nothing
/// -- a failed or uncacheable compile -- wakes its waiters to a miss, and the
/// first of them compiles while holding the lock, giving later waiters a
/// chance to reuse its result. If the previous holder published a prediction
/// before releasing its lock but it does not restore, we release the lock before
/// compiling: different inputs must not serialize a queue of builds. Waiting
/// is bounded, and a timed-out build compiles without a flight. Predictions
/// are written atomically, including by compilers that released their lock.
pub(crate) struct Flight {
    lock: Option<fslock::LockFile>,
    path: PathBuf,
    adapter: &'static str,
    invocation: String,
    /// Whether another process held this invocation when we arrived.
    waited: bool,
    /// The prediction found under the lock, when it describes this invocation.
    inherited: Option<String>,
    published_while_waiting: bool,
    attempt: String,
    wait_duration: Duration,
}

impl Flight {
    /// Whether this process blocked behind another compiling the same thing.
    pub(crate) fn waited(&self) -> bool {
        self.waited
    }

    /// Whether the previous holder published the prediction found under the lock.
    pub(crate) fn published_while_waiting(&self) -> bool {
        self.published_while_waiting
    }

    /// Release occupancy while retaining the path for a later atomic `leave`.
    pub(crate) fn release(&mut self) {
        drop(self.lock.take());
    }

    /// Whether this flight gave up its lock after an unusable handoff.
    pub(crate) fn released(&self) -> bool {
        self.lock.is_none()
    }

    /// Finish the wrapper's restore attempt before returning or compiling.
    pub(crate) fn finish_restore(&mut self, hit: bool) {
        if !self.waited {
            return;
        }
        let outcome = if hit {
            "restore hit"
        } else if self.published_while_waiting() {
            self.release();
            "restore missed, flight released"
        } else {
            "restore missed, flight kept"
        };
        crate::session::report_shim_debug(&format!(
            "flight {}-{} waited {:.3}s: {outcome}",
            self.adapter,
            self.invocation,
            self.wait_duration.as_secs_f64()
        ));
    }

    /// The prediction the previous holder left, if any.
    pub(crate) fn inherited(&self) -> Option<&str> {
        self.inherited.as_deref()
    }

    /// Leave this compilation's prediction for whoever comes next.
    ///
    /// Written beside the lock file rather than into it, because the lock
    /// file's contents belong to the lock: releasing one truncates it. The
    /// write is atomic, so readers cannot see half a record even when a
    /// compiler has released its flight before publishing. It is not
    /// fsynced: a record lost to a crash costs the next build of this
    /// invocation a cold key, and a torn one fails to parse and is ignored.
    /// The disk round trip was paid once per compilation, on the shim's
    /// critical path, and build scripts that compile many C files at once
    /// queued behind each other on it.
    pub(crate) fn leave(&self, payload: &str) {
        if payload.len() > MAX_FLIGHT_PAYLOAD {
            return;
        }
        let record = FlightRecord {
            version: FLIGHT_VERSION,
            adapter: self.adapter.into(),
            invocation: self.invocation.clone(),
            payload: payload.into(),
            attempt: Some(self.attempt.clone()),
        };
        let written = serde_json::to_vec(&record)
            .map_err(eyre::Report::from)
            .and_then(|bytes| crate::util::write_advisory(&record_path(&self.path), &bytes));
        if let Err(error) = written {
            debug!("a flight prediction was not left behind: {error:#}");
        }
    }
}

/// Where the current holder's attempt identity lives, beside its lock.
fn attempt_path(lock_path: &Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".attempt");
    PathBuf::from(path)
}

/// Where one flight's prediction record lives, beside its lock.
fn record_path(lock_path: &Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".prediction");
    PathBuf::from(path)
}

/// How long a published flight is kept after its last use.
///
/// A flight's files get a fresh timestamp every time its invocation joins to
/// compile and every time it publishes, so age here means nobody has compiled
/// this identity for a week. Identities churn with every toolchain and
/// dependency bump, which is why the directory needs a sweep at all, and an
/// invocation is seldom compiled again after a week of silence.
const FLIGHT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a flight that never published a prediction is kept after its last
/// use.
///
/// Its holder was killed, failed or produced nothing cacheable, so its files
/// carry no input list for anyone. The hour covers a holder that released its
/// lock after an unusable handoff and is still compiling towards the
/// prediction it will leave.
const UNPUBLISHED_FLIGHT_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Drop flight files whose invocations nobody compiles any more.
///
/// Run from `mbx gc` beside the store's own collection: one listing of the
/// directory per collection, which joining a flight never pays. A flight goes
/// once none of its files has changed for [`FLIGHT_MAX_AGE`], or for
/// [`UNPUBLISHED_FLIGHT_MAX_AGE`] when it holds no prediction. Losing a record
/// costs at most one compilation that would have been a hit; a lock that
/// cannot be taken belongs to a live compilation and is left alone together
/// with its record. A paced collector removes these files at
/// [`FLIGHT_UNLINKS_PER_SECOND`](crate::store::unlink_pace::FLIGHT_UNLINKS_PER_SECOND).
///
/// A flight is judged from its lock's entry alone, and a flight in use by one
/// lookup of that lock: a shared cache holds a quarter of a million of these
/// files, nearly all of them in use. Nothing listed decides a removal; what
/// goes is what [`unused_flight`] reads once the lock is held.
pub(crate) fn prune_flights(cache_dir: &Path) {
    prune_flights_with(cache_dir, |_| {});
}

#[cfg(test)]
thread_local! {
    /// The flight files a sweep on this thread looked up.
    static FLIGHT_LOOKUPS: std::cell::RefCell<std::collections::BTreeSet<PathBuf>> =
        const { std::cell::RefCell::new(std::collections::BTreeSet::new()) };
}

/// How long ago a flight file last changed, `None` when it is not there. A
/// timestamp in the future reads as just now.
fn flight_file_age(path: &Path) -> Option<Duration> {
    #[cfg(test)]
    FLIGHT_LOOKUPS.with(|lookups| lookups.borrow_mut().insert(path.to_path_buf()));
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(|modified| modified.elapsed().unwrap_or_default())
}

/// The ages of a flight's lock, prediction and attempt, when none of them
/// has changed within the flight's limit; `None` for a flight still in use,
/// decided by the first file that says so. A lock changed within the shorter
/// limit keeps the flight under either.
fn unused_flight(lock: &Path, record: &Path, attempt: &Path) -> Option<[Option<Duration>; 3]> {
    let lock_age = flight_file_age(lock)?;
    if lock_age <= UNPUBLISHED_FLIGHT_MAX_AGE {
        return None;
    }
    let record_age = flight_file_age(record);
    let limit = if record_age.is_some() {
        FLIGHT_MAX_AGE
    } else {
        UNPUBLISHED_FLIGHT_MAX_AGE
    };
    let used = |age: Option<Duration>| age.is_some_and(|age| age <= limit);
    if used(Some(lock_age)) || used(record_age) {
        return None;
    }
    let attempt_age = flight_file_age(attempt);
    (!used(attempt_age)).then_some([Some(lock_age), record_age, attempt_age])
}

/// [`prune_flights`], telling `locked` each flight whose lock it took.
fn prune_flights_with(cache_dir: &Path, mut locked: impl FnMut(&Path)) {
    let dir = cache_dir.join(SCHEDULER_DIR).join(INFLIGHT_DIR);
    let unlink = |path: &Path| {
        use crate::store::unlink_pace::{FLIGHT_UNLINKS_PER_SECOND, remove_file_at};
        let _ = remove_file_at(path, FLIGHT_UNLINKS_PER_SECOND);
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "prediction" || extension == "attempt")
        {
            // Judged with its lock below while the lock exists; on its own it
            // is a leftover from an interrupted sweep.
            if flight_file_age(&path.with_extension("")).is_none()
                && flight_file_age(&path).is_some_and(|age| age > FLIGHT_MAX_AGE)
            {
                unlink(&path);
            }
            continue;
        }
        let record = record_path(&path);
        let attempt = attempt_path(&path);
        if unused_flight(&path, &record, &attempt).is_none() {
            continue;
        }
        let Ok(mut lock) = fslock::LockFile::open(&path) else {
            continue;
        };
        if !lock.try_lock().is_ok_and(|taken| taken) {
            continue;
        }
        locked(&path);
        // Read again now the lock is held. A compilation that released it
        // after an unusable handoff publishes without it, and one may have
        // joined, compiled and left since the ages above were read.
        let Some([_, record_age, attempt_age]) = unused_flight(&path, &record, &attempt) else {
            continue;
        };
        // A file that is not there takes no turn at the pace.
        if record_age.is_some() {
            unlink(&record);
        }
        if attempt_age.is_some() {
            unlink(&attempt);
        }
        // Closed before the removal, because Windows will not delete a
        // file that is still open anywhere.
        drop(lock);
        unlink(&path);
    }
}

/// Drop nextest history no test binary has updated for a month.
///
/// Every history file is written under the one [`TEST_HISTORY_LOCK`], which
/// is never removed, so a sweep holding it cannot race a writer: age is read
/// under the lock, and a file a test appended to a moment ago is no longer
/// stale by then. A lock somebody holds means tests are recording right now;
/// the sweep leaves everything for the next `mbx gc` rather than wait.
pub(crate) fn prune_test_history(cache_dir: &Path) {
    let scheduler = cache_dir.join(SCHEDULER_DIR);
    let Ok(entries) = std::fs::read_dir(scheduler.join(TEST_HISTORY_DIR)) else {
        return;
    };
    let Ok(mut lock) = fslock::LockFile::open(&scheduler.join(TEST_HISTORY_LOCK)) else {
        return;
    };
    if !lock.try_lock().is_ok_and(|taken| taken) {
        return;
    }
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let stale = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > TEST_HISTORY_MAX_AGE);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        // The file stays: it holds the prediction the next build of this
        // invocation restores from. Only the lock is released.
        drop(self.lock.take());
    }
}

/// Join the flight for one invocation, becoming its compiler.
///
/// Returns holding the lock. If another process was already compiling this
/// invocation, that means having waited for it to finish -- which is the
/// point: on waking, `inherited` usually restores and the compiler never
/// runs. `None` means flights could not be used or the wait reached its
/// limit; the compilation just runs.
pub(crate) fn flight(adapter: &'static str, invocation: &str, label: &str) -> Option<Flight> {
    let pool = pool()?;
    match flight_at_inner(
        &pool.dir,
        adapter,
        invocation,
        label,
        FlightWait::default(),
        || {},
        crate::session::report_shim_warning,
    ) {
        Ok(flight) => Some(flight),
        Err(error) => {
            debug!("compiling outside a flight: {error:#}");
            None
        }
    }
}

/// First delay between checks of another build's flight lock.
const FLIGHT_POLL_INITIAL: Duration = Duration::from_millis(2);
const FLIGHT_POLL_MAX: Duration = Duration::from_millis(100);
const FLIGHT_WAIT_MIN: Duration = Duration::from_secs(10 * 60);

struct FlightWait {
    notice: Duration,
    limit: Option<Duration>,
}

impl Default for FlightWait {
    fn default() -> Self {
        Self {
            notice: SLOW_WAIT_NOTICE,
            limit: None,
        }
    }
}

fn flight_wait_limit(record: Option<&[u8]>) -> Duration {
    record
        .and_then(|bytes| serde_json::from_slice::<FlightRecord>(bytes).ok())
        .and_then(|record| serde_json::from_str::<serde_json::Value>(&record.payload).ok())
        .and_then(|payload| {
            payload
                .get("compiler_duration_ns")
                .and_then(|value| value.as_u64())
        })
        .map(|ns| {
            Duration::from_nanos(ns)
                .saturating_mul(4)
                .max(FLIGHT_WAIT_MIN)
        })
        .unwrap_or(FLIGHT_WAIT_MIN)
}

#[cfg(test)]
fn flight_at(pool_dir: &Path, adapter: &'static str, invocation: &str) -> Result<Flight> {
    flight_at_inner(
        pool_dir,
        adapter,
        invocation,
        invocation,
        FlightWait::default(),
        || {},
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn flight_at_inner(
    pool_dir: &Path,
    adapter: &'static str,
    invocation: &str,
    label: &str,
    policy: FlightWait,
    on_wait: impl FnOnce(),
    mut warning: impl FnMut(&str),
) -> Result<Flight> {
    let _phase = crate::phase_timing::phase("flight_wait");
    let dir = pool_dir.join(INFLIGHT_DIR);
    std::fs::create_dir_all(&dir)
        .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
    let path = dir.join(format!("{adapter}-{invocation}"));
    let mut lock = fslock::LockFile::open(&path)?;
    let waited = !lock.try_lock()?;
    let started = Instant::now();
    if waited {
        let previous = std::fs::read(record_path(&path)).ok();
        let limit = policy
            .limit
            .unwrap_or_else(|| flight_wait_limit(previous.as_deref()));
        crate::session::report_shim_debug(&format!("waiting for flight {adapter}-{invocation}"));
        on_wait();
        let mut delay = FLIGHT_POLL_INITIAL;
        let mut notified = false;
        loop {
            let elapsed = started.elapsed();
            if elapsed >= limit {
                warning(&format!(
                    "stopped waiting after {:.1} minutes for another build compiling {label} with the same arguments; this build is compiling it itself",
                    elapsed.as_secs_f64() / 60.0
                ));
                crate::session::report_shim_debug(&format!(
                    "flight {adapter}-{invocation} waited {:.3}s: wait limit reached, compiling without a flight",
                    elapsed.as_secs_f64()
                ));
                eyre::bail!("flight {adapter}-{invocation} wait limit reached");
            }
            if !notified && elapsed >= policy.notice {
                warning(&format!(
                    "waited 1 minute for another build compiling {label} with the same arguments; this build will reuse its result if it matches, or compile when it finishes"
                ));
                notified = true;
            }
            if lock.try_lock()? {
                break;
            }
            std::thread::sleep(
                jittered(delay)
                    .min(FLIGHT_POLL_MAX)
                    .min(limit.saturating_sub(started.elapsed())),
            );
            delay = (delay * 2).min(FLIGHT_POLL_MAX);
        }
    }
    // Both reads happen under the lock. A holder may publish before we even
    // arrive, or spend time storing artifacts after publishing its prediction.
    let previous_attempt = std::fs::read_to_string(attempt_path(&path)).ok();
    let record = std::fs::read(record_path(&path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<FlightRecord>(&bytes).ok())
        .filter(|record| {
            record.version == FLIGHT_VERSION
                && record.adapter == adapter
                && record.invocation == invocation
        });
    let published_while_waiting = waited
        && previous_attempt.as_ref().is_some_and(|attempt| {
            record.as_ref().and_then(|record| record.attempt.as_ref()) == Some(attempt)
        });
    let inherited = record.map(|record| record.payload);
    // Establish this attempt before returning to either compiler wrapper.
    // A failed write abandons coordination instead of compiling with a stale id.
    // A process killed before this write has not begun its compilation; the
    // last established attempt remains the one whose publication we inspected.
    let attempt = crate::util::random_string(32);
    crate::util::write_advisory(&attempt_path(&path), attempt.as_bytes())?;
    Ok(Flight {
        lock: Some(lock),
        path,
        adapter,
        invocation: invocation.to_string(),
        waited,
        inherited,
        published_while_waiting,
        attempt,
        wait_duration: started.elapsed(),
    })
}

/// Peak compiler RSS by crate name, machine-wide.
///
/// Read the way the savings tally is: anything unreadable is an empty ledger,
/// because refusing to schedule over a corrupt file would help nobody.
#[derive(Debug, Serialize, Deserialize)]
struct MemoryLedger {
    version: u8,
    crates: BTreeMap<String, u64>,
    /// Recent link measurements, newest last, whatever crate they came from.
    link_peaks: Vec<u64>,
    /// Average cores each test binary kept busy, by demand name.
    #[serde(default)]
    cpus: BTreeMap<String, u64>,
    /// Recent link measurements by code-generation profile, newest last.
    #[serde(default)]
    profile_link_peaks: BTreeMap<String, Vec<u64>>,
    /// Successful non-link samples, capped at the trust threshold. Peaks stay
    /// in `crates` so old shims preserve them, but dropping counts is safe.
    #[serde(default)]
    compile_samples: BTreeMap<String, u8>,
    /// Recent successful unwrapped peaks (plus doubled OOM peaks), newest last.
    #[serde(default)]
    memory_windows: BTreeMap<String, Vec<u64>>,
    /// Log-ratio scores. The distinct field ignores old standardized scores.
    #[serde(default, rename = "memory_log_ratios")]
    memory_residuals: BTreeMap<String, Vec<f64>>,
    /// Independent causal calibration for previously unsampled compile modes.
    #[serde(default)]
    sibling_residuals: Vec<f64>,
    /// Between-mode spread, recomputed from the surviving windows on read.
    #[serde(default = "memory::default_sibling_spread")]
    sibling_spread: f64,
    /// Derived once per read, never persisted alongside the raw observations.
    #[serde(skip)]
    pooled_spreads: BTreeMap<String, f64>,
    /// Recent successful run times in milliseconds, newest last, by kind and
    /// then class: what orders a request among the requests of its priority
    /// that have not aged.
    #[serde(default)]
    run_ms: BTreeMap<String, BTreeMap<String, Vec<u64>>>,
}

impl Default for MemoryLedger {
    fn default() -> Self {
        Self {
            version: 0,
            crates: BTreeMap::new(),
            link_peaks: Vec::new(),
            cpus: BTreeMap::new(),
            profile_link_peaks: BTreeMap::new(),
            compile_samples: BTreeMap::new(),
            memory_windows: BTreeMap::new(),
            memory_residuals: BTreeMap::new(),
            sibling_residuals: Vec::new(),
            sibling_spread: memory::default_sibling_spread(),
            pooled_spreads: BTreeMap::new(),
            run_ms: BTreeMap::new(),
        }
    }
}

/// Run times kept per class, newest last.
const MAX_RUN_SAMPLES: usize = 8;

/// What a run's history is kept under. An unseen class of a kind is
/// predicted by the median of that kind's classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunKind {
    Compile,
    Link,
    Test,
    Reservation,
}

impl RunKind {
    fn as_str(self) -> &'static str {
        match self {
            RunKind::Compile => "compile",
            RunKind::Link => "link",
            RunKind::Test => "test",
            RunKind::Reservation => "reservation",
        }
    }
}

impl MemoryLedger {
    /// The run time a request of `class` is predicted to take: the median of
    /// its class's recent runs, else the median of its kind's class medians,
    /// else none.
    fn predicted_run_ms(&self, kind: RunKind, class: Option<&str>) -> Option<u64> {
        let classes = self.run_ms.get(kind.as_str())?;
        class
            .and_then(|class| classes.get(class))
            .and_then(|window| median(window.iter().copied()))
            .or_else(|| median(classes.values().filter_map(|w| median(w.iter().copied()))))
    }

    /// Add one successful run of `class`. A kind keeps at most
    /// [`MAX_LEDGER_ENTRIES`] classes; the shortest other class goes first.
    fn record_run(&mut self, kind: RunKind, class: &str, run_ms: u64) {
        let classes = self.run_ms.entry(kind.as_str().into()).or_default();
        let window = classes.entry(class.into()).or_default();
        window.push(run_ms);
        window.drain(..window.len().saturating_sub(MAX_RUN_SAMPLES));
        while classes.len() > MAX_LEDGER_ENTRIES {
            let shortest = classes
                .iter()
                .filter(|(other, _)| other.as_str() != class)
                .min_by_key(|(_, window)| median(window.iter().copied()))
                .map(|(other, _)| other.clone())
                .expect("an overfull kind has another class");
            classes.remove(&shortest);
        }
    }
}

/// The median of `values`, the mean of the middle two of an even count.
fn median(values: impl Iterator<Item = u64>) -> Option<u64> {
    let mut values: Vec<u64> = values.collect();
    values.sort_unstable();
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        n if n % 2 == 1 => Some(values[middle]),
        _ => Some(values[middle - 1].midpoint(values[middle])),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TestMeasurement {
    peak: Option<u64>,
    cores: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryHeader {
    count: u64,
    maximum: TestMeasurement,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryLookup {
    test: Option<TestMeasurement>,
    header: TestHistoryHeader,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryRecord {
    hash: u64,
    measurement: TestMeasurement,
}

/// The machine-wide permit pool one process draws from.
pub(crate) struct Pool {
    pub(crate) dir: PathBuf,
    /// Where leases and waiters live when this pool is a slice of another,
    /// such as the cores a nextest run reserved. History, ledgers and logs
    /// stay in `dir`.
    scope: Option<PathBuf>,
    capacity: u64,
    domain_capacity: u64,
    /// The original combined CPU/memory ceiling, written for old readers.
    legacy_domain_capacity: u64,
    memory_capacity: u64,
    domain_memory_capacity: u64,
    /// A per-Cargo-build ceiling, separate from the machine-wide capacity.
    build: Option<(String, u64)>,
    /// Whether a permit from this pool lets its compiler's children skip
    /// admission (`MBX_SCHED_PERMIT_HELD`). Only the process-wide pool does.
    export_permit_marker: bool,
    /// Original memory share, retained for fallback guesses and old readers.
    /// Zero disables memory predictions and the available-memory gate.
    bytes_per_permit: u64,
    events: bool,
    priority: SchedulerPriority,
    /// Identity of the job this pool's compilations run for, paired with
    /// `job_started_ms` so an `interactive` job's asks decay from its first
    /// admitted ask.
    job_id: Option<String>,
    /// When the job this pool's compilations run for started: paired with
    /// `job_id` to key the first-admission clock, or used directly when
    /// `job_id` is absent.
    job_started_ms: Option<u64>,
    /// Probe for currently available memory, injectable for tests.
    available_memory: fn() -> Option<crate::util::Available>,
    pressure: bool,
    pressure_probe: fn() -> crate::pressure::Reading,
    /// The memory domain `pressure_probe` reads, injectable for tests. Pools
    /// in different containers share leases but not pressure state.
    pressure_domain: &'static str,
    /// The memory cgroups this process sits in, recorded in its leases so
    /// that a waiter can tell which compilations hold the memory it is short
    /// of. Injectable for tests.
    memory_cgroups: &'static [String],
    cgroups_written: std::sync::LazyLock<crate::util::Stamp>,
    /// Whether a lease's cgroups sit inside a short cgroup, injectable for
    /// tests.
    cgroup_contains: CgroupContains,
    clock: fn() -> u64,
    /// Source of the counter in lease names, injectable for tests.
    lease_nonce: fn() -> u64,
    /// The party its requests publish (`Waiting::party`).
    party: Option<String>,
    /// Timed recheck interval override, injectable for tests.
    #[cfg(test)]
    recheck: Option<Duration>,
}

/// The pool this process schedules against, or `None` when scheduling is off.
///
/// Resolved once: from the session's environment when one is running, and from
/// configuration for a persistent wrapper that has no session. Resolution
/// failures turn scheduling off rather than failing the compilation.
pub(crate) fn pool() -> Option<&'static Pool> {
    static POOL: OnceLock<Option<Pool>> = OnceLock::new();
    POOL.get_or_init(resolve_pool).as_ref()
}

/// Construct the pool used by `mbx reserve`.
///
/// Reservations are explicit user requests, unlike compiler shims where a
/// broken scheduler must fail open. Keep their priority separate from the
/// configured default: an unattended external job may go after normal builds
/// without changing the priority of every later Cargo command.
pub(crate) fn reservation_pool(config: &Config, priority: SchedulerPriority) -> Option<Pool> {
    let scheduler = &config.scheduler;
    scheduler.enabled.then(|| {
        let permits = scheduler.permits();
        let mut pool = Pool::new(
            config.cache_dir.join(SCHEDULER_DIR),
            permits,
            bytes_per_permit(scheduler.memory_bytes, permits),
            priority,
        );
        pool.set_local_budget(
            scheduler.memory_bytes.unwrap_or(0),
            scheduler.memory_is_default,
            local_cpus(scheduler.reserve_cpus),
            crate::util::memory_total_bytes(),
        );
        pool.events = config.events;
        pool.pressure = scheduler.pressure;
        // An `mbx reserve` run inside an mbx Cargo build belongs to that
        // build: the build's own compiles carry the same id.
        pool.party = std::env::var(SCHED_BUILD_ID_ENV)
            .ok()
            .filter(|id| !id.is_empty());
        // A reserved command runs where it is started; supervision moves
        // only compilers.
        pool
    })
}

fn resolve_pool() -> Option<Pool> {
    match std::env::var_os(SCHED_DIR_ENV) {
        Some(dir) if dir.is_empty() => None,
        Some(dir) => {
            let capacity = env_number(SCHED_SLOTS_ENV).unwrap_or_else(default_capacity);
            let mut pool = Pool::new(
                PathBuf::from(dir),
                capacity,
                env_number(SCHED_SLOT_BYTES_ENV).unwrap_or(0),
                std::env::var(SCHED_PRIORITY_ENV)
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_default(),
            );
            pool.job_id = std::env::var(SCHED_JOB_ID_ENV)
                .ok()
                .filter(|value| !value.is_empty());
            pool.job_started_ms = env_number(SCHED_JOB_STARTED_ENV);
            pool.events = env_number(SCHED_EVENTS_ENV) != Some(0);
            // The session exports the CPU count before and after the reserve.
            let reserve =
                env_number(SCHED_CPUS_ENV).map_or(0, |cpus| cpus.saturating_sub(capacity));
            pool.set_local_budget(
                env_number(SCHED_MEMORY_BYTES_ENV)
                    .unwrap_or_else(|| capacity.saturating_mul(pool.bytes_per_permit)),
                env_number(SCHED_MEMORY_DEFAULT_ENV) == Some(1),
                local_cpus(reserve),
                crate::util::memory_total_bytes(),
            );
            pool.pressure = env_number(SCHED_PRESSURE_ENV) == Some(1);
            pool.export_permit_marker = true;
            pool.build = std::env::var(SCHED_BUILD_ID_ENV)
                .ok()
                .filter(|id| !id.is_empty())
                .map(|id| {
                    let slots = env_number(SCHED_BUILD_SLOTS_ENV)
                        .unwrap_or(capacity)
                        .clamp(1, capacity.max(1));
                    (id, slots)
                });
            Some(pool)
        }
        None => match Config::load() {
            Ok(config) => Pool::from_config(&config),
            Err(error) => {
                debug!("compile scheduling is off; configuration did not load: {error:#}");
                None
            }
        },
    }
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

fn default_capacity() -> u64 {
    std::thread::available_parallelism().map_or(1, |cpus| cpus.get() as u64)
}

/// The CPUs this process's own builds may use: its CPU limit, less the
/// reserve. The reserve also comes off the shared pool, so a bare host or a
/// single container keeps the budget it had before the pool was sized from
/// the machine.
fn local_cpus(reserve: u64) -> u64 {
    default_capacity().saturating_sub(reserve).max(1)
}

/// The environment a session hands its shims so they schedule consistently.
///
/// An explicit empty directory means "off", stated rather than omitted for the
/// reason `VERIFY_ENV` always is: an absent key would leave a shim resolving
/// configuration on its own, which is the standalone path, not a disabled one.
/// The environment for a Cargo build whose own jobserver may be narrower.
pub(crate) fn session_environment_with_jobs(
    config: &Config,
    cargo_jobs: Option<u64>,
) -> Vec<(String, String)> {
    let scheduler = &config.scheduler;
    if !scheduler.enabled || covered_by_enclosing_reservation() {
        return vec![(SCHED_DIR_ENV.into(), String::new())];
    }
    let permits = scheduler.permits();
    let local_permits = permits.min(local_cpus(scheduler.reserve_cpus));
    let build_permits = cargo_jobs.map_or(local_permits, |jobs| local_permits.min(jobs.max(1)));
    vec![
        (
            SCHED_DIR_ENV.into(),
            config
                .cache_dir
                .join(SCHEDULER_DIR)
                .to_string_lossy()
                .into_owned(),
        ),
        (SCHED_EVENTS_ENV.into(), u8::from(config.events).to_string()),
        (SCHED_SLOTS_ENV.into(), permits.to_string()),
        (SCHED_CPUS_ENV.into(), scheduler.cpus.to_string()),
        (
            SCHED_MEMORY_BYTES_ENV.into(),
            scheduler.memory_bytes.unwrap_or(0).to_string(),
        ),
        (
            SCHED_MEMORY_DEFAULT_ENV.into(),
            u8::from(scheduler.memory_is_default).to_string(),
        ),
        (
            SCHED_PRESSURE_ENV.into(),
            u8::from(scheduler.pressure).to_string(),
        ),
        (
            SCHED_SLOT_BYTES_ENV.into(),
            bytes_per_permit(
                Some(domain_memory_ceiling(
                    scheduler.memory_bytes.unwrap_or(0),
                    scheduler.memory_is_default,
                    crate::util::memory_total_bytes(),
                )),
                local_permits,
            )
            .to_string(),
        ),
        (
            SCHED_PRIORITY_ENV.into(),
            scheduler.priority.as_str().into(),
        ),
        (
            SCHED_JOB_ID_ENV.into(),
            scheduler.job_id.clone().unwrap_or_default(),
        ),
        (
            SCHED_JOB_STARTED_ENV.into(),
            scheduler
                .job_started_ms
                .map_or_else(String::new, |ms| ms.to_string()),
        ),
        (
            SCHED_SUSPEND_ENV.into(),
            u8::from(suspends(scheduler)).to_string(),
        ),
        (
            "MBX_SCHED_CGROUP_ROOT".into(),
            scheduler
                .cgroup_root
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
        ),
        (SCHED_BUILD_ID_ENV.into(), crate::util::random_string(12)),
        (SCHED_BUILD_SLOTS_ENV.into(), build_permits.to_string()),
    ]
}

/// Whether compiler supervision is on; see `supervision::prepare`.
fn suspends(scheduler: &crate::config::SchedulerSettings) -> bool {
    scheduler.suspend && scheduler.pressure && scheduler.memory_bytes.is_some()
}

fn bytes_per_permit(memory_bytes: Option<u64>, cpus: u64) -> u64 {
    memory_bytes.map_or(0, |memory| memory / cpus.max(1))
}

/// Record what the compiler that just ran cost, for the next admission.
///
/// Crates that fit inside one permit are not worth remembering -- except
/// links that succeeded, whose measurement is what retires the static floor
/// they are otherwise charged. A compiler killed by SIGKILL -- the Linux OOM
/// killer's signature -- is recorded *heavier* than it measured, so the retry
/// runs with more room instead of repeating the crash.
pub(crate) fn record_compiler_memory(demand: &Demand, status: &ExitStatus) {
    let Some(pool) = pool() else {
        return;
    };
    pool.note_compilation(demand, status);
}

/// Record what a finished test binary or nextest test cost, for its next
/// admission: its peak memory, and the average cores it kept busy when
/// `cores` says it ran long enough and completely enough to tell.
pub(crate) fn record_test_run(demand: &Demand, status: &ExitStatus, cores: Option<u64>) {
    let Some(pool) = pool() else {
        return;
    };
    let Some(identity) = &demand.per_test else {
        pool.note_compilation(demand, status);
        if let Some(cores) = cores
            && let Err(error) = pool.record_cpu(&demand.name, cores)
        {
            debug!("test CPU use was not recorded: {error:#}");
        }
        return;
    };
    let measured = child_peak_rss_bytes();
    pool.observe(demand, status, measured);
    // A successful test is a true reading of what it costs, so it is recorded
    // whatever it measured, the way a successful link is: that is what lets a
    // light test retire the unmeasured default. A failure can only show that
    // a test is heavy.
    let peak = measured.and_then(|measured| {
        ledger_peak(
            measured,
            oom_killed(status),
            true,
            status.success(),
            pool.bytes_per_permit,
        )
    });
    if let Err(error) = pool.record_test_measurement(identity, peak, cores) {
        debug!("test measurements were not recorded: {error:#}");
    }
}

/// Cores kept busy on average: CPU time over the wall time it took, to the
/// nearest whole core and never less than one. The nearest rather than the
/// next, because a suite that averaged just over one core is a one-core suite
/// with a helper thread, not a two-core one.
pub(crate) fn average_cores(cpu: Duration, wall: Duration) -> u64 {
    if wall.is_zero() {
        return 1;
    }
    (cpu.as_secs_f64() / wall.as_secs_f64()).round().max(1.0) as u64
}

// Explicit shared-pool budgets describe the host. Keep the process's own
// CPU/cgroup budget as a second ceiling across every build in its domain.
// A memory budget that fits in local memory is a local budget: it applies as
// configured, so only a larger one is held to 85% of the local memory.
fn local_memory_ceiling(budget: u64, local: Option<u64>) -> u64 {
    local.map_or(budget, |bytes| {
        if budget > bytes {
            bytes / 100 * 85
        } else {
            budget
        }
    })
}

// Preserve fe73826's combined scalar calculation, including permit rounding
// and its one-permit minimum. Old readers cannot see the independent ceilings.
fn legacy_local_ceiling(
    capacity: u64,
    bytes_per_permit: u64,
    cpus: u64,
    memory: Option<u64>,
) -> u64 {
    let memory = if bytes_per_permit == 0 {
        capacity
    } else {
        memory.map_or(capacity, |bytes| {
            // The budget admission enforces. Permit rounding puts it fewer
            // than `capacity` bytes below the configured value.
            let budget = capacity.saturating_mul(bytes_per_permit);
            if budget > bytes {
                (bytes / 100 * 85) / bytes_per_permit
            } else {
                capacity
            }
        })
    };
    capacity.min(cpus).min(memory).max(1)
}

/// The memory ceiling for builds in this process's domain. The machine default
/// describes the whole host, so it always leaves a cgroup 15% of its limit,
/// as the default did when it was measured inside the container.
fn domain_memory_ceiling(budget: u64, is_default: bool, local: Option<u64>) -> u64 {
    if is_default {
        local.map_or(budget, |bytes| budget.min(bytes / 100 * 85))
    } else {
        local_memory_ceiling(budget, local)
    }
}

/// Pure local ceilings, independently applied to each physical axis.
fn local_ceiling(cpu: u64, memory: u64, local_cpus: u64, local_memory: Option<u64>) -> Resources {
    Resources {
        cpu: cpu.min(local_cpus).max(1),
        memory_bytes: local_memory_ceiling(memory, local_memory),
    }
}

impl Pool {
    // `memory` and `self.capacity` are the shared pool's budgets. The domain
    // gets the process's own CPUs (already less the reserve) and memory limit.
    fn set_local_budget(
        &mut self,
        memory: u64,
        memory_is_default: bool,
        local_cpus: u64,
        local_memory: Option<u64>,
    ) {
        self.memory_capacity = memory;
        let domain = Resources {
            cpu: local_ceiling(self.capacity, memory, local_cpus, local_memory).cpu,
            memory_bytes: domain_memory_ceiling(memory, memory_is_default, local_memory),
        };
        self.domain_capacity = domain.cpu;
        self.domain_memory_capacity = domain.memory_bytes;
        self.bytes_per_permit = bytes_per_permit(Some(domain.memory_bytes), domain.cpu);
        self.legacy_domain_capacity =
            legacy_local_ceiling(domain.cpu, self.bytes_per_permit, local_cpus, local_memory);
    }

    /// The configured global budget.
    fn budget(&self) -> Resources {
        Resources {
            cpu: self.capacity,
            memory_bytes: self.memory_capacity,
        }
    }

    fn new(
        dir: PathBuf,
        capacity: u64,
        bytes_per_permit: u64,
        priority: SchedulerPriority,
    ) -> Self {
        let local_cpus = default_capacity();
        let local_memory = crate::util::memory_total_bytes();
        Self {
            dir,
            scope: None,
            capacity: capacity.max(1),
            domain_capacity: local_ceiling(capacity, 0, local_cpus, None).cpu,
            legacy_domain_capacity: legacy_local_ceiling(
                capacity,
                bytes_per_permit,
                local_cpus,
                local_memory,
            ),
            memory_capacity: capacity.saturating_mul(bytes_per_permit),
            domain_memory_capacity: local_memory_ceiling(
                capacity.saturating_mul(bytes_per_permit),
                local_memory,
            ),
            build: None,
            export_permit_marker: false,
            bytes_per_permit,
            events: true,
            priority,
            job_id: None,
            job_started_ms: None,
            available_memory: crate::util::memory_available,
            pressure: true,
            pressure_probe: crate::pressure::probe,
            pressure_domain: crate::pressure::domain(),
            memory_cgroups: memory_cgroups(),
            cgroups_written: std::sync::LazyLock::new(crate::util::Stamp::now),
            cgroup_contains,
            clock: crate::pressure::now_ms,
            lease_nonce: next_lease_nonce,
            party: None,
            #[cfg(test)]
            recheck: None,
        }
    }

    /// Who holds this pool's capacity, the most cores first, with every lease
    /// of one name counted together.
    pub(crate) fn holders(&self) -> Result<Vec<Holder>> {
        let mut registrar = fslock::LockFile::open(&self.scope_dir().join(POOL_LOCK))?;
        registrar.lock()?;
        let live = scan_leases(&self.scope_dir().join(LEASES_DIR))?;
        drop(registrar);
        let mut holders: Vec<Holder> = Vec::new();
        for lease in live {
            let cpu = lease.resources().cpu;
            match holders.iter_mut().find(|holder| holder.name == lease.name) {
                Some(holder) => {
                    holder.cpu = holder.cpu.saturating_add(cpu);
                    holder.leases += 1;
                }
                None => holders.push(Holder {
                    name: lease.name,
                    cpu,
                    leases: 1,
                }),
            }
        }
        holders.sort_by(|a, b| b.cpu.cmp(&a.cpu).then_with(|| a.name.cmp(&b.name)));
        Ok(holders)
    }

    /// Rewrite the lease this process was last granted to say its compiler
    /// now sits in `cgroup`, after compiler supervision moved it there, or,
    /// with `None` once that compiler is done, back where it was granted:
    /// one permit can cover a retried compiler that runs unsupervised.
    ///
    /// A lease is written at admission, before supervision decides whether
    /// the compiler moves, so it first names this process's own cgroups. A
    /// moved compiler's memory is charged under `scheduler.cgroup_root`
    /// instead, and a gate short of that memory has to find it there. Only
    /// compiler wrappers are supervised, and each launches the compiler its
    /// last grant admitted. Rewritten under the registrar lock, so no
    /// admission reads a lease half-written; a lease that cannot be rewritten
    /// keeps its old place. Only Linux supervision moves compilers.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn relocate_lease(&self, cgroup: Option<&str>) {
        let Some(path) = LAST_GRANT
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&self.dir)
            .cloned()
        else {
            return;
        };
        let Ok(mut registrar) = fslock::LockFile::open(&self.dir.join(POOL_LOCK)) else {
            return;
        };
        if registrar.lock().is_err() {
            return;
        }
        let Some(mut lease) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Lease>(&bytes).ok())
        else {
            return;
        };
        lease.cgroups = match cgroup {
            Some(cgroup) => Some(vec![cgroup.into()]),
            None => (!self.memory_cgroups.is_empty()).then(|| self.memory_cgroups.to_vec()),
        };
        lease.written = Some(crate::util::Stamp::now());
        if let Ok(record) = serde_json::to_vec(&lease) {
            // Truncating and rewriting keeps the holder's lock on the file.
            let _ = std::fs::write(&path, record);
        }
    }

    /// This pool with every request it publishes belonging to `party`.
    pub(crate) fn with_party(mut self, party: String) -> Self {
        self.party = Some(party);
        self
    }

    /// A pool of `capacity` cores under `dir` that reads none of the host's
    /// cores, memory or pressure, so a test's admissions depend only on the
    /// leases and requests it makes.
    #[cfg(test)]
    pub(crate) fn isolated(
        dir: &Path,
        capacity: u64,
        bytes_per_permit: u64,
        priority: SchedulerPriority,
    ) -> Self {
        let mut pool = Self::new(dir.to_path_buf(), capacity, bytes_per_permit, priority);
        pool.domain_capacity = capacity;
        pool.legacy_domain_capacity = capacity;
        pool.domain_memory_capacity = capacity.saturating_mul(bytes_per_permit);
        pool.available_memory = || None;
        pool.pressure = false;
        pool
    }

    fn from_config(config: &Config) -> Option<Self> {
        let scheduler = &config.scheduler;
        let permits = scheduler.permits();
        scheduler.enabled.then(|| {
            let mut pool = Self::new(
                config.cache_dir.join(SCHEDULER_DIR),
                permits,
                bytes_per_permit(scheduler.memory_bytes, permits),
                scheduler.priority,
            );
            pool.set_local_budget(
                scheduler.memory_bytes.unwrap_or(0),
                scheduler.memory_is_default,
                local_cpus(scheduler.reserve_cpus),
                crate::util::memory_total_bytes(),
            );
            pool.events = config.events;
            pool.pressure = scheduler.pressure;
            pool.job_id = scheduler.job_id.clone();
            pool.job_started_ms = scheduler.job_started_ms;
            pool
        })
    }

    fn new_wait(&self) -> wait::Wait {
        #[cfg(test)]
        if let Some(recheck) = self.recheck {
            return wait::Wait::with_recheck(self.scope_dir(), recheck);
        }
        wait::Wait::new(self.scope_dir())
    }

    /// Wait for capacity to run one real compilation.
    ///
    /// `None` means the pool could not be used and the compilation should run
    /// unscheduled; it never means the compilation should not run.
    pub(crate) fn admit(&self, demand: &Demand) -> Option<Permit> {
        let held = std::env::var(SCHED_PERMIT_HELD_ENV).ok();
        let mut permit = self.admit_unless_held(demand, held.as_deref())?;
        if self.export_permit_marker {
            permit.held_for_build = self.build.as_ref().map(|(build, _)| build.clone());
        }
        Some(permit)
    }

    /// `held` is the build an enclosing compiler says it holds a permit for.
    fn admit_unless_held(&self, demand: &Demand, held: Option<&str>) -> Option<Permit> {
        if let Some((build, _)) = &self.build
            && held == Some(build.as_str())
        {
            debug!(
                "an enclosing compiler already holds this build's permit; not asking for another ({})",
                demand.name
            );
            return None;
        }
        let _phase = crate::phase_timing::phase("permit_wait");
        demand.observation.set(None);
        let started = Instant::now();
        let mut ledger_cache: Option<LedgerCache> = None;
        // Its class's prediction orders it among the requests that have not
        // aged; read once, with the history its plan reads.
        let (kind, class) = demand.run_class();
        let predicted_ms = ledger_cache
            .get_or_insert_with(LedgerCache::default)
            .read(&self.ledger_path())
            .predicted_run_ms(kind, Some(&class));
        let now_ms = (self.clock)();
        let mut state = AdmissionState {
            predicted_ms,
            ..AdmissionState::new(now_ms, Shape::Rigid).with_job(
                self.priority,
                self.job_id.as_deref(),
                self.job_started_ms,
                now_ms,
            )
        };
        let mut wake: Option<wait::Wait> = None;
        let mut complained = false;
        loop {
            // Reuse the plan until history reloads; its calibration features
            // remain paired with the cached charge.
            let Plan {
                resources,
                weight,
                predicted,
                source,
            } = self.admission_plan(demand, &mut ledger_cache);
            // Features are refreshed with the plan and retained on admission.
            // The gate stops applying at its deadline so a machine that stays
            // short of memory delays this compilation rather than starving it.
            let gate = predicted.filter(|_| started.elapsed() < GATE_DEADLINE);
            match self.try_admit_state(resources, weight, gate, &mut state, Some(demand)) {
                Ok(Some(mut permit)) => {
                    // A pass grants the record this request last published,
                    // which a reloaded plan may since have changed.
                    let (resources, weight) = state.claimed.take().unwrap_or((resources, weight));
                    demand.observation.set(Some(accuracy::Admission {
                        weight,
                        resources,
                        predicted,
                        source,
                        wait_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                        started: Instant::now(),
                    }));
                    // A supervisor that handed down a grant descriptor learns
                    // that this process now holds capacity.
                    permit.announce();
                    return Some(permit);
                }
                Ok(None) => {}
                Err(error) => {
                    debug!("compiling without a machine-wide permit: {error:#}");
                    return None;
                }
            }
            // A pool that is genuinely full is a pool doing its job, so this
            // waits rather than giving up. Said once, because the alternative
            // is a build that looks hung with nothing to explain it: the
            // permits are held by compilers that are really running.
            if !complained && started.elapsed() >= SLOW_WAIT_NOTICE {
                complained = true;
                if self.pressure && self.bytes_per_permit > 0 {
                    debug!(
                        "compiler admission may be waiting for memory pressure to recover ({})",
                        demand.name
                    );
                }
                debug!(
                    "waiting for {} cores and {} memory bytes ({})",
                    resources.cpu, resources.memory_bytes, demand.name
                );
            }
            if let Some(wake) = &mut wake {
                state.periodic = wake.pause();
            } else {
                // Register before the next scan, so a release between the
                // refused attempt and registration cannot be lost.
                wake = Some(self.new_wait());
            }
        }
    }

    /// The permits a reservation of `cpus` and `memory_bytes` holds, once its
    /// `min`, when it names one, is a core count it may ask for.
    pub(crate) fn reservation_weight(
        &self,
        cpus: Option<u64>,
        memory_bytes: Option<u64>,
        min: Option<u64>,
    ) -> Result<u64> {
        if let Some(min) = min {
            let Some(cpus) = cpus else {
                eyre::bail!("min {min} needs cpus: a minimum counts cores")
            };
            if min == 0 {
                eyre::bail!("min 0 is no minimum: a reservation starts on at least one core")
            }
            if min > cpus {
                eyre::bail!("min {min} is more than the {cpus} cpus it asks for")
            }
        }
        let cpu_weight = cpus.unwrap_or(0);
        let memory_weight = match memory_bytes {
            Some(_) if self.bytes_per_permit == 0 => {
                eyre::bail!("--memory needs scheduler.memory to be configured")
            }
            Some(memory) => memory.div_ceil(self.bytes_per_permit),
            None => 0,
        };
        let weight = cpu_weight.max(memory_weight);
        if weight == 0 {
            eyre::bail!("reserve needs --cpus, --memory, or both")
        }
        Ok(weight)
    }

    /// The cores, and memory when it is scheduled, to reserve for a nextest
    /// run that starts `threads` tests at once from `binary`. Each test is
    /// sized by the busiest recorded test of the binary, or one core and two
    /// memory shares when nothing is recorded, as an unmeasured test is
    /// charged. Cap both axes at this process's local budget, so a container
    /// cannot reserve host resources that its tests cannot use.
    pub(crate) fn nextest_run_reservation(&self, binary: &str, threads: u64) -> (u64, Option<u64>) {
        let path = test_history_path(&self.dir.join(TEST_HISTORY_DIR), binary);
        let history = lookup_test_history(&path, binary, "");
        let recorded = (history.header.count > 0).then_some(history.header.maximum);
        let threads = threads.max(1);
        let cores = recorded
            .and_then(|measurement| measurement.cores)
            .unwrap_or(1)
            .max(1);
        let cpus = threads
            .saturating_mul(cores)
            .min(self.capacity)
            .min(self.domain_capacity)
            .max(1);
        let memory = (self.bytes_per_permit > 0).then(|| {
            let shares = recorded
                .and_then(|measurement| measurement.peak)
                .map_or(2, |peak| peak.div_ceil(self.bytes_per_permit).max(1));
            let ceiling = if self.memory_capacity > 0 {
                self.memory_capacity
            } else {
                self.capacity.saturating_mul(self.bytes_per_permit)
            }
            .min(self.domain_memory_capacity);
            threads
                .saturating_mul(shares)
                .saturating_mul(self.bytes_per_permit)
                .min(ceiling)
        });
        (cpus, memory)
    }

    /// A pool drawn from this process's own reservation of `cpus` cores and
    /// `memory` bytes, whose leases live under `scope` and so never count
    /// against the machine.
    pub(crate) fn within_reservation(
        &self,
        scope: PathBuf,
        cpus: u64,
        memory: Option<u64>,
    ) -> Pool {
        let cpus = cpus.min(self.domain_capacity).max(1);
        let memory = memory.map(|bytes| bytes.min(self.domain_memory_capacity));
        let permits = match memory {
            Some(memory) if self.bytes_per_permit > 0 => {
                cpus.max(memory.div_ceil(self.bytes_per_permit))
            }
            _ => cpus,
        };
        let mut pool = Pool::new(
            self.dir.clone(),
            permits,
            self.bytes_per_permit,
            self.priority,
        );
        pool.scope = Some(scope);
        pool.domain_capacity = cpus.min(pool.capacity);
        pool.memory_capacity = memory.unwrap_or(0);
        pool.domain_memory_capacity = pool.memory_capacity;
        pool.events = self.events;
        pool.pressure = false;
        pool
    }

    fn scope_dir(&self) -> &Path {
        self.scope.as_deref().unwrap_or(&self.dir)
    }

    /// The cores this pool is charging its holders for, plus what its
    /// waiters ask for. A nextest run's reservation is such a pool, and this
    /// is how much of the reservation its tests are using or want.
    ///
    /// Like an admission scan, this reclaims what dead holders and waiters
    /// left and records the waits they abandoned.
    pub(crate) fn demand(&self) -> Result<u64> {
        let scope = self.scope_dir();
        // Made by the first admission; until then nothing holds or waits.
        if !scope.is_dir() {
            return Ok(0);
        }
        let mut events = Vec::new();
        let mut scan = || -> Result<u64> {
            let mut registrar = fslock::LockFile::open(&scope.join(POOL_LOCK))?;
            registrar.lock()?;
            let leases = scope.join(LEASES_DIR);
            let held = if leases.is_dir() {
                scope_used(scan_leases(&leases)?.iter()).cpu
            } else {
                0
            };
            let waiters = scope.join(WAITERS_DIR);
            let waiting = if waiters.is_dir() {
                scan_waiters_logged(&waiters, Some(self), &mut events)?
                    .iter()
                    .map(|(_, waiter)| waiter.resources().cpu)
                    .fold(0, u64::saturating_add)
            } else {
                0
            };
            Ok(held.saturating_add(waiting))
        };
        let demand = scan();
        // Written once the registrar lock is released, as admission does, and
        // even when the scan failed: a wait it reclaimed is gone from disk.
        self.write_decisions(events);
        demand
    }

    /// Wait for and hold capacity for work mbx does not launch itself, or
    /// `None` once `withdrawn` is set while the request still waits.
    ///
    /// Unlike compiler admission this propagates scheduler errors: silently
    /// running an explicitly reserved command without its reservation would
    /// defeat the command's purpose.
    ///
    /// The request leaves the queue at its next admission attempt after the
    /// withdrawal, at most one recheck interval later. `mbx reserve` waits on
    /// behalf of its command and never withdraws; a reservation served over a
    /// connection (`mbx reservations`) is withdrawn by its client's release or
    /// disconnect.
    pub(crate) fn reserve(
        &self,
        cpus: Option<u64>,
        memory_bytes: Option<u64>,
        min: Option<u64>,
        name: Option<&str>,
        job: Job<'_>,
        withdrawn: &AtomicBool,
    ) -> Result<Option<Permit>> {
        let weight = self.reservation_weight(cpus, memory_bytes, min)?;

        let started = Instant::now();
        // A named reservation's records carry its class, as a compile's carry
        // its crate.
        let demand = name.map(|name| Demand::new(name, false));
        let now_ms = (self.clock)();
        let mut state = AdmissionState {
            predicted_ms: self.predicted_run_ms(RunKind::Reservation, name),
            min,
            ..AdmissionState::new(now_ms, Shape::Moldable).with_job(
                self.priority,
                job.id,
                job.started_ms,
                now_ms,
            )
        };
        let mut wake: Option<wait::Wait> = None;
        loop {
            if withdrawn.load(Ordering::Acquire) {
                return Ok(None);
            }
            // Like compiler admission, a persistently low available-memory
            // reading must not turn an advisory gate into permanent starvation.
            let gate = memory_bytes.filter(|_| started.elapsed() < GATE_DEADLINE);
            if let Some(permit) = self.try_admit_state(
                Resources {
                    cpu: cpus.unwrap_or(0),
                    memory_bytes: memory_bytes.unwrap_or(0),
                },
                weight,
                gate,
                &mut state,
                demand.as_ref(),
            )? {
                return Ok(Some(permit));
            }
            if let Some(wake) = &mut wake {
                state.periodic = wake.pause();
            } else {
                wake = Some(self.new_wait());
            }
        }
    }

    /// The permits this demand costs, and its predicted memory when known.
    #[cfg(test)]
    fn plan(&self, demand: &Demand) -> (u64, Option<u64>) {
        let (weight, predicted, _) = self.prediction(demand);
        (weight, predicted)
    }

    #[cfg(test)]
    fn prediction(&self, demand: &Demand) -> (u64, Option<u64>, &'static str) {
        let plan = self.demand_vector(demand);
        (plan.weight, plan.predicted, plan.source)
    }

    #[cfg(test)]
    fn demand_vector(&self, demand: &Demand) -> Plan {
        self.admission_plan(demand, &mut None)
    }

    fn admission_plan(&self, demand: &Demand, cache: &mut Option<LedgerCache>) -> Plan {
        // Nextest uses separate per-test history. CPU-only compilers have no
        // ledger prediction, while test binaries may still need learned cores.
        if demand.per_test.is_some() || (self.bytes_per_permit == 0 && !demand.learns_cpu) {
            return self.demand_vector_with_ledger(demand, &MemoryLedger::default());
        }
        cache
            .get_or_insert_with(LedgerCache::default)
            .prediction(&self.ledger_path(), |ledger| {
                self.demand_vector_with_ledger(demand, ledger)
            })
    }

    fn demand_vector_with_ledger(&self, demand: &Demand, ledger: &MemoryLedger) -> Plan {
        if let Some(identity) = &demand.per_test {
            let path = test_history_path(&self.dir.join(TEST_HISTORY_DIR), &identity.binary);
            let history = lookup_test_history(&path, &identity.binary, &identity.test);
            if history.header.count > 0 {
                refresh_test_history(&path);
            }
            identity.known.set(Some(history.test.unwrap_or_default()));
            let measurement = history
                .test
                .or_else(|| (history.header.count > 0).then_some(history.header.maximum));
            let cores = measurement
                .and_then(|measurement| measurement.cores)
                .unwrap_or(1)
                .max(1);
            if self.bytes_per_permit == 0 {
                return Plan {
                    resources: Resources {
                        cpu: cores,
                        memory_bytes: 0,
                    },
                    weight: cores.min(self.domain_capacity),
                    predicted: None,
                    source: "unmeasured",
                };
            }
            let known_peak = measurement.and_then(|measurement| measurement.peak);
            let predicted = known_peak
                .unwrap_or_else(|| UNMEASURED_TEST_WEIGHT.saturating_mul(self.bytes_per_permit));
            let weight = predicted
                .div_ceil(self.bytes_per_permit)
                .max(cores)
                .clamp(1, self.domain_capacity);
            return Plan {
                resources: Resources {
                    cpu: cores,
                    memory_bytes: if known_peak.is_some() {
                        predicted
                    } else {
                        predicted.max(weight.saturating_mul(self.bytes_per_permit))
                    },
                },
                weight,
                predicted: Some(predicted),
                source: if known_peak.is_some() {
                    "test-history"
                } else {
                    "unmeasured"
                },
            };
        }
        // What a test binary was measured using beats what it said or what
        // its harness would default to: libtest starts a thread per CPU
        // whether or not the tests keep them busy.
        let learned = demand
            .learns_cpu
            .then(|| ledger.cpus.get(&demand.name).copied())
            .flatten();
        let cold_threads = self.domain_capacity.div_ceil(2);
        let requested_threads = demand.threads.unwrap_or(cold_threads);
        let threads = learned
            .unwrap_or_else(|| {
                if demand.learns_cpu {
                    requested_threads.min(cold_threads)
                } else {
                    requested_threads
                }
            })
            .max(1);
        let link_floor = demand.links.then_some(LINK_WEIGHT);
        if self.bytes_per_permit == 0 {
            return Plan {
                resources: Resources {
                    cpu: link_floor.unwrap_or(1).max(threads),
                    memory_bytes: 0,
                },
                weight: link_floor
                    .unwrap_or(1)
                    .max(threads)
                    .min(self.domain_capacity),
                predicted: None,
                source: "unmeasured",
            };
        }
        let key = ledger_key(&demand.name, demand.links);
        let (predicted, source) = if let Some(mode) = &demand.compile_mode {
            demand.memory_features.set(Some(
                memory::estimate(ledger, mode, "compile")
                    .map_or(memory::Features::COLD, |e| e.features),
            ));
            // One permit is what an unmeasured compile is charged.
            let prediction =
                memory::compile_prediction(ledger, &demand.name, mode, self.bytes_per_permit);
            demand.sibling_features.set(if prediction.1 == "sibling" {
                memory::sibling_estimate(ledger, &demand.name, self.bytes_per_permit)
                    .map(|e| e.features)
            } else {
                None
            });
            prediction
        } else if demand.learns_cpu {
            let peak = ledger.crates.get(&key).copied();
            (
                peak,
                if peak.is_some() {
                    "test-history"
                } else {
                    "unmeasured"
                },
            )
        } else if demand.links {
            let estimate = memory::estimate(ledger, &key, "link");
            demand.memory_features.set(Some(
                estimate.map_or(memory::Features::COLD, |e| e.features),
            ));
            memory::link_prediction(
                ledger,
                &key,
                demand.profile.as_deref(),
                LINK_WEIGHT.saturating_mul(self.bytes_per_permit),
            )
        } else {
            // cc:<filename> aliases different libraries' same-named sources.
            // All non-mode/non-link keys retain the never-lowered legacy rule.
            (ledger.crates.get(&key).copied(), "legacy")
        };
        // Project the current prediction into the legacy scalar weight.
        // Admission uses independent resources without this capacity clamp.
        // Old readers retain today's oversize under-charge across different
        // capacities; new readers use exact `cpu` and `memory_bytes` fields.
        let weight = predicted
            .map_or(1, |bytes| bytes.div_ceil(self.bytes_per_permit))
            .max(threads)
            .clamp(1, self.domain_capacity);
        let memory_bytes = if demand.learns_cpu {
            // A suite's working set belongs to the binary, not each harness
            // thread. Its own peak replaces this one-share cold estimate.
            predicted.unwrap_or(self.bytes_per_permit)
        } else if predicted.is_none() || matches!(source, "unmeasured" | "default" | "link-floor") {
            predicted
                .unwrap_or(0)
                .max(weight.saturating_mul(self.bytes_per_permit))
        } else {
            predicted.unwrap_or(0)
        };
        Plan {
            resources: Resources {
                cpu: threads,
                memory_bytes,
            },
            weight,
            predicted,
            source,
        }
    }

    /// One admission attempt under the registrar lock.
    #[cfg(test)]
    fn try_admit(&self, weight: u64, predicted: Option<u64>) -> Result<Option<Permit>> {
        self.try_admit_queued(weight, predicted, &mut None)
    }

    #[cfg(test)]
    fn try_admit_queued(
        &self,
        weight: u64,
        predicted: Option<u64>,
        queued: &mut Option<QueueEntry>,
    ) -> Result<Option<Permit>> {
        self.try_admit_named(
            record_resources(None, None, weight, self.bytes_per_permit),
            weight,
            predicted,
            queued,
            None,
        )
    }

    #[cfg(test)]
    fn try_admit_named(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        queued: &mut Option<QueueEntry>,
        demand: Option<&Demand>,
    ) -> Result<Option<Permit>> {
        // A queued request keeps its age and decay across attempts, as its record says.
        let existing = queued
            .as_ref()
            .and_then(|entry| serde_json::from_slice::<Waiting>(&entry.serialized_record).ok());
        let first_arrival_ms = existing
            .as_ref()
            .and_then(|record| record.first_arrival_ms)
            .unwrap_or_else(|| (self.clock)());
        let mut state = if let Some(record) = existing {
            AdmissionState {
                queued: queued.take(),
                job: record.job_key(),
                decay: DecayState::Decided(record.decayed),
                ..AdmissionState::new(first_arrival_ms, Shape::Rigid)
            }
        } else {
            AdmissionState {
                queued: queued.take(),
                ..AdmissionState::new(first_arrival_ms, Shape::Rigid).with_job(
                    self.priority,
                    self.job_id.as_deref(),
                    self.job_started_ms,
                    first_arrival_ms,
                )
            }
        };
        let result = self.try_admit_state(resources, weight, predicted, &mut state, demand);
        *queued = state.queued;
        result
    }

    fn try_admit_state(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        state: &mut AdmissionState,
        demand: Option<&Demand>,
    ) -> Result<Option<Permit>> {
        let mut events = Vec::new();
        let result = self.try_admit_inner(resources, weight, predicted, state, demand, &mut events);
        #[cfg(any(target_os = "linux", test))]
        if let Ok(Some(permit)) = &result {
            LAST_GRANT
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(self.dir.clone(), permit.path.clone());
        }
        // The registrar guard belongs to try_admit_inner and has been dropped,
        // including on errors. No log encoding, append or rotation holds it.
        if result.is_err() {
            self.dequeue(&mut state.queued, "error", &mut events);
        }
        self.write_decisions(events);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn try_admit_inner(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        state: &mut AdmissionState,
        demand: Option<&Demand>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<Option<Permit>> {
        let leases = self.scope_dir().join(LEASES_DIR);
        if let Some(permit) = claim(state, &leases) {
            return Ok(Some(permit));
        }
        if state.periodic && state.queued.is_some() && self.queue_served(RECHECK_FRESHNESS) {
            return Ok(None);
        }
        std::fs::create_dir_all(&leases)
            .wrap_err_with(|| format!("failed to create {}", leases.display()))?;
        let registrar_path = self.scope_dir().join(POOL_LOCK);
        let mut registrar = fslock::LockFile::open(&registrar_path)?;
        // A queued request is granted by whichever process runs the next pass.
        // Blocked on the registrar behind those passes, it could not notice its
        // own grant and would hold capacity without using it. It waits for the
        // lock only when no pass ran lately, as when every holder is a version
        // that admits only itself.
        if state.queued.is_some()
            && stamp_is_fresh(&self.scope_dir().join(SERVED_STAMP), SERVED_FRESHNESS)
        {
            if !registrar.try_lock()? {
                return Ok(None);
            }
        } else {
            registrar.lock()?;
        }
        if let Some(permit) = claim(state, &leases) {
            return Ok(Some(permit));
        }
        // Only one periodic participant needs to scan the whole queue. Check
        // again under the registrar after racing another timeout's pass.
        if state.periodic && state.queued.is_some() && self.queue_served(RECHECK_FRESHNESS) {
            return Ok(None);
        }
        let live = scan_leases(&leases)?;
        let now = (self.clock)();
        let first_arrival_ms = state.first_arrival_ms;
        let shape = state.shape;
        let predicted_ms = state.predicted_ms;
        let min = state.min;
        // Broken sensing disables only this advisory gate, never CPU scheduling.
        let pressure_state = (self.pressure && self.bytes_per_permit > 0)
            .then(|| crate::pressure::domain_state(&self.dir, self.pressure_domain));
        let mut pressure = pressure_state
            .as_ref()
            .and_then(|path| crate::pressure::sample(path, now, self.pressure_probe).ok());
        let resuming = self.pressure
            && self.bytes_per_permit > 0
            && crate::supervision::resumes_pending(&self.dir, now);
        if resuming && !live.is_empty() {
            self.resolve_gated_decay(state, &live, now);
            let decayed = state.decayed().cloned();
            let job = state.job.clone();
            self.gated(state, "resumes-pending", events, || {
                self.waiting_record(
                    resources,
                    weight,
                    demand,
                    first_arrival_ms,
                    shape,
                    predicted_ms,
                    decayed.as_ref(),
                    job.as_ref(),
                    min,
                    u64::MAX,
                )
            });
            return Ok(None);
        }
        if let Some(pressure) = &pressure
            && pressure.valid
            && (pressure.pressured
                || (pressure.recovered_ms.is_some()
                    && pressure.last_admission_ms.is_some_and(|last| {
                        now.saturating_sub(last) < crate::pressure::INTERVAL_MS
                    })))
            && holds_short_memory(
                &self.dir,
                &live,
                pressure.short_scopes().as_deref(),
                self.cgroup_contains,
            )
        {
            self.resolve_gated_decay(state, &live, now);
            let decayed = state.decayed().cloned();
            let job = state.job.clone();
            self.gated(state, "pressure", events, || {
                self.waiting_record(
                    resources,
                    weight,
                    demand,
                    first_arrival_ms,
                    shape,
                    predicted_ms,
                    decayed.as_ref(),
                    job.as_ref(),
                    min,
                    u64::MAX,
                )
            });
            return Ok(None);
        }
        let available_memory = (self.available_memory)();
        let memory_gate = available_memory.as_ref().map(|available| MemoryGate {
            available,
            dir: &self.dir,
            contains: self.cgroup_contains,
        });
        // The permit arithmetic bounds what history predicted; this bounds it
        // against the machine as it is right now, catching pressure the
        // ledger cannot see -- unmeasured crates already running, or memory
        // that was never the build's to spend.
        //
        // Only while another compilation holds the memory that is short,
        // though. Without one, no compilation's finishing would return it,
        // so deferring would stall the one thing that could proceed and wait
        // out the deadline to reach the same answer.
        if let Some(needed) = predicted
            && memory_gate.is_some_and(|gate| gate.blocks(&live, needed))
        {
            self.resolve_gated_decay(state, &live, now);
            let decayed = state.decayed().cloned();
            let job = state.job.clone();
            self.gated(state, "available-memory", events, || {
                self.waiting_record(
                    resources,
                    weight,
                    demand,
                    first_arrival_ms,
                    shape,
                    predicted_ms,
                    decayed.as_ref(),
                    job.as_ref(),
                    min,
                    u64::MAX,
                )
            });
            return Ok(None);
        }
        let waiters = self.scope_dir().join(WAITERS_DIR);
        std::fs::create_dir_all(&waiters)?;
        let (paths, records): (Vec<_>, Vec<_>) = scan_waiters_logged(&waiters, Some(self), events)?
            .into_iter()
            .unzip();
        let first_admitted_path = self.first_admitted_path();
        let mut first_admitted = FirstAdmitted::read(&first_admitted_path);
        first_admitted.prune(&live, &records);
        if matches!(state.decay, DecayState::Pending) {
            let clock_start = state.job.as_ref().and_then(|key| first_admitted.get(key));
            state.decay = DecayState::Decided(decayed(self.priority, clock_start, now));
        }
        let decayed = state.decayed().cloned();
        let job = state.job.clone();
        let ticket = state.queued.as_ref().map_or(u64::MAX, |entry| entry.ticket);
        let pass = admission_pass(
            live,
            &records,
            self.waiting_record(
                resources,
                weight,
                demand,
                first_arrival_ms,
                shape,
                predicted_ms,
                decayed.as_ref(),
                job.as_ref(),
                min,
                ticket,
            ),
            Handoff {
                budget: self.budget(),
                gate: predicted.map(|bytes| Gate {
                    bytes,
                    until_ms: state.gate_until_ms,
                }),
            },
            PassContext {
                now_ms: now,
                available_memory: memory_gate,
                // Each admission spaces out the next: recovery admits one at a
                // time, and once anything runs, pressure or work waiting to
                // resume gates the rest.
                single: resuming
                    || pressure.as_ref().is_some_and(|pressure| {
                        pressure.valid && (pressure.pressured || pressure.recovered_ms.is_some())
                    }),
            },
            self.events,
        );
        self.mark_served();
        let mut permit = None;
        let mut granted = false;
        for grant in pass.grants {
            let live = &pass.live[..grant.live_before];
            let lease = &pass.live[grant.live_before];
            let (record, granted_by) = match grant.grantee {
                Grantee::Request => {
                    let mut locked = self.lock_record(&leases, &serde_json::to_vec(lease)?)?;
                    locked.granted_cpu = lease.cpu;
                    permit = Some(locked);
                    (&pass.request, None)
                }
                Grantee::Queued(index) => match hand_off(&paths[index], &leases, lease) {
                    Ok(true) => (&pass.queue[index], Some(std::process::id())),
                    Ok(false) => continue,
                    Err(error) => {
                        debug!("a queued request was left to admit itself: {error:#}");
                        continue;
                    }
                },
            };
            granted = true;
            if let Some(key) = record.job_key() {
                first_admitted.record_if_absent(key, now);
            }
            if let Some(trace) = grant.trace {
                self.admitted_event(record, live, grant.decision, trace, granted_by, events);
            }
        }
        first_admitted.save(&first_admitted_path);
        if granted && let Some((path, sample)) = pressure_state.as_ref().zip(pressure.as_mut()) {
            sample.last_admission_ms = Some(now);
            let _ = crate::pressure::save(path, sample);
        }
        if let Some(permit) = permit {
            state.queued = None;
            state.last_gate = None;
            return Ok(Some(permit));
        }
        let request = pass.request;
        if let Some(entry) = &state.queued {
            let serialized_record = serde_json::to_vec(&request)?;
            if entry.serialized_record != serialized_record {
                let guard = self.lock_record(&waiters, &serialized_record)?;
                state.queued = Some(QueueEntry {
                    ticket,
                    _guard: guard,
                    serialized_record,
                    resources,
                    weight,
                    record: self.events.then(|| request.clone()),
                });
            }
        } else {
            let ticket = records
                .iter()
                .map(|entry| entry.ticket)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("scheduler queue exhausted"))?;
            let record = Waiting { ticket, ..request };
            let serialized_record = serde_json::to_vec(&record)?;
            state.queued = Some(QueueEntry {
                ticket,
                _guard: self.lock_record(&waiters, &serialized_record)?,
                serialized_record,
                resources,
                weight,
                record: self.events.then(|| record.clone()),
            });
            self.decision_event("enqueued", &record, None, events);
            state.last_gate = None;
        }
        Ok(None)
    }

    fn first_admitted_path(&self) -> PathBuf {
        self.dir.join(FIRST_ADMITTED_FILE)
    }

    /// Resolve a keyed interactive ask's decay before returning on a gated path.
    fn resolve_gated_decay(&self, state: &mut AdmissionState, live: &[Lease], now_ms: u64) {
        if !matches!(state.decay, DecayState::Pending) {
            return;
        }
        let Some(key) = &state.job else {
            state.decay = DecayState::Decided(None);
            return;
        };
        let path = self.first_admitted_path();
        let mut first_admitted = FirstAdmitted::read(&path);
        let clock_start = first_admitted.get(key).and_then(|admitted_ms| {
            let alive = live.iter().any(|lease| lease.matches_job(key))
                || live_waiter_matches_job(&self.dir.join(WAITERS_DIR), key);
            if alive {
                Some(admitted_ms)
            } else {
                first_admitted.remove(key);
                first_admitted.save(&path);
                None
            }
        });
        state.decay = DecayState::Decided(decayed(self.priority, clock_start, now_ms));
    }

    #[allow(clippy::too_many_arguments)]
    fn waiting_record(
        &self,
        resources: Resources,
        weight: u64,
        demand: Option<&Demand>,
        first_arrival_ms: u64,
        shape: Shape,
        predicted_ms: Option<u64>,
        decayed: Option<&Decayed>,
        job: Option<&JobKey>,
        min: Option<u64>,
        ticket: u64,
    ) -> Waiting {
        Waiting {
            first_arrival_ms: Some(first_arrival_ms),
            pid: Some(std::process::id()),
            name: demand.map(|d| d.name.clone()),
            mode_key: demand.map(|d| {
                d.compile_mode
                    .clone()
                    .unwrap_or_else(|| ledger_key(&d.name, d.links))
            }),
            ticket,
            weight,
            priority: decayed
                .map_or(self.priority.as_str(), |decayed| decayed.to.as_str())
                .into(),
            domain: self.pressure_domain.into(),
            cgroups: (!self.memory_cgroups.is_empty()).then_some(self.memory_cgroups.into()),
            written: (!self.memory_cgroups.is_empty()).then(|| *self.cgroups_written),
            domain_capacity: self.legacy_domain_capacity,
            domain_cpu_cap: Some(self.domain_capacity),
            global_capacity: Some(self.capacity),
            cpu_cap: Some(self.capacity),
            mem_cap: Some(self.memory_capacity),
            domain_memory_cap: Some(self.domain_memory_capacity),
            cpu: Some(resources.cpu),
            memory_bytes: Some(resources.memory_bytes),
            bytes_per_permit: self.bytes_per_permit,
            build: self.build.clone(),
            handoff: None,
            shape: Some(shape),
            predicted_ms,
            decayed: decayed.cloned(),
            min,
            party: self.party.clone(),
            job_id: job.map(|key| key.job_id.clone()),
            job_started_ms: job.map(|key| key.job_started_ms),
        }
    }

    /// Create and exclusively lock an empty lease or queue file before writing
    /// its record. The registrar serializes publishers; locking before valid
    /// bytes appear also keeps a read-only observer from taking the file's
    /// lock between publication and ownership.
    ///
    /// The name has to be unique against processes this one cannot see. A pid
    /// is only unique within its namespace, and two containers sharing a cache
    /// directory have separate ones -- pid 7 in each is two different
    /// processes. A name collision there would be silent and wrong in both
    /// directions: writing the lease would truncate a live holder's record,
    /// and this compilation would then run unscheduled. So the name carries a
    /// token drawn once per process, and the file is created exclusively so
    /// that a collision is an error to retry rather than an overwrite.
    fn lock_record(&self, leases: &Path, record: &[u8]) -> Result<Permit> {
        let mut last = None;
        for _ in 0..LEASE_NAME_ATTEMPTS {
            let path = leases.join(format!(
                "{}-{}-{}",
                std::process::id(),
                process_token(),
                (self.lease_nonce)()
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let mut lock = fslock::LockFile::open(&path)?;
                    if !lock.try_lock()? {
                        eyre::bail!("a freshly created lease was already locked");
                    }
                    std::io::Write::write_all(&mut file, record)
                        .wrap_err_with(|| format!("failed to write {}", path.display()))?;
                    #[cfg(test)]
                    tests::record_after_write(&path);
                    drop(file);
                    return Ok(Permit {
                        lock: Some(lock),
                        path,
                        held_for_build: None,
                        announced: false,
                        granted_cpu: None,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    last = Some(error);
                }
                Err(error) => {
                    return Err(error)
                        .wrap_err_with(|| format!("failed to create {}", path.display()));
                }
            }
        }
        Err(last.expect("a name is only retried after a collision"))
            .wrap_err("failed to name a lease that was not already taken")
    }

    /// Only a pass in this pressure domain can grant this queued request.
    fn queue_served(&self, freshness: Duration) -> bool {
        use std::io::Read as _;
        let served = || -> std::io::Result<bool> {
            let mut file = File::open(self.scope_dir().join(SERVED_STAMP))?;
            if !file
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age < freshness)
            {
                return Ok(false);
            }
            // Compare without allocating, including domains longer than one
            // buffer. An older mbx writes an empty stamp: it does not prove
            // this domain was served, so it cannot suppress a recovery scan.
            let mut domain = self.pressure_domain.as_bytes();
            let mut buffer = [0_u8; 128];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    return Ok(domain.is_empty());
                }
                let Some(rest) = domain.strip_prefix(&buffer[..count]) else {
                    return Ok(false);
                };
                domain = rest;
            }
        };
        served().unwrap_or(false)
    }

    fn mark_served(&self) {
        // A lost touch costs only time: queued requests then wait for the
        // registrar to serve themselves.
        if let Err(error) =
            std::fs::write(self.scope_dir().join(SERVED_STAMP), self.pressure_domain)
        {
            debug!("the admission pass stamp was not touched: {error}");
        }
    }

    fn note_compilation(&self, demand: &Demand, status: &ExitStatus) {
        let measured = child_peak_rss_bytes();
        self.observe(demand, status, measured);
        if self.bytes_per_permit == 0 {
            return;
        }
        let Some(measured) = measured else {
            return;
        };
        if demand.compile_mode.is_some() {
            if let Err(error) =
                self.record_compile(demand, measured, oom_killed(status), status.success())
            {
                debug!("compiler memory was not recorded: {error:#}");
            }
            return;
        }
        let oom = oom_killed(status);
        let peak = ledger_peak(
            measured,
            oom,
            demand.links,
            status.success(),
            self.bytes_per_permit,
        );
        let eligible =
            demand.links && !demand.learns_cpu && status.success() && demand.count_compile_samples;
        let sample_peak = if demand.links && !demand.learns_cpu && oom {
            peak
        } else {
            eligible.then_some(measured).filter(|p| *p > 0)
        };
        if peak.is_none() && sample_peak.is_none() {
            return;
        }
        let sample = sample_peak.map(|peak| memory::Sample {
            peak,
            features: demand.memory_features.take(),
            calibrate: eligible && !oom,
        });
        if let Err(error) = self.record_link_measurement(
            &ledger_key(&demand.name, demand.links),
            peak,
            demand.links,
            demand.profile.as_deref(),
            sample,
        ) {
            debug!("compiler memory was not recorded: {error:#}");
        }
    }

    fn record_compile(
        &self,
        demand: &Demand,
        measured: u64,
        oom: bool,
        succeeded: bool,
    ) -> Result<()> {
        let Some(key) = demand.compile_mode.as_ref() else {
            return Ok(());
        };
        if self.bytes_per_permit == 0 {
            return Ok(());
        }
        let succeeded = succeeded && demand.count_compile_samples;
        let peak = ledger_peak(measured, oom, false, succeeded, self.bytes_per_permit);
        let sample = if oom {
            peak
        } else {
            succeeded.then_some(measured).filter(|p| *p > 0)
        };
        if sample.is_none()
            && peak.is_none()
            && !read_ledger(&self.ledger_path())
                .crates
                .contains_key(&demand.name)
        {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut lock = fslock::LockFile::open(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let mut ledger = read_ledger(&self.ledger_path());
        if let Some(sample) = sample {
            memory::record_sibling(
                &mut ledger,
                sample,
                demand.sibling_features.take(),
                succeeded && !oom,
            );
            let features = demand
                .memory_features
                .take()
                .or_else(|| memory::estimate(&ledger, key, "compile").map(|e| e.features));
            memory::record(
                &mut ledger,
                key,
                "compile",
                sample,
                features,
                succeeded && !oom,
            );
        }
        let legacy_changed =
            update_legacy_compile(&mut ledger, demand, measured, peak, succeeded, oom);
        if sample.is_none() && !legacy_changed {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        trim_compile_ledger(&mut ledger);
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&self.ledger_path(), &contents)
    }

    fn ledger_path(&self) -> PathBuf {
        self.dir.join(LEDGER_FILE)
    }

    /// Raise a planned nextest test's history, skipping the lock and the read
    /// entirely when nothing measured exceeds what planning found.
    ///
    /// Most runs of most tests raise nothing, and every test in a run would
    /// otherwise queue on the one history lock to read its binary's file.
    /// A value another process raised since planning is caught under the
    /// lock, which is where the comparison is repeated.
    fn record_test_measurement(
        &self,
        identity: &TestIdentity,
        peak: Option<u64>,
        cores: Option<u64>,
    ) -> Result<()> {
        let raises = |value: Option<u64>, known: Option<u64>| {
            value.is_some_and(|value| known.is_none_or(|known| value > known))
        };
        if let Some(known) = identity.known.get()
            && !raises(peak, known.peak)
            && !raises(cores, known.cores)
        {
            return Ok(());
        }
        self.record_test_history(&identity.binary, &identity.test, peak, cores)
    }

    /// Raise a nextest test's memory or CPU history without changing suite
    /// records in the shared ledger.
    fn record_test_history(
        &self,
        binary: &str,
        test: &str,
        peak: Option<u64>,
        cores: Option<u64>,
    ) -> Result<()> {
        let dir = self.dir.join(TEST_HISTORY_DIR);
        std::fs::create_dir_all(&dir)
            .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
        let path = test_history_path(&dir, binary);
        let mut lock = fslock::LockFile::open(&self.dir.join(TEST_HISTORY_LOCK))?;
        lock.lock()?;

        let hash = test_history_hash(test);
        let mut records = read_test_history_records(&path, binary);
        let position = records.binary_search_by_key(&hash, |record| record.hash);
        let current = position
            .as_ref()
            .ok()
            .map(|index| records[*index].measurement)
            .unwrap_or_default();
        let updated = raise_measurement(
            current,
            TestMeasurement {
                peak: peak.filter(|value| *value > 0),
                cores: cores.filter(|value| *value > 0),
            },
        );
        if updated == current {
            return Ok(());
        }

        match position {
            Ok(index) => records[index].measurement = updated,
            Err(index) => records.insert(
                index,
                TestHistoryRecord {
                    hash,
                    measurement: updated,
                },
            ),
        }
        enforce_test_history_cap(&mut records, MAX_TEST_HISTORY_ENTRIES);
        let contents = encode_test_history(binary, &records);
        crate::util::write_advisory(&path, &contents)
            .wrap_err_with(|| format!("failed to write {}", path.display()))?;
        Ok(())
    }

    /// Raise the recorded peak for one crate, never lowering it, and add a
    /// link's measurement to the machine-wide window whatever the entry does.
    #[cfg(test)]
    fn record_peak(&self, name: &str, peak: u64, links: bool) -> Result<()> {
        self.record_link_peak(name, peak, links, None)
    }

    #[cfg(test)]
    fn record_link_peak(
        &self,
        name: &str,
        peak: u64,
        links: bool,
        profile: Option<&str>,
    ) -> Result<()> {
        self.record_link_measurement(
            name,
            Some(peak),
            links,
            profile,
            links.then_some(memory::Sample {
                peak,
                features: None,
                calibrate: true,
            }),
        )
    }

    fn record_link_measurement(
        &self,
        name: &str,
        peak: Option<u64>,
        links: bool,
        profile: Option<&str>,
        sample: Option<memory::Sample>,
    ) -> Result<()> {
        // Plain native keys collide across libraries and never teach windows.
        let sample = sample.filter(|_| links);
        std::fs::create_dir_all(&self.dir)?;
        let mut lock = fslock::LockFile::open(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let path = self.ledger_path();
        let mut ledger = read_ledger(&path);
        if let Some(sample) = sample {
            let kind = if links { "link" } else { "compile" };
            let features = sample
                .features
                .or_else(|| memory::estimate(&ledger, name, kind).map(|e| e.features));
            memory::record(
                &mut ledger,
                name,
                kind,
                sample.peak,
                features,
                sample.calibrate,
            );
        }
        let legacy_changed =
            peak.is_some_and(|peak| update_legacy_link(&mut ledger, name, peak, links, profile));
        if sample.is_none() && !legacy_changed {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        trim_compile_ledger(&mut ledger);
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }
}

impl Pool {
    /// Raise the recorded core count for one test binary, never lowering it.
    ///
    /// Never lowered for the reason memory is not, and one more: a suite
    /// measured while the machine was busy got fewer cores than it would
    /// have used, so the lower of two readings is the less trustworthy.
    fn record_cpu(&self, name: &str, cores: u64) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .wrap_err_with(|| format!("failed to create {}", self.dir.display()))?;
        let mut lock = fslock::LockFile::open(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let path = self.ledger_path();
        let mut ledger = read_ledger(&path);
        if ledger.cpus.get(name).is_some_and(|known| *known >= cores) {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        ledger.cpus.insert(name.to_string(), cores);
        while ledger.cpus.len() > MAX_LEDGER_ENTRIES {
            let smallest = ledger
                .cpus
                .iter()
                .min_by_key(|(_, cores)| **cores)
                .map(|(name, _)| name.clone())
                .expect("an overfull ledger has entries");
            ledger.cpus.remove(&smallest);
        }
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }

    /// Record one successful admitted run's time under its class, for the
    /// order of the next request of that class.
    fn record_run(&self, kind: RunKind, class: &str, run_ms: u64) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .wrap_err_with(|| format!("failed to create {}", self.dir.display()))?;
        let mut lock = fslock::LockFile::open(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let path = self.ledger_path();
        let mut ledger = read_ledger(&path);
        ledger.version = LEDGER_VERSION;
        ledger.record_run(kind, class, run_ms);
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }

    /// The run time a request of `class` is predicted to take.
    fn predicted_run_ms(&self, kind: RunKind, class: Option<&str>) -> Option<u64> {
        read_ledger(&self.ledger_path()).predicted_run_ms(kind, class)
    }
}

/// What one crate's memory is remembered under.
///
/// A link and a metadata-only compile of the same crate are different
/// workloads with the same name -- `cargo check` and `cargo build` run both
/// against one crate, often at the same moment -- so they are remembered
/// apart. The suffix cannot collide with a crate name, which is a Rust
/// identifier and can hold neither a space nor a bracket.
fn ledger_key(name: &str, links: bool) -> String {
    if links {
        format!("{name} [link]")
    } else {
        name.to_string()
    }
}

/// The rustc flags that decide how much memory a link takes: optimization,
/// LTO, codegen units and debug info. The last occurrence of each wins, as it
/// does in rustc.
fn link_profile(arguments: &[std::ffi::OsString]) -> String {
    let (mut opt, mut lto, mut units, mut debug) = (None, None, None, None);
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    while let Some(argument) = arguments.next() {
        let setting = match argument {
            "-C" | "--codegen" => arguments.next(),
            "-O" => {
                opt = Some("3");
                continue;
            }
            "-g" => {
                debug = Some("2");
                continue;
            }
            _ => argument
                .strip_prefix("--codegen=")
                .or_else(|| argument.strip_prefix("-C")),
        };
        let Some(setting) = setting else { continue };
        let (key, value) = setting.split_once('=').unwrap_or((setting, ""));
        match key {
            "opt-level" => opt = Some(value),
            // A bare `-C lto` is fat LTO.
            "lto" => {
                lto = Some(match value {
                    "" | "yes" | "y" | "on" | "true" | "fat" => "fat",
                    "no" | "n" | "off" | "false" => "off",
                    other => other,
                })
            }
            "codegen-units" => units = Some(value),
            "debuginfo" => debug = Some(value),
            _ => {}
        }
    }
    format!(
        "opt{} lto-{} cgu{} debug{}",
        opt.unwrap_or("0"),
        lto.unwrap_or("default"),
        units.unwrap_or("-"),
        debug.unwrap_or("0"),
    )
}

/// Compile suffixes start with `[compile `, unlike link/profile and test
/// suffixes. Rust crate identifiers contain neither spaces nor brackets.
fn compile_profile(arguments: &[std::ffi::OsString]) -> String {
    let mut emits = std::collections::BTreeSet::new();
    let mut saw_emit = false;
    let mut crate_types = std::collections::BTreeSet::new();
    let mut targets = Vec::new();
    let mut test = false;
    let mut incremental = false;
    let mut threads = None;
    let mut args = arguments.iter().filter_map(|a| a.to_str());
    while let Some(arg) = args.next() {
        if arg == "--test" {
            test = true;
            continue;
        }
        let emit = if arg == "--emit" {
            args.next()
        } else {
            arg.strip_prefix("--emit=")
        };
        if let Some(value) = emit {
            saw_emit = true;
            emits.extend(value.split(',').filter_map(|kind| {
                let kind = kind.split('=').next()?;
                (kind != "dep-info").then_some(kind)
            }));
            continue;
        }
        let types = if arg == "--crate-type" {
            args.next()
        } else {
            arg.strip_prefix("--crate-type=")
        };
        if let Some(value) = types {
            crate_types.extend(value.split(','));
            continue;
        }
        let triple = if arg == "--target" {
            args.next()
        } else {
            arg.strip_prefix("--target=")
        };
        if let Some(value) = triple {
            targets.push(value);
            continue;
        }
        let setting = match arg {
            "-C" | "--codegen" => args.next(),
            _ => arg
                .strip_prefix("-C")
                .or_else(|| arg.strip_prefix("--codegen=")),
        };
        if let Some(value) = setting.and_then(|s| s.strip_prefix("incremental=")) {
            incremental = !value.is_empty();
        }
        let unstable = match arg {
            "-Z" => args.next(),
            _ => arg.strip_prefix("-Z"),
        };
        if let Some(value) = unstable.and_then(|s| s.strip_prefix("threads=")) {
            threads = Some(value);
        }
    }
    if !saw_emit {
        emits.insert("link");
    }
    format!(
        "emit={} crate-type={}{}{} {} incremental-{}{}",
        emits.into_iter().collect::<Vec<_>>().join(","),
        crate_types.into_iter().collect::<Vec<_>>().join(","),
        // Every target, in order, when there is more than one: such a compile
        // must not share a key with any single-target compile, whichever
        // target a rustc would honor.
        match targets.as_slice() {
            [] => String::new(),
            [target] => format!(" target={target:?}"),
            targets => format!(" targets={targets:?}"),
        },
        if test { " test" } else { "" },
        link_profile(arguments),
        if incremental { "on" } else { "off" },
        threads.map(|n| format!(" threads={n}")).unwrap_or_default()
    )
}

fn update_legacy_link(
    ledger: &mut MemoryLedger,
    name: &str,
    peak: u64,
    links: bool,
    profile: Option<&str>,
) -> bool {
    // The window records every link, including one whose per-crate entry
    // is already higher: it says what links cost around here lately, which
    // a measurement no worse than the last one still answers.
    if links {
        let window = match profile {
            Some(profile) => ledger
                .profile_link_peaks
                .entry(profile.to_string())
                .or_default(),
            None => &mut ledger.link_peaks,
        };
        window.push(peak);
        let surplus = window.len().saturating_sub(MAX_LINK_SAMPLES);
        window.drain(..surplus);
        while ledger.profile_link_peaks.len() > MAX_LEDGER_ENTRIES {
            ledger.profile_link_peaks.pop_first();
        }
    }
    let known = ledger.crates.get(name).is_some_and(|known| *known >= peak);
    if known && !links {
        // Nothing moved: the entry already stands higher and there is no
        // window entry to add. Rewriting the file identically would cost
        // every repeat compilation a write under this lock.
        return false;
    }
    if !known {
        ledger.crates.insert(name.to_string(), peak);
    }
    true
}

fn update_legacy_compile(
    ledger: &mut MemoryLedger,
    demand: &Demand,
    measured: u64,
    peak: Option<u64>,
    succeeded: bool,
    oom: bool,
) -> bool {
    let key = demand.compile_mode.as_ref().expect("compile mode");
    if peak.is_none() && !ledger.crates.contains_key(&demand.name) {
        return false;
    }
    let mode_peak = peak.unwrap_or(measured);
    let bare_known = ledger.crates.get(&demand.name).copied();
    let mode_known = ledger.crates.get(key).copied();
    let count = ledger.compile_samples.get(key).copied().unwrap_or(0);
    if bare_known.is_some_and(|bare| peak.is_none_or(|peak| peak <= bare))
        && mode_known.is_some_and(|known| known >= mode_peak)
        && (!succeeded || oom || count >= 3)
    {
        return false;
    }
    if let Some(peak) = peak {
        // A mode may survive without its bare entry (e.g. an old writer's
        // eviction). Recreating the fallback must cover every retained
        // mode, rather than cap a known mode below its measured maximum.
        let retained = if bare_known.is_none() {
            let prefix = format!("{} [compile ", demand.name);
            ledger
                .crates
                .iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .map(|(_, peak)| *peak)
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        let bare = ledger.crates.entry(demand.name.clone()).or_default();
        *bare = (*bare).max(peak).max(retained);
    }
    if !ledger.crates.contains_key(&demand.name) {
        return false;
    }
    // Even a light successful mode must learn when its crate is heavy.
    let mode = ledger.crates.entry(key.clone()).or_default();
    *mode = (*mode).max(mode_peak);
    if succeeded && !oom {
        let count = ledger.compile_samples.entry(key.clone()).or_default();
        *count = count.saturating_add(1).min(3);
    }
    true
}

#[cfg(test)]
// Independent old-reader prediction for compatibility assertions only.
fn legacy_compile_prediction(ledger: &MemoryLedger, name: &str, key: &str) -> (Option<u64>, bool) {
    let bare = ledger.crates.get(name).copied();
    if ledger.compile_samples.get(key).copied().unwrap_or(0) >= 3
        && let Some(peak) = ledger.crates.get(key).copied()
    {
        let padded = peak.saturating_add(peak.div_ceil(2));
        return (Some(bare.map_or(padded, |bare| padded.min(bare))), true);
    }
    (bare, false)
}

fn trim_compile_ledger(ledger: &mut MemoryLedger) {
    while ledger.crates.len() > MAX_LEDGER_ENTRIES {
        let smallest = ledger
            .crates
            .iter()
            .min_by_key(|(_, peak)| **peak)
            .map(|(name, _)| name.clone())
            .expect("overfull ledger");
        ledger.crates.remove(&smallest);
        ledger.compile_samples.remove(&smallest);
        // If a crate-wide fallback is evicted, remove its modes too. Counts
        // must never survive an evicted peak and authorize a new low reading.
        let prefix = format!("{smallest} [compile ");
        ledger.crates.retain(|key, _| !key.starts_with(&prefix));
    }
    ledger
        .compile_samples
        .retain(|key, _| ledger.crates.contains_key(key));
}

/// A read-only snapshot: files may include abandoned records until the next
/// admission reclaims them. Inspecting statistics must never acquire a lease.
#[derive(Debug, Serialize)]
pub(crate) struct SchedulerReport {
    enabled: bool,
    capacity: u64,
    memory_capacity: u64,
    bytes_per_permit: u64,
    entries: Vec<SchedulerEntry>,
    memory_calibration: Vec<MemoryCalibration>,
    activity: Vec<SchedulerActivity>,
    first_admitted: Vec<FirstAdmittedEntry>,
    accuracy: accuracy::Summary,
    decisions: decisions::Summary,
}

/// The activity-only statistics projection, separate from the full version-one report.
#[derive(Debug, Serialize)]
pub(crate) struct SchedulerActivityReport {
    version: u8,
    scheduler: SchedulerActivitySnapshot,
}

#[derive(Debug, Serialize)]
struct SchedulerActivitySnapshot {
    activity: Vec<SchedulerActivity>,
    first_admitted: Vec<FirstAdmittedEntry>,
}

#[derive(Debug, Serialize)]
struct SchedulerEntry {
    key: String,
    recorded_peak_bytes: u64,
    successful_samples: u8,
    n: usize,
    window_max_bytes: Option<u64>,
    bound_bytes: Option<u64>,
    q: Option<f64>,
    charge_bytes: Option<u64>,
    charge_permits: Option<u64>,
    charge_cpu: Option<u64>,
    source: &'static str,
}

#[derive(Debug, Serialize)]
struct MemoryCalibration {
    kind: &'static str,
    target_p: f64,
    sigma_pool: f64,
    residual_count: usize,
    /// A cold-key t multiplier (df=4) until calibrated; each key shows its q.
    q: f64,
    calibrated: bool,
}

#[derive(Debug, Serialize)]
struct SchedulerActivity {
    kind: &'static str,
    name: String,
    mode_key: String,
    build_id: String,
    pressure_domain: String,
    charged_permits: u64,
    charged_cpu: u64,
    charged_memory_bytes: u64,
    charged_bytes: u64,
    age_secs: Option<u64>,
    pid: Option<u32>,
    ticket: Option<u64>,
    queue_position: Option<usize>,
    live: Option<bool>,
}

// Probe only waiter records, using a plain file so closing an acquired lock
// neither truncates an abandoned record (as fslock would) nor reclaims it.
fn waiter_is_live(file: &File) -> std::io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}
/// Charges under the global scheduler settings. A workspace `.mbx.toml` can
/// change them for its own builds, and only `mbx cargo` resolves which
/// workspace that is; lease and waiter records keep what was really charged.
pub(crate) fn scheduler_report(config: &Config) -> SchedulerReport {
    let capacity = config.scheduler.permits();
    let mut report = scheduler_snapshot(
        &config.cache_dir.join(SCHEDULER_DIR),
        capacity,
        bytes_per_permit(config.scheduler.memory_bytes, capacity),
        config.scheduler.enabled,
    );
    report.memory_capacity = config.scheduler.memory_bytes.unwrap_or(0);
    report
}

/// Collect only current activity, without store statistics or scheduler histories.
pub(crate) fn scheduler_activity_report(config: &Config) -> SchedulerActivityReport {
    let dir = config.cache_dir.join(SCHEDULER_DIR);
    SchedulerActivityReport {
        version: 2,
        scheduler: SchedulerActivitySnapshot {
            activity: activity_snapshot(&dir),
            first_admitted: first_admitted_snapshot(&dir),
        },
    }
}

fn scheduler_snapshot(
    dir: &Path,
    capacity: u64,
    bytes_per_permit: u64,
    enabled: bool,
) -> SchedulerReport {
    let ledger = read_ledger(&dir.join(LEDGER_FILE));
    let memory_calibration = memory::KINDS
        .into_iter()
        .map(|kind| {
            let residual_count = ledger.memory_residuals.get(kind).map_or(0, Vec::len);
            MemoryCalibration {
                kind,
                target_p: memory::TARGET_P,
                sigma_pool: memory::sigma_pool(&ledger, kind),
                residual_count,
                q: memory::quantile(&ledger, kind, 1),
                calibrated: residual_count >= 50,
            }
        })
        .chain(std::iter::once(MemoryCalibration {
            kind: "compile-sibling",
            target_p: memory::TARGET_P,
            sigma_pool: ledger.sibling_spread,
            residual_count: ledger.sibling_residuals.len(),
            q: memory::sibling_quantile(&ledger, 1),
            calibrated: ledger.sibling_residuals.len() >= 50,
        }))
        .collect();
    let activity = activity_snapshot(dir);
    let keys: std::collections::BTreeSet<_> = ledger
        .crates
        .keys()
        .chain(ledger.memory_windows.keys())
        .chain(
            activity
                .iter()
                .filter(|a| a.mode_key.contains(" [compile "))
                .map(|a| &a.mode_key),
        )
        .collect();
    let entries = keys
        .into_iter()
        .map(|key| {
            let mode = key.split_once(" [compile ");
            let kind = memory::kind(key);
            let predictable = mode.is_some() || !key.contains(" [") || kind == "link";
            let estimate = (mode.is_some() || kind == "link")
                .then(|| memory::estimate(&ledger, key, kind))
                .flatten();
            let (charge, source) = if kind == "link" {
                let profile = key
                    .strip_suffix(" [link]")
                    .and_then(|name| name.split_once(" ["))
                    .map(|(_, profile)| profile.trim_end_matches(']'));
                memory::link_prediction(
                    &ledger,
                    key,
                    profile,
                    LINK_WEIGHT.saturating_mul(bytes_per_permit),
                )
            } else if let Some((name, _)) = mode {
                memory::compile_prediction(&ledger, name, key, bytes_per_permit)
            } else if predictable {
                (ledger.crates.get(key).copied(), "legacy")
            } else {
                (None, "see admission")
            };
            let estimate = estimate.or_else(|| {
                if source == "sibling" {
                    mode.and_then(|(name, _)| {
                        memory::sibling_estimate(&ledger, name, bytes_per_permit)
                    })
                } else {
                    None
                }
            });
            let charge_bytes = (bytes_per_permit > 0).then_some(charge).flatten();
            SchedulerEntry {
                key: key.clone(),
                recorded_peak_bytes: ledger.crates.get(key).copied().unwrap_or(0),
                successful_samples: ledger.compile_samples.get(key).copied().unwrap_or(0),
                n: estimate.map_or(0, |e| e.n),
                window_max_bytes: estimate.map(|e| e.window_max),
                bound_bytes: estimate.map(|e| e.bound),
                q: estimate.map(|e| e.q),
                charge_bytes,
                charge_cpu: predictable.then_some(1),
                charge_permits: charge_bytes
                    .map(|bytes| bytes.div_ceil(bytes_per_permit).clamp(1, capacity)),
                source: if bytes_per_permit == 0 && predictable {
                    "CPU-only"
                } else {
                    source
                },
            }
        })
        .collect();
    SchedulerReport {
        enabled,
        capacity,
        memory_capacity: capacity.saturating_mul(bytes_per_permit),
        bytes_per_permit,
        entries,
        memory_calibration,
        activity,
        first_admitted: first_admitted_snapshot(dir),
        accuracy: accuracy::Summary::read(dir),
        decisions: decisions::Summary::read(dir),
    }
}

impl SchedulerReport {
    pub(crate) fn text(&self) -> String {
        let mut lines = vec![format!(
            "Scheduler: {} ({} cores, {} memory budget, from the global settings)",
            if self.enabled { "enabled" } else { "disabled" },
            self.capacity,
            if self.bytes_per_permit == 0 {
                "unlimited".into()
            } else {
                crate::stats::size(self.memory_capacity)
            }
        )];
        for e in &self.entries {
            let charge = e.charge_bytes.zip(e.charge_cpu).map_or_else(
                || "see admission".to_owned(),
                |(bytes, cpu)| format!("{cpu} cores + {}", crate::stats::size(bytes)),
            );
            let source = if e.source == "see admission" {
                String::new()
            } else {
                format!(" ({})", e.source)
            };
            lines.push(format!(
                "  {}: peak={}, samples={}, n={}, window max={}, bound={}, charge={}{}",
                e.key,
                crate::stats::size(e.recorded_peak_bytes),
                e.successful_samples,
                e.n,
                e.window_max_bytes
                    .map_or_else(|| "unknown".into(), crate::stats::size),
                e.bound_bytes
                    .map_or_else(|| "unknown".into(), crate::stats::size),
                charge,
                source
            ));
        }
        if self.entries.is_empty() {
            lines.push("  No recorded memory peaks.".into());
        }
        for calibration in &self.memory_calibration {
            let spread_label = if calibration.kind == "compile-sibling" {
                "between_mode_spread"
            } else {
                "sigma_pool"
            };
            lines.push(format!(
                "  {}: {spread_label}={:.6}, residuals={}, p={}, q={:.6}{}",
                calibration.kind,
                calibration.sigma_pool,
                calibration.residual_count,
                calibration.target_p,
                calibration.q,
                if calibration.calibrated {
                    " (empirical)"
                } else {
                    " (t fallback at n=1; per-key df=4+n-1)"
                }
            ));
        }
        lines.push(
            "  Activity snapshot (may include abandoned records; no lease locks taken):".into(),
        );
        for a in &self.activity {
            lines.push(format!(
                "  {} {}: mode={}, build={}, domain={}, charge={} cores + {}, age={}",
                a.kind,
                a.name,
                a.mode_key,
                a.build_id,
                a.pressure_domain,
                a.charged_cpu,
                crate::stats::size(a.charged_memory_bytes),
                a.age_secs
                    .map_or_else(|| "unknown".into(), |s| format!("{s}s"))
            ));
        }
        if self.activity.is_empty() {
            lines.push("  No lease or waiter records.".into());
        }
        lines.push(self.accuracy.text());
        lines.push(self.decisions.text());
        lines.join("\n")
    }
}

// Atomic ledger replacements have new file identities even if timestamp and
// size match. A bounded lifetime also handles in-place writes and platforms
// without a portable file identity.
const LEDGER_CACHE_MAX_AGE: Duration = Duration::from_secs(1);

#[derive(PartialEq, Eq)]
struct LedgerStamp {
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl LedgerStamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }
}

#[derive(Default)]
struct LedgerCache {
    stamp: Option<LedgerStamp>,
    loaded_at: Option<Instant>,
    ledger: MemoryLedger,
    plan: Option<Plan>,
}

impl LedgerCache {
    fn read(&mut self, path: &Path) -> &MemoryLedger {
        let stamp = LedgerStamp::read(path);
        if stamp != self.stamp
            || self
                .loaded_at
                .is_none_or(|loaded| loaded.elapsed() >= LEDGER_CACHE_MAX_AGE)
        {
            self.ledger = read_ledger(path);
            self.stamp = stamp;
            self.loaded_at = Some(Instant::now());
            self.plan = None;
        }
        &self.ledger
    }

    fn prediction(&mut self, path: &Path, predict: impl FnOnce(&MemoryLedger) -> Plan) -> Plan {
        self.read(path);
        *self.plan.get_or_insert_with(|| predict(&self.ledger))
    }
}

#[cfg(test)]
thread_local! {
    static LEDGER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REPORT_SUMMARY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_ledger(path: &Path) -> MemoryLedger {
    #[cfg(test)]
    LEDGER_READS.with(|reads| reads.set(reads.get() + 1));
    let mut ledger: MemoryLedger = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    memory::prepare(&mut ledger);
    ledger
}

fn test_history_path(dir: &Path, binary: &str) -> PathBuf {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(binary.as_bytes());
    dir.join(format!("{}.hist", hex::encode(&digest[..8])))
}

fn test_history_hash(test: &str) -> u64 {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(test.as_bytes());
    u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 has eight bytes"))
}

fn test_history_binary_tag(binary: &str) -> u64 {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(binary.as_bytes());
    u64::from_le_bytes(digest[8..16].try_into().expect("SHA-256 has sixteen bytes"))
}

/// Mark a history file as still in use, at most once per
/// [`TEST_HISTORY_REFRESH`].
///
/// Done without the history lock. A sweep that judged the file stale just
/// before this refresh can still delete it, which costs that binary one run
/// at the unmeasured estimate; skipping the refresh would cost it that every
/// month.
fn refresh_test_history(path: &Path) {
    let old = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > TEST_HISTORY_REFRESH);
    if old && let Ok(file) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

fn parse_test_history_header(
    bytes: &[u8],
    file_len: u64,
    binary: &str,
) -> Option<TestHistoryHeader> {
    if bytes.len() != TEST_HISTORY_HEADER_LEN as usize
        || file_len < TEST_HISTORY_HEADER_LEN
        || &bytes[..8] != TEST_HISTORY_MAGIC
        || read_u64(&bytes[8..16]) != test_history_binary_tag(binary)
    {
        return None;
    }
    Some(TestHistoryHeader {
        count: (file_len - TEST_HISTORY_HEADER_LEN) / TEST_HISTORY_RECORD_LEN,
        maximum: TestMeasurement {
            peak: nonzero(read_u64(&bytes[16..24])),
            cores: nonzero(read_u64(&bytes[24..32])),
        },
    })
}

fn read_test_history_header(file: &File, binary: &str) -> Option<TestHistoryHeader> {
    let file_len = file.metadata().ok()?.len();
    if file_len < TEST_HISTORY_HEADER_LEN {
        return None;
    }
    let mut bytes = [0; TEST_HISTORY_HEADER_LEN as usize];
    read_exact_at(file, &mut bytes, 0).ok()?;
    parse_test_history_header(&bytes, file_len, binary)
}

fn lookup_test_history(path: &Path, binary: &str, test: &str) -> TestHistoryLookup {
    let Ok(file) = File::open(path) else {
        return TestHistoryLookup::default();
    };
    let Some(header) = read_test_history_header(&file, binary) else {
        return TestHistoryLookup::default();
    };

    let hash = test_history_hash(test);
    let mut low = 0;
    let mut high = header.count;
    let mut found = None;
    while low < high {
        let middle = low + (high - low) / 2;
        let offset = TEST_HISTORY_HEADER_LEN + middle * TEST_HISTORY_RECORD_LEN;
        let mut bytes = [0; TEST_HISTORY_RECORD_LEN as usize];
        if read_exact_at(&file, &mut bytes, offset).is_err() {
            break;
        }
        let record = decode_test_history_record(&bytes);
        match record.hash.cmp(&hash) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => {
                found = Some(record.measurement);
                break;
            }
        }
    }
    TestHistoryLookup {
        test: found,
        header,
    }
}

fn read_test_history_records(path: &Path, binary: &str) -> Vec<TestHistoryRecord> {
    let Ok(contents) = std::fs::read(path) else {
        return Vec::new();
    };
    let Some(header) = contents
        .get(..TEST_HISTORY_HEADER_LEN as usize)
        .and_then(|bytes| parse_test_history_header(bytes, contents.len() as u64, binary))
    else {
        return Vec::new();
    };

    let (record_bytes, _) = contents[TEST_HISTORY_HEADER_LEN as usize..]
        .as_chunks::<{ TEST_HISTORY_RECORD_LEN as usize }>();
    let mut records: Vec<_> = record_bytes
        .iter()
        .take(header.count as usize)
        .map(|bytes| decode_test_history_record(bytes))
        .collect();
    records.sort_unstable_by_key(|record| record.hash);
    let mut unique: Vec<TestHistoryRecord> = Vec::with_capacity(records.len());
    for record in records {
        if let Some(previous) = unique
            .last_mut()
            .filter(|previous| previous.hash == record.hash)
        {
            previous.measurement = raise_measurement(previous.measurement, record.measurement);
        } else {
            unique.push(record);
        }
    }
    unique
}

fn decode_test_history_record(bytes: &[u8]) -> TestHistoryRecord {
    TestHistoryRecord {
        hash: read_u64(&bytes[..8]),
        measurement: TestMeasurement {
            peak: nonzero(read_u64(&bytes[8..16])),
            cores: nonzero(read_u64(&bytes[16..24])),
        },
    }
}

fn encode_test_history(binary: &str, records: &[TestHistoryRecord]) -> Vec<u8> {
    let maximum = records
        .iter()
        .fold(TestMeasurement::default(), |maximum, record| {
            raise_measurement(maximum, record.measurement)
        });
    let mut bytes = Vec::with_capacity(
        TEST_HISTORY_HEADER_LEN as usize + records.len() * TEST_HISTORY_RECORD_LEN as usize,
    );
    bytes.extend_from_slice(TEST_HISTORY_MAGIC);
    bytes.extend_from_slice(&test_history_binary_tag(binary).to_le_bytes());
    bytes.extend_from_slice(&maximum.peak.unwrap_or(0).to_le_bytes());
    bytes.extend_from_slice(&maximum.cores.unwrap_or(0).to_le_bytes());
    for record in records {
        bytes.extend_from_slice(&record.hash.to_le_bytes());
        bytes.extend_from_slice(&record.measurement.peak.unwrap_or(0).to_le_bytes());
        bytes.extend_from_slice(&record.measurement.cores.unwrap_or(0).to_le_bytes());
    }
    bytes
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("history field is eight bytes"))
}

fn nonzero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buffer, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_read(buffer, offset)
}

#[cfg(not(any(unix, windows)))]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read(buffer)
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buffer.is_empty() {
        match read_at(file, buffer, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                offset = offset
                    .checked_add(read as u64)
                    .ok_or(std::io::ErrorKind::InvalidInput)?;
                buffer = &mut buffer[read..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn enforce_test_history_cap(records: &mut Vec<TestHistoryRecord>, limit: usize) -> bool {
    let mut capped = false;
    while records.len() > limit {
        let smallest = records
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| {
                left.measurement
                    .peak
                    .unwrap_or(0)
                    .cmp(&right.measurement.peak.unwrap_or(0))
                    .then_with(|| {
                        left.measurement
                            .cores
                            .unwrap_or(0)
                            .cmp(&right.measurement.cores.unwrap_or(0))
                    })
                    .then_with(|| left.hash.cmp(&right.hash))
            })
            .map(|(index, _)| index)
            .expect("an overfull test history has entries");
        records.remove(smallest);
        capped = true;
    }
    capped
}

fn raise_measurement(current: TestMeasurement, incoming: TestMeasurement) -> TestMeasurement {
    TestMeasurement {
        peak: match (current.peak, incoming.peak) {
            (Some(current), Some(incoming)) => Some(current.max(incoming)),
            (current, incoming) => current.or(incoming),
        },
        cores: match (current.cores, incoming.cores) {
            (Some(current), Some(incoming)) => Some(current.max(incoming)),
            (current, incoming) => current.or(incoming),
        },
    }
}

/// Where the charge of the lease at `lease` is kept, and where a new one is
/// written before it replaces it.
fn charge_paths(lease: &Path) -> Option<(PathBuf, PathBuf)> {
    let name = lease.file_name()?.to_str()?;
    let charges = lease.parent()?.parent()?.join(CHARGES_DIR);
    Some((charges.join(name), charges.join(format!("{name}.new"))))
}

fn remove_charge(lease: &Path) {
    if let Some((charge, staged)) = charge_paths(lease) {
        let _ = std::fs::remove_file(staged);
        let _ = std::fs::remove_file(charge);
    }
}

/// Charge `lease` for the cores in the charge file at `charge`, and for the
/// memory it was admitted with. A missing, unreadable or lapsed charge leaves
/// the lease at what it was admitted for, and no charge goes past that.
fn apply_charge(lease: &mut Lease, charge: &Path) {
    let Some(granted) = lease.cpu else {
        return;
    };
    let written = std::fs::metadata(charge).and_then(|metadata| metadata.modified());
    // A charge dated further ahead than the skew, as after the clock is set
    // back, lapses too, rather than counting until the clock catches up.
    let current =
        written.is_ok_and(
            |written| match std::time::SystemTime::now().duration_since(written) {
                Ok(behind) => behind <= CHARGE_LAPSE - CHARGE_SKEW,
                Err(ahead) => ahead.duration() <= CHARGE_SKEW,
            },
        );
    if !current {
        return;
    }
    let Some(cpu) = std::fs::read_to_string(charge)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
    else {
        return;
    };
    let cpu = cpu.clamp(1, granted.max(1));
    let memory_permits = match lease.memory_bytes {
        Some(memory) if lease.bytes_per_permit > 0 => memory.div_ceil(lease.bytes_per_permit),
        _ => 0,
    };
    lease.cpu = Some(cpu);
    lease.weight = cpu.max(memory_permits);
}

/// The leases in `leases` that have a charge file beside them.
fn charged_leases(leases: &Path) -> std::collections::HashSet<std::ffi::OsString> {
    leases
        .parent()
        .and_then(|scope| std::fs::read_dir(scope.join(CHARGES_DIR)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect()
}

/// Queue entries have the same kernel-owned lifetime as leases. A crashed or
/// cancelled waiter cannot leave a permanent head-of-line blocker.
#[cfg(test)]
fn scan_waiters(directory: &Path) -> Result<Vec<Waiting>> {
    Ok(scan_waiters_logged(directory, None, &mut Vec::new())?
        .into_iter()
        .map(|(_, record)| record)
        .collect())
}

/// Whether any live waiter under `directory` carries `key`.
fn live_waiter_matches_job(directory: &Path, key: &JobKey) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if !matches!(waiter_is_live(&file), Ok(true)) {
            continue;
        }
        if let Ok(Some(record)) = read_waiter(&path)
            && record.matches_job(key)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
thread_local! {
    /// Fails a waiter scan once it has reclaimed a dead waiter, as an
    /// unreadable record found later in the same scan would.
    static FAIL_AFTER_RECLAIM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Every live queue record, beside the path its holder keeps locked.
fn scan_waiters_logged(
    directory: &Path,
    pool: Option<&Pool>,
    events: &mut Vec<decisions::Event>,
) -> Result<Vec<(PathBuf, Waiting)>> {
    let mut waiting = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        let mut lock = fslock::LockFile::open(&path)?;
        if lock.try_lock()? {
            if let Some(pool) = pool
                && pool.events
                && let Ok(Some(record)) = read_waiter(&path)
            {
                let age = waiter_mtime_ms(&path).map(|time| (pool.clock)().saturating_sub(time));
                pool.decision_event("abandoned", &record, age, events);
            }
            drop(lock);
            let _ = std::fs::remove_file(&path);
            #[cfg(test)]
            if FAIL_AFTER_RECLAIM.with(std::cell::Cell::get) {
                eyre::bail!("a waiter scan failed after reclaiming a wait");
            }
        } else if let Some(mut record) = read_waiter(&path)? {
            if pool.is_some_and(|pool| pool.events) && record.first_arrival_ms.is_none() {
                record.first_arrival_ms = waiter_mtime_ms(&path);
            }
            waiting.push((path, record));
        }
    }
    Ok(waiting)
}

fn waiter_mtime_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

/// A live waiter's record, or `None` when it is empty or has vanished.
///
/// Records are completely written before their holder locks them. QueueEntry
/// empties its file while still locked; fslock then unlocks and truncates it,
/// and Permit removes it. A scan can see the lock held and then an empty file
/// or no file; both mean that waiter left the queue. Propagate non-empty
/// unreadable records through the scheduler's usual fail-open path.
fn read_waiter(path: &Path) -> Result<Option<Waiting>> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The live lease weights, reclaiming any lease whose holder has died.
fn scan_leases(leases: &Path) -> Result<Vec<Lease>> {
    let mut live = Vec::new();
    let charged = charged_leases(leases);
    for entry in std::fs::read_dir(leases)? {
        let entry = entry?;
        let path = entry.path();
        let charge = charged
            .contains(&entry.file_name())
            .then(|| leases.with_file_name(CHARGES_DIR).join(entry.file_name()));
        let mut lock = fslock::LockFile::open(&path)?;
        if lock.try_lock()? {
            // Nobody holds it: the process that created it is gone. Closed
            // before the removal, because Windows will not delete a file that
            // is still open anywhere. Its charge goes first, so none is left
            // without a lease.
            drop(lock);
            remove_charge(&path);
            let _ = std::fs::remove_file(&path);
            continue;
        }
        // A live lease that cannot be read still occupies its holder, so it
        // counts as the smallest thing it could be rather than nothing.
        let lease = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Lease>(&bytes).ok())
            .map_or_else(
                || Lease {
                    name: None,
                    mode_key: None,
                    version: LEASE_VERSION,
                    weight: 1,
                    cpu: None,
                    memory_bytes: None,
                    priority: SchedulerPriority::Normal.as_str().into(),
                    build_id: None,
                    domain: None,
                    cgroups: None,
                    written: None,
                    bytes_per_permit: 0,
                    job_id: None,
                    job_started_ms: None,
                },
                |mut lease| {
                    if let Some(charge) = &charge {
                        apply_charge(&mut lease, charge);
                    }
                    lease.weight = lease.weight.max(1);
                    lease
                },
            );
        live.push(lease);
    }
    Ok(live)
}

/// The lease a pass granted this queued request, if one did: its record,
/// renamed into the leases directory under the lock this process holds.
fn claim(state: &mut AdmissionState, leases: &Path) -> Option<Permit> {
    let granted = leases.join(state.queued.as_ref()?._guard.path.file_name()?);
    std::fs::symlink_metadata(&granted).ok()?;
    let mut entry = state.queued.take()?;
    state.claimed = Some((entry.resources, entry.weight));
    state.last_gate = None;
    // Nothing is left at the queue path for the entry's release to empty.
    let granted_cpu = std::fs::read(&granted)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Lease>(&bytes).ok())
        .and_then(|lease| lease.cpu)
        .or(Some(entry.resources.cpu));
    let lock = entry._guard.lock.take();
    Some(Permit {
        lock,
        path: granted,
        held_for_build: None,
        announced: false,
        granted_cpu,
    })
}

/// Grant a queued request on its holder's behalf: its record becomes its
/// lease, renamed into the leases directory. The holder keeps its lock
/// across the rename, so the lease lives exactly as long as the process that
/// will run under it, woken by the directory change. `false` means the
/// holder left before its grant reached it.
fn hand_off(record: &Path, leases: &Path, lease: &Lease) -> Result<bool> {
    let name = record
        .file_name()
        .ok_or_else(|| eyre::eyre!("queue record {} has no file name", record.display()))?;
    let granted = leases.join(name);
    match std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(record)
    {
        Ok(mut file) => std::io::Write::write_all(&mut file, &serde_json::to_vec(lease)?)
            .wrap_err_with(|| format!("failed to write {}", record.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to open {}", record.display()));
        }
    }
    match std::fs::rename(record, &granted) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to grant {}", record.display()));
        }
    }
    // A holder that died since the scan holds nothing: reclaim its lease now
    // rather than count it. One that already claimed, ran and released it
    // has removed it.
    let mut lock = match fslock::LockFile::open(&granted) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    if lock.try_lock()? {
        drop(lock);
        let _ = std::fs::remove_file(&granted);
        return Ok(false);
    }
    Ok(true)
}

fn stamp_is_fresh(path: &Path, freshness: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|since| since < freshness)
}

/// What the ledger should remember about one finished compilation.
///
/// `None` means nothing worth writing: the compile fit comfortably inside a
/// single permit and carried no static weight worth correcting. An OOM kill
/// is recorded past what was measured -- the measurement is where the killer
/// stopped it, not what it needed -- and past one permit, so the retry
/// provably weighs more.
///
/// The link case is the reason this takes an outcome at all, and the rule is
/// deliberately asymmetric: a *successful* link is recorded whatever it
/// measured, because that is a true reading of what linking that crate costs
/// and it is what retires the static floor. A failed one is not. Whether an
/// invocation links is read off its crate type, so a binary that dies in type
/// checking never reached the linker at all -- and recording its small peak
/// would retire the floor using a number from a compilation that never did
/// the expensive thing, machine-wide, for every later build sharing the
/// cache. A failure is therefore held to the ordinary bar, where it can still
/// teach the ledger that something is *heavy* (a link that died reaching for
/// memory) but can never argue that anything is light.
fn ledger_peak(
    measured: u64,
    oom_killed: bool,
    links: bool,
    succeeded: bool,
    bytes_per_permit: u64,
) -> Option<u64> {
    if oom_killed {
        return Some(
            measured
                .saturating_mul(2)
                .max(bytes_per_permit.saturating_add(1)),
        );
    }
    if links && succeeded {
        return Some(measured);
    }
    (measured > bytes_per_permit).then_some(measured)
}

/// Peak RSS of the compiler this shim ran, from the child rusage counters.
///
/// Exact because a shim process runs exactly one compiler: `RUSAGE_CHILDREN`
/// reports the largest `ru_maxrss` among reaped children, and the identity
/// probes that also ran are orders of magnitude smaller.
///
/// It reaches the linker, which matters here more than anything else it
/// measures. A link is a grandchild -- rustc runs `cc`, which runs `ld` --
/// and the counter still covers it, because a process's own maximum is
/// folded into its parent's children total when it is reaped, all the way up.
#[cfg(unix)]
fn child_peak_rss_bytes() -> Option<u64> {
    let usage = children_usage()?;
    let maxrss = u64::try_from(usage.ru_maxrss).ok()?;
    // Apple counts bytes where everyone else counts kibibytes.
    let bytes = if cfg!(target_vendor = "apple") {
        maxrss
    } else {
        maxrss.saturating_mul(1024)
    };
    Some(bytes).filter(|bytes| *bytes > 0)
}

#[cfg(not(unix))]
fn child_peak_rss_bytes() -> Option<u64> {
    None
}

/// CPU time, user and system, of every child this process has reaped.
///
/// A test runner shim reaps one test binary, and the counter folds in
/// whatever that binary ran in turn -- the builds a test starts are charged
/// to it, as its permit is.
#[cfg(unix)]
pub(crate) fn child_cpu_time() -> Option<Duration> {
    let usage = children_usage()?;
    let time = |value: libc::timeval| {
        Some(Duration::new(
            u64::try_from(value.tv_sec).ok()?,
            u32::try_from(value.tv_usec).ok()?.saturating_mul(1000),
        ))
    };
    Some(time(usage.ru_utime)? + time(usage.ru_stime)?)
}

#[cfg(not(unix))]
pub(crate) fn child_cpu_time() -> Option<Duration> {
    None
}

#[cfg(unix)]
fn children_usage() -> Option<libc::rusage> {
    // SAFETY: `getrusage` only writes into the zeroed struct it is given.
    unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        (libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) == 0).then_some(usage)
    }
}

/// Whether the compiler died the way the Linux OOM killer kills.
///
/// Only what rustc itself reports, which is the limit of this signal: a
/// linker killed as a grandchild leaves rustc to exit non-zero with a
/// "linking failed" message, and that is indistinguishable here from an
/// ordinary compile error. What saves the case is that the peak is recorded
/// whether or not the compilation succeeded, so a link that died reaching
/// for memory still teaches the ledger roughly what it was holding; it just
/// does not get the doubling on top.
#[cfg(unix)]
fn oom_killed(status: &ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal() == Some(libc::SIGKILL)
}

#[cfg(not(unix))]
fn oom_killed(_status: &ExitStatus) -> bool {
    false
}

/// Spread waiters out so they do not retry in lockstep.
fn jittered(delay: Duration) -> Duration {
    use rand::RngExt as _;
    delay + delay.mul_f64(rand::rng().random_range(0.0..0.5))
}

fn activity_snapshot(dir: &Path) -> Vec<SchedulerActivity> {
    let mut activity = Vec::new();
    for (subdir, kind) in [(LEASES_DIR, "lease"), (WAITERS_DIR, "waiter")] {
        let first_activity = activity.len();
        let Ok(files) = std::fs::read_dir(dir.join(subdir)) else {
            continue;
        };
        let mut paths: Vec<_> = files
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        if kind == "lease" {
            paths.sort();
        }
        for path in paths {
            let Ok(mut file) = File::open(&path) else {
                continue;
            };
            let mut bytes = Vec::new();
            if std::io::Read::read_to_end(&mut file, &mut bytes).is_err() {
                continue;
            }
            #[cfg(test)]
            tests::snapshot_after_read(&path);
            let age_secs = file
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs());
            let record = if kind == "lease" {
                serde_json::from_slice::<Lease>(&bytes).ok().map(|mut l| {
                    if let Some(name) = path.file_name() {
                        apply_charge(&mut l, &dir.join(CHARGES_DIR).join(name));
                    }
                    (
                        l.resources(),
                        l.name,
                        l.mode_key,
                        l.build_id,
                        l.domain,
                        l.weight,
                        l.bytes_per_permit,
                        None,
                        None,
                    )
                })
            } else {
                serde_json::from_slice::<Waiting>(&bytes).ok().map(|w| {
                    (
                        w.resources(),
                        w.name,
                        w.mode_key,
                        w.build.map(|(id, _)| id),
                        Some(w.domain),
                        w.weight,
                        w.bytes_per_permit,
                        w.pid,
                        Some(w.ticket),
                    )
                })
            };
            if let Some((resources, name, mode, build, domain, weight, unit, pid, ticket)) = record
            {
                let live = if kind == "waiter" {
                    match std::fs::symlink_metadata(&path) {
                        Ok(_) => waiter_is_live(&file)
                            .inspect_err(|error| {
                                debug!(
                                    "failed to probe scheduler waiter {}: {error}",
                                    path.display()
                                );
                            })
                            .ok(),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            debug!(
                                "failed to inspect scheduler waiter {}: {error}",
                                path.display()
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                let unknown = || "unknown".to_owned();
                activity.push(SchedulerActivity {
                    kind,
                    name: name.unwrap_or_else(unknown),
                    mode_key: mode.unwrap_or_else(unknown),
                    build_id: build.unwrap_or_else(unknown),
                    pressure_domain: domain.unwrap_or_else(unknown),
                    charged_permits: weight,
                    charged_cpu: resources.cpu,
                    charged_memory_bytes: resources.memory_bytes,
                    charged_bytes: weight.saturating_mul(unit),
                    age_secs,
                    pid,
                    ticket,
                    queue_position: None,
                    live,
                });
            }
        }
        if kind == "waiter" {
            let waiting = &mut activity[first_activity..];
            waiting.sort_unstable_by_key(|row| row.ticket);
            let mut position = 0;
            for row in waiting {
                if row.live == Some(true) {
                    position += 1;
                    row.queue_position = Some(position);
                }
            }
        }
    }
    activity
}

fn first_admitted_snapshot(dir: &Path) -> Vec<FirstAdmittedEntry> {
    FirstAdmitted::read(&dir.join(FIRST_ADMITTED_FILE))
        .entries
        .into_iter()
        .map(|(key, first_admitted_ms)| FirstAdmittedEntry {
            job_id: key.job_id,
            job_started_ms: key.job_started_ms,
            first_admitted_ms,
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::all, clippy::pedantic)]
#[rustfmt::skip]
#[path = "scheduler_bend_model.rs"]
mod scheduler_bend_model;
#[cfg(test)]
#[path = "scheduler_bend_tests.rs"]
mod scheduler_bend_tests;
#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
