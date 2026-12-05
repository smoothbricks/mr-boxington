// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;

type SnapshotProbe = fn(&Path);

thread_local! {
    static SNAPSHOT_AFTER_READ: std::cell::Cell<Option<SnapshotProbe>> = const { std::cell::Cell::new(None) };
    static RECORD_AFTER_WRITE: std::cell::Cell<Option<SnapshotProbe>> = const { std::cell::Cell::new(None) };
}

pub(super) fn snapshot_after_read(path: &Path) {
    SNAPSHOT_AFTER_READ.with(|probe| {
        if let Some(probe) = probe.get() {
            probe(path);
        }
    });
}

pub(super) fn record_after_write(path: &Path) {
    RECORD_AFTER_WRITE.with(|probe| {
        if let Some(probe) = probe.get() {
            probe(path);
        }
    });
}

fn wait_until(description: &str, mut ready: impl FnMut() -> bool) {
    // Wait for the event itself; the deadline only catches a stuck worker.
    let started = Instant::now();
    while !ready() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {description}"
        );
        std::thread::yield_now();
    }
}

// Tests must not depend on how much memory the machine running them has free;
// anything that wants the gate closed injects its own probe.
fn pool_at(dir: &Path, capacity: u64, bytes_per_permit: u64) -> Pool {
    let mut pool = Pool::isolated(dir, capacity, bytes_per_permit, SchedulerPriority::Normal);
    // Leases that do not say where they sit count against every gate, which
    // is what the tests that do not care about cgroups expect.
    pool.memory_cgroups = &[];
    pool.cgroup_contains = listed;
    pool
}

/// Membership by the lists alone, for cgroups that exist only in a test.
fn listed(_: &Path, scope: &str, cgroups: &[String], _: Option<crate::util::Stamp>) -> bool {
    cgroups.iter().any(|id| id == scope)
}

/// A reading whose only short figure is `cgroup`'s headroom.
fn cgroup_short(cgroup: &str) -> crate::pressure::Reading {
    crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        limits: vec![
            crate::util::Limit {
                cgroup: None,
                bytes: 50,
            },
            crate::util::Limit {
                cgroup: Some(cgroup.into()),
                bytes: 0,
            },
        ],
        ..Default::default()
    }
}

/// A low-priority pool with the same host independence as `pool_at`.
fn low_pool_at(dir: &Path, capacity: u64) -> Pool {
    let mut pool = pool_at(dir, capacity, 0);
    pool.priority = SchedulerPriority::Low;
    pool
}

fn calibrate_kind(pool: &Pool, kind: &str) {
    let mut ledger = read_ledger(&pool.ledger_path());
    for index in 0..10 {
        let key = match kind {
            "link" => format!("calibration-{index} [link]"),
            "test-binary" => format!("calibration-{index} [test]"),
            _ => format!("calibration-{index} [compile mode]"),
        };
        ledger.memory_windows.insert(key, vec![100, 145, 213, 320]);
    }
    // These fixtures establish only the calibration threshold; keep recorded
    // spread values stable for tests that check exact estimator vectors.
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
}

fn encode_history_map(binary: &str, records: &BTreeMap<u64, TestMeasurement>) -> Vec<u8> {
    let records: Vec<_> = records
        .iter()
        .map(|(hash, measurement)| TestHistoryRecord {
            hash: *hash,
            measurement: *measurement,
        })
        .collect();
    encode_test_history(binary, &records)
}

#[test]
fn capacity_is_enforced_and_released() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 2, 0);

    let first = pool.try_admit(1, None).unwrap().expect("first permit");
    let second = pool.try_admit(1, None).unwrap().expect("second permit");
    assert!(
        pool.try_admit(1, None).unwrap().is_none(),
        "a full pool must refuse"
    );

    drop(first);
    let third = pool.try_admit(1, None).unwrap();
    assert!(third.is_some(), "a released permit frees capacity");
    drop(second);
    drop(third);

    // Not merely unlocked: a released lease leaves no file behind. Windows
    // refuses to delete a file anyone still holds open, so a permit that only
    // unlocked its handle would leave one of these per compilation there --
    // capacity would stay correct and the directory would grow forever.
    let leases: Vec<_> = std::fs::read_dir(directory.path().join(LEASES_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(leases.is_empty(), "released leases are removed: {leases:?}");
}

#[test]
fn leases_never_collide_with_a_name_already_taken() {
    // This test's own counter: the process-wide one is advanced by every test
    // running in parallel, which could hand the stand-in's name to a lease
    // below or skip past it, and then the test would not exercise a collision.
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 0);
    pool.lease_nonce = || NONCE.fetch_add(1, Ordering::Relaxed);
    let leases = directory.path().join(LEASES_DIR);

    let held: Vec<_> = (0..4)
        .map(|_| pool.try_admit(1, None).unwrap().expect("permit"))
        .collect();
    let names: std::collections::BTreeSet<_> = std::fs::read_dir(&leases)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 4, "every live lease has its own file");

    // A pid is unique only inside its namespace, so a name that is merely
    // "pid plus counter" collides between two containers sharing a cache --
    // silently truncating a live holder's record. Stood in for by a lease
    // somebody else holds the lock on, since that is what makes the name
    // genuinely taken: an unlocked file of the same name is a dead holder's,
    // and reclaiming it is correct.
    let taken = NONCE.load(Ordering::Relaxed);
    let squatted = leases.join(format!(
        "{}-{}-{taken}",
        std::process::id(),
        process_token()
    ));
    std::fs::write(&squatted, b"another namespace's lease").unwrap();
    let mut elsewhere = fslock::LockFile::open(&squatted).unwrap();
    assert!(
        elsewhere.try_lock().unwrap(),
        "the stand-in holds its lease"
    );

    let next = pool.try_admit(1, None).unwrap().expect("permit");
    assert_eq!(
        NONCE.load(Ordering::Relaxed),
        taken + 2,
        "the grant tried the taken name and moved on to the next"
    );
    assert!(
        leases
            .join(format!(
                "{}-{}-{}",
                std::process::id(),
                process_token(),
                taken + 1
            ))
            .exists(),
        "the successful retry uses the next nonce"
    );
    assert_eq!(
        std::fs::read(&squatted).unwrap(),
        b"another namespace's lease",
        "a name in use is left exactly as it was found"
    );
    drop(next);
    drop(held);
}

#[test]
fn weights_count_against_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);

    let heavy = pool.try_admit(3, None).unwrap().expect("heavy permit");
    let light = pool.try_admit(1, None).unwrap().expect("last permit");
    assert!(pool.try_admit(1, None).unwrap().is_none());
    drop(heavy);
    assert!(pool.try_admit(3, None).unwrap().is_some());
    drop(light);
}

#[test]
fn a_reservation_charges_cpu_and_memory_separately() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1024);

    let reservation = pool
        .reserve(
            Some(1),
            Some(3 * 1024),
            None,
            None,
            Job::default(),
            &AtomicBool::default(),
        )
        .unwrap()
        .unwrap();
    let cpu_only =
        vector_attempt(&pool, 2, 0).expect("memory reservations leave CPU capacity free");
    assert!(
        vector_attempt(&pool, 1, 2 * 1024).is_none(),
        "memory still has its own limit"
    );
    drop(cpu_only);
    drop(reservation);
    assert!(pool.try_admit(4, None).unwrap().is_some());
}

#[test]
fn a_reservation_requires_a_requested_resource() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1024);

    assert!(
        pool.reserve(
            None,
            None,
            None,
            None,
            Job::default(),
            &AtomicBool::default()
        )
        .is_err()
    );
}

#[test]
fn a_memory_reservation_needs_a_memory_budget() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);

    assert!(
        pool.reserve(
            None,
            Some(1024),
            None,
            None,
            Job::default(),
            &AtomicBool::default()
        )
        .is_err()
    );
}

#[test]
fn blocked_reservations_sleep_and_wake_in_fifo_order() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    static SCANS: AtomicU64 = AtomicU64::new(0);
    const WAITERS: usize = 8;
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().expect("initial lease");
    let (admitted, admissions) = std::sync::mpsc::channel();
    let mut workers = Vec::new();
    for index in 0..WAITERS {
        let dir = directory.path().to_path_buf();
        let admitted = admitted.clone();
        workers.push(std::thread::spawn(move || {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let pool = {
                let mut pool = pool_at(&dir, 1, 0);
                // Disable timed rechecks for the test's life so admission proves
                // the lease-notification wake path rather than elapsed wall time.
                pool.recheck = Some(Duration::from_secs(3600));
                pool.clock = || {
                    SCANS.fetch_add(1, Ordering::Relaxed);
                    crate::pressure::now_ms()
                };
                pool
            };
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let pool = pool_at(&dir, 1, 0);
            let permit = pool
                .reserve(
                    Some(1),
                    None,
                    None,
                    None,
                    Job::default(),
                    &AtomicBool::default(),
                )
                .unwrap()
                .unwrap();
            admitted.send((index, permit)).unwrap();
        }));
        wait_until("the next FIFO reservation to enqueue", || {
            std::fs::read_dir(directory.path().join(WAITERS_DIR))
                .is_ok_and(|entries| entries.count() == index + 1)
        });
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let scans = {
        SCANS.store(0, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        SCANS.load(Ordering::Relaxed)
    };
    drop(held);
    let mut order = Vec::new();
    for _ in 0..WAITERS {
        let (index, permit) = admissions.recv_timeout(Duration::from_secs(10)).unwrap();
        order.push(index);
        drop(permit);
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(order, (0..WAITERS).collect::<Vec<_>>(), "FIFO admission");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        // With timed rechecks disabled, each worker may finish at most its
        // in-flight attempt and the one attempt after creating its Wait before
        // blocking. A spinning waiter scans thousands of times in the window,
        // so this window-independent bound separates spins without timing.
        let max_scans = (2 * WAITERS) as u64;
        assert!(
            scans <= max_scans,
            "blocked reservations spun: {scans} scans (max {max_scans})"
        );
    }
}

#[test]
fn a_waiting_reservation_recovers_a_silently_unlocked_lease() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);
    let mut held = pool.try_admit(1, None).unwrap().expect("initial lease");
    let dir = directory.path().to_path_buf();
    let (admitted, admission) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        admitted
            .send(
                pool_at(&dir, 1, 0)
                    .reserve(
                        Some(1),
                        None,
                        None,
                        None,
                        Job::default(),
                        &AtomicBool::default(),
                    )
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
    });
    wait_until("the reservation to enqueue", || {
        std::fs::read_dir(directory.path().join(WAITERS_DIR))
            .is_ok_and(|entries| entries.count() == 1)
    });
    // No unlink or rename: this is the state a killed lease holder leaves.
    let released = Instant::now();
    drop(held.lock.take());
    let permit = admission.recv_timeout(Duration::from_secs(4)).unwrap();
    assert!(
        released.elapsed() < Duration::from_secs(4),
        "silent release recovery was not bounded"
    );
    drop(permit);
    worker.join().unwrap();
}

#[test]
fn a_foreign_domain_pass_cannot_defer_periodic_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut local = pool_at(directory.path(), 1, 0);
    local.pressure_domain = "local";
    let mut held = local.try_admit(1, None).unwrap().expect("initial lease");
    let resources = Resources {
        cpu: 1,
        memory_bytes: 0,
    };
    let mut state = AdmissionState::new((local.clock)(), Shape::Rigid);
    assert!(
        local
            .try_admit_state(resources, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    let mut foreign = pool_at(directory.path(), 1, 0);
    foreign.pressure_domain = "foreign";
    assert!(foreign.try_admit(1, None).unwrap().is_none());
    // A foreign pass cannot grant this domain. Its stamp must not postpone
    // recovery after a silent lock release (or a local priority change).
    drop(held.lock.take());
    state.periodic = true;
    let permit = local
        .try_admit_state(resources, 1, None, &mut state, None)
        .unwrap();
    assert!(
        permit.is_some(),
        "a foreign-domain pass must not suppress a local recovery scan"
    );
}

#[test]
fn a_build_limit_counts_only_that_builds_leases() {
    let directory = tempfile::tempdir().unwrap();
    let mut other = pool_at(directory.path(), 6, 0);
    other.build = Some(("other".into(), 6));
    let elsewhere = other.try_admit(2, None).unwrap().expect("other build");

    let mut limited = pool_at(directory.path(), 6, 0);
    limited.build = Some(("limited".into(), 2));
    let own = limited
        .try_admit(2, None)
        .unwrap()
        .expect("two permits beside another build");
    assert!(
        limited.try_admit(1, None).unwrap().is_none(),
        "the build cannot exceed its own ceiling even with machine capacity free"
    );

    drop(own);
    assert!(
        limited.try_admit(3, None).unwrap().is_some(),
        "one demand heavier than the build ceiling still makes progress"
    );
    drop(elsewhere);
}

#[test]
fn a_dead_holders_lease_is_reclaimed() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);

    // A lease file nobody holds a lock on is what a killed shim leaves behind.
    let leases = directory.path().join(LEASES_DIR);
    std::fs::create_dir_all(&leases).unwrap();
    let stale = leases.join("999999-0");
    std::fs::write(
        &stale,
        serde_json::to_vec(&Lease {
            name: None,
            mode_key: None,
            version: LEASE_VERSION,
            weight: 1,
            cpu: None,
            memory_bytes: None,
            priority: "normal".into(),
            build_id: None,
            domain: None,
            cgroups: None,
            written: None,
            bytes_per_permit: 0,
            job_id: None,
            job_started_ms: None,
        })
        .unwrap(),
    )
    .unwrap();

    let permit = pool.try_admit(1, None).unwrap();
    assert!(permit.is_some(), "a stale lease must not hold capacity");
    assert!(!stale.exists(), "the stale lease is removed");
}

#[test]
fn a_demand_heavier_than_the_pool_runs_alone_rather_than_never() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 2, 0);

    // Heavier than the whole machine, and gated by a probe that reports no
    // memory at all: it still compiles, alone.
    let mut short = pool_at(directory.path(), 2, 0);
    short.available_memory = || Some(crate::util::Available::host(0));
    let permit = short.try_admit(10, Some(u64::MAX)).unwrap();
    assert!(permit.is_some(), "an oversized demand is admitted alone");
    // And while it runs, nothing else fits.
    assert!(pool.try_admit(1, None).unwrap().is_none());
}

#[test]
fn a_predicted_heavy_compile_does_not_wait_out_the_gate_on_an_idle_machine() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1024;
    let mut pool = pool_at(directory.path(), 4, bytes_per_permit);
    // Short of memory, and nothing running that could give any back.
    pool.available_memory = || Some(crate::util::Available::host(1));
    // Through `plan`, because that is the only weight production ever asks
    // for -- and it clamps to the capacity, so a rule written against
    // heavier-than-capacity weights would never fire for a real compilation.
    pool.record_peak(&ledger_key("enormous", true), bytes_per_permit * 1000, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("enormous", true));
    assert_eq!(
        weight, 4,
        "a clamped weight is what admission actually sees"
    );

    assert!(
        pool.try_admit(weight, predicted).unwrap().is_some(),
        "an idle machine admits it rather than waiting out the gate deadline"
    );
}

#[test]
fn a_prediction_that_exactly_fits_available_memory_is_admitted() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 1024);
    pool.available_memory = || Some(crate::util::Available::host(1024));
    let running = pool.try_admit(1, None).unwrap().expect("first permit");
    let fitting = pool.try_admit(1, Some(1024)).unwrap();
    assert!(fitting.is_some(), "all predicted bytes are available");
    drop(running);
}

#[test]
fn the_memory_gate_defers_predicted_heavy_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 0);
    pool.available_memory = || Some(crate::util::Available::host(1024));

    let running = pool.try_admit(1, None).unwrap().expect("first permit");
    assert!(
        pool.try_admit(2, Some(2048)).unwrap().is_none(),
        "a predicted-heavy job defers while memory is short"
    );
    assert!(
        pool.try_admit(2, Some(512)).unwrap().is_some(),
        "a prediction that fits is admitted"
    );
    assert!(
        pool.try_admit(2, None).unwrap().is_some(),
        "an unpredicted job is not gated"
    );
    drop(running);
}

#[test]
fn a_waiting_normal_request_starts_before_an_older_low_one() {
    let directory = tempfile::tempdir().unwrap();
    let normal = pool_at(directory.path(), 2, 0);
    let low = low_pool_at(directory.path(), 2);
    let first = normal.try_admit(1, None).unwrap().unwrap();
    let second = normal.try_admit(1, None).unwrap().unwrap();
    let mut older = None;
    assert!(low.try_admit_queued(1, None, &mut older).unwrap().is_none());
    let mut newer = None;
    assert!(
        normal
            .try_admit_queued(1, None, &mut newer)
            .unwrap()
            .is_none()
    );
    drop(first);
    // The low request's own pass grants the freed core to the normal one.
    assert!(low.try_admit_queued(1, None, &mut older).unwrap().is_none());
    let admitted = normal
        .try_admit_queued(1, None, &mut newer)
        .unwrap()
        .unwrap();
    drop(second);
    assert!(low.try_admit_queued(1, None, &mut older).unwrap().is_some());
    drop(admitted);
}

#[test]
fn plans_weigh_history_links_and_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1024;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);
    pool.record_peak("heavy", 3500, false).unwrap();
    pool.record_peak("enormous", 1024 * 1024, false).unwrap();

    let (weight, predicted) = pool.plan(&Demand::new("unseen", false));
    assert_eq!((weight, predicted), (1, None));

    let (weight, predicted) = pool.plan(&Demand::new("unseen", true));
    assert_eq!(
        (weight, predicted),
        (LINK_WEIGHT, Some(LINK_WEIGHT * bytes_per_permit)),
        "an unmeasured link starts at the link floor"
    );

    let (weight, predicted) = pool.plan(&Demand::new("heavy", false));
    assert_eq!((weight, predicted), (4, Some(3500)));

    // "heavy" was measured compiling to metadata, and a link of that same
    // crate must not inherit it: `cargo check` and `cargo build` name one
    // crate for two very different workloads, and the metadata-only number
    // is the smaller. Inheriting it retires the link floor with a
    // measurement that was never a link's -- over-admission with a
    // plausible number attached. An unmeasured link keeps the floor.
    let (weight, predicted) = pool.plan(&Demand::new("heavy", true));
    assert_eq!(
        (weight, predicted),
        (LINK_WEIGHT, Some(LINK_WEIGHT * bytes_per_permit)),
        "a metadata-only measurement never speaks for the link beside it"
    );

    // A link measured *as a link* is weighted by what it used, whichever
    // side of the floor that falls on -- above it,
    pool.record_peak(&ledger_key("heavy", true), 9000, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("heavy", true));
    assert_eq!(
        (weight, predicted),
        (8, Some(9000)),
        "a link's own history above the floor wins"
    );
    // and below it, which is the floor being retired rather than raised.
    pool.record_peak(&ledger_key("light-link", true), 700, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("light-link", true));
    assert_eq!(
        (weight, predicted),
        (1, Some(700)),
        "a link's own history below the floor also wins"
    );
    // The two entries are genuinely separate, not one overwriting the other.
    assert_eq!(
        pool.plan(&Demand::new("heavy", false)),
        (4, Some(3500)),
        "the metadata entry survives the link entry beside it"
    );

    let (weight, _) = pool.plan(&Demand::new("enormous", false));
    assert_eq!(weight, 8, "weights clamp to the capacity");

    // Without a memory budget there is no ledger and no prediction; only the
    // static link floor remains.
    let unweighted = pool_at(directory.path(), 8, 0);
    assert_eq!(unweighted.plan(&Demand::new("heavy", false)), (1, None));
    assert_eq!(
        unweighted.plan(&Demand::new("heavy", true)),
        (LINK_WEIGHT, None)
    );
}

/// A test binary is charged for its threads as well as its memory, and never
/// shares a ledger entry with the crate compiled under the same name.
#[test]
fn test_binaries_weigh_their_threads_and_their_own_history() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1000;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);

    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (4, None),
        "an unstated thread count takes half the pool"
    );
    assert_eq!(pool.plan(&Demand::test("suite", Some(3))), (3, None));
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(64))),
        (4, None),
        "an unmeasured suite never reserves more than half the CPU budget"
    );

    // The compile of `suite` measured light and the run measured heavy; each
    // is planned from its own entry.
    pool.record_peak("suite", 1500, false).unwrap();
    pool.record_peak("suite [test, 1 threads]", 6500, false)
        .unwrap();
    assert_eq!(pool.plan(&Demand::new("suite", false)), (2, Some(1500)));
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(1))),
        (7, Some(6500)),
        "memory outweighs a single thread"
    );

    let odd = pool_at(directory.path(), 5, 0);
    assert_eq!(
        odd.plan(&Demand::test("suite", None)),
        (3, None),
        "half an odd pool rounds up"
    );
    assert_eq!(
        pool_at(directory.path(), 1, 0).plan(&Demand::test("suite", Some(0))),
        (1, None),
        "a demand never weighs nothing"
    );
}

/// A test binary's measured core count replaces the guess, is kept per thread
/// setting, and is never lowered by a reading taken on a busier machine.
#[test]
fn test_binaries_are_weighed_by_the_cores_they_were_measured_using() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 0);

    pool.record_cpu("suite [test]", 2).unwrap();
    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (2, None),
        "a measurement replaces half the pool, even without a memory budget"
    );
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(6))),
        (4, None),
        "an unmeasured thread setting has a separate half-pool cold bound"
    );
    assert_eq!(
        pool.plan(&Demand::new("suite", false)),
        (1, None),
        "compilations are not measured for cores"
    );

    pool.record_cpu("suite [test]", 1).unwrap();
    assert_eq!(pool.plan(&Demand::test("suite", None)), (2, None));
    pool.record_cpu("suite [test]", 12).unwrap();
    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (8, None),
        "a higher reading raises it, clamped to the capacity"
    );
}

#[test]
fn cold_test_binary_resources_are_bounded_and_measurements_replace_both_guesses() {
    let directory = tempfile::tempdir().unwrap();
    let share = 6_490_172_799;
    for memory_share in [0, share] {
        let pool = pool_at(directory.path(), 18, memory_share);
        for (threads, cpu) in [
            (None, 9),
            (Some(1), 1),
            (Some(3), 3),
            (Some(18), 9),
            (Some(64), 9),
        ] {
            let demand = Demand::test("cold-case", threads);
            assert_eq!(
                pool.demand_vector(&demand).resources,
                Resources {
                    cpu,
                    memory_bytes: memory_share
                },
                "cold binary with {threads:?} threads and memory share {memory_share}"
            );
        }
    }
    let pool = pool_at(directory.path(), 18, share);
    let measured = Demand::test("measured-case", Some(18));
    pool.record_cpu(&measured.name, 14).unwrap();
    pool.record_peak(&measured.name, 18_448_384, false).unwrap();
    assert_eq!(
        pool.demand_vector(&measured).resources,
        Resources {
            cpu: 14,
            memory_bytes: 18_448_384
        },
        "measured CPU and memory replace the independent cold guesses"
    );
}

#[test]
fn a_cold_test_binary_starts_beside_a_live_compilation() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 18, 6_490_172_799);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let demand = Demand::test("cold-suite", Some(18));
    let plan = pool.demand_vector(&demand);
    let mut state = AdmissionState::new((pool.clock)(), Shape::Rigid);
    let admitted = pool
        .try_admit_state(
            plan.resources,
            plan.weight,
            plan.predicted,
            &mut state,
            Some(&demand),
        )
        .unwrap();
    assert!(
        admitted.is_some(),
        "a cold 18-thread harness must not wait for the entire machine to empty"
    );
    drop((admitted, held));
}

#[test]
fn average_cores_round_to_the_nearest_core() {
    let seconds = Duration::from_secs_f64;
    assert_eq!(average_cores(seconds(0.01), seconds(2.0)), 1);
    assert_eq!(average_cores(seconds(2.8), seconds(2.0)), 1);
    assert_eq!(average_cores(seconds(3.2), seconds(2.0)), 2);
    assert_eq!(average_cores(seconds(15.0), seconds(2.0)), 8);
    assert_eq!(average_cores(seconds(1.0), Duration::ZERO), 1);
}

/// Every test binary is its own crate name, so a cold `cargo test --no-run`
/// never finds a per-crate entry for the link in front of it. What the machine
/// has learned about links in general is what it has to go on instead.
#[test]
fn an_unmeasured_link_is_weighed_by_what_this_machine_s_links_have_cost() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1000;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);

    // A cold key can use the existing profile window from its first sample.
    pool.record_peak(&ledger_key("first", true), 5000, true)
        .unwrap();
    pool.record_peak(&ledger_key("second", true), 4000, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("unseen", true)),
        (5, Some(5000)),
        "any available profile samples supply the cold link fallback"
    );

    // More samples preserve the maximum as the cold-key guess.
    pool.record_peak(&ledger_key("third", true), 3000, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("unseen", true)),
        (5, Some(5000)),
        "an unmeasured link is weighed by the heaviest link this machine made"
    );

    // A link this machine has actually measured still speaks for itself.
    pool.record_peak(&ledger_key("known", true), 1500, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("known", true)),
        (2, Some(1500)),
        "a crate's own calibrated window outranks the machine's"
    );

    // And nothing about this reaches a compilation that never links.
    assert_eq!(pool.plan(&Demand::new("unseen", false)), (1, None));
}

/// The window is what links cost *lately*, so it forgets in order and keeps
/// recording even when the crate's own entry has nothing to learn.
#[test]
fn the_link_window_is_bounded_and_records_every_link() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1000);

    for index in 0..MAX_LINK_SAMPLES + 4 {
        pool.record_peak(&ledger_key("crate", true), 1000 + index as u64, true)
            .unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.link_peaks.len(), MAX_LINK_SAMPLES);
    assert_eq!(
        ledger.link_peaks.first().copied(),
        Some(1000 + 4),
        "the oldest measurements are the ones dropped"
    );

    // A measurement no higher than the crate's recorded peak leaves the entry
    // alone, but the window still saw a link happen.
    let before = read_ledger(&pool.ledger_path()).link_peaks.len();
    pool.record_peak(&ledger_key("crate", true), 1, true)
        .unwrap();
    let after = read_ledger(&pool.ledger_path());
    assert_eq!(after.link_peaks.len(), before);
    assert_eq!(after.link_peaks.last().copied(), Some(1));
    assert_eq!(
        after.crates.get(&ledger_key("crate", true)).copied(),
        Some(1000 + MAX_LINK_SAMPLES as u64 + 3),
        "a lower measurement never shrinks the recorded peak"
    );
}

/// A repeat compilation that teaches the ledger nothing writes nothing: the
/// file is rewritten under a lock, and every crate in a build would otherwise
/// pay for it on every build after the first.
#[test]
fn a_measurement_that_changes_nothing_leaves_the_ledger_alone() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1000);
    pool.record_peak("crate", 4000, false).unwrap();

    let written = || {
        std::fs::metadata(pool.ledger_path())
            .and_then(|metadata| metadata.modified())
            .unwrap()
    };
    let before = written();
    // Coarse filesystem timestamps would hide a rewrite that happened within
    // the same tick, so the check is on the bytes as well.
    let bytes = std::fs::read(pool.ledger_path()).unwrap();
    pool.record_peak("crate", 1000, false).unwrap();
    assert_eq!(std::fs::read(pool.ledger_path()).unwrap(), bytes);
    assert_eq!(written().duration_since(before).unwrap().as_nanos(), 0);

    // A link, though, always has a window entry to add.
    pool.record_peak(&ledger_key("crate", true), 1, true)
        .unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).link_peaks,
        vec![1],
        "a link's measurement lands in the window even when it teaches the entry nothing"
    );
}

#[test]
fn the_ledger_only_remembers_what_matters_and_never_shrinks_a_peak() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1000);

    // Under one permit's worth of memory: not worth a ledger entry.
    assert_eq!(ledger_peak(900, false, false, true, 1000), None);
    // Over it: recorded as measured.
    assert_eq!(ledger_peak(1500, false, false, true, 1000), Some(1500));
    // A link that succeeded is recorded even light, because that is what
    // retires its floor.
    assert_eq!(ledger_peak(900, false, true, true, 1000), Some(900));

    pool.record_peak("crate", 1500, false).unwrap();
    pool.record_peak("crate", 1200, false).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).crates.get("crate"),
        Some(&1500),
        "a lower later measurement never shrinks the recorded peak"
    );

    let garbage = pool.ledger_path();
    std::fs::write(&garbage, b"not json").unwrap();
    assert!(read_ledger(&garbage).crates.is_empty());
    pool.record_peak("crate", 1500, false).unwrap();
    assert_eq!(read_ledger(&garbage).crates.get("crate"), Some(&1500));
}

#[test]
fn an_oom_kill_escalates_past_what_was_measured() {
    // The killer stopped it at 1500; the record says it needs more than that.
    assert_eq!(ledger_peak(1500, true, false, false, 1000), Some(3000));
    // Even a tiny measurement escalates past one permit, so the weight rises.
    assert_eq!(ledger_peak(10, true, false, false, 1000), Some(1001));
    // A killed link escalates too, rather than recording what it reached.
    assert_eq!(ledger_peak(1500, true, true, false, 1000), Some(3000));
}

#[test]
fn a_link_that_never_reached_the_linker_cannot_cheapen_the_ones_that_do() {
    // Whether an invocation links is its crate type, not its outcome: a
    // binary that dies in type checking is a "link" that never ran one. Its
    // small peak must not retire the floor -- machine-wide, for every later
    // build sharing the cache -- on the strength of a compilation that never
    // did the expensive thing.
    assert_eq!(
        ledger_peak(900, false, true, false, 1000),
        None,
        "a failed link records nothing it could later be admitted on"
    );
    // The failure can still say something is heavy, which is the direction
    // that keeps a link that died reaching for memory from repeating itself.
    assert_eq!(ledger_peak(4000, false, true, false, 1000), Some(4000));
    // And the successful link of the same shape still retires its floor.
    assert_eq!(ledger_peak(900, false, true, true, 1000), Some(900));
}

#[test]
fn the_ledger_drops_its_smallest_entries_at_the_cap() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1);

    for index in 0..MAX_LEDGER_ENTRIES + 10 {
        pool.record_peak(&format!("crate-{index}"), 100 + index as u64, false)
            .unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates.len(), MAX_LEDGER_ENTRIES);
    assert!(
        !ledger.crates.contains_key("crate-0"),
        "the smallest entries go first"
    );
    let largest = format!("crate-{}", MAX_LEDGER_ENTRIES + 9);
    assert!(ledger.crates.contains_key(&largest));
}

#[cfg(target_os = "linux")]
#[test]
fn a_flight_leaves_its_prediction_for_the_next_build() {
    let directory = tempfile::tempdir().unwrap();

    let first = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert!(!first.waited(), "an empty pool has nothing to wait on");
    assert_eq!(first.inherited(), None, "nothing was left before");
    first.leave("the prediction");
    drop(first);

    let second = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert!(!second.waited(), "the first flight released its lock");
    assert_eq!(
        second.inherited(),
        Some("the prediction"),
        "what a flight leaves outlives it"
    );
}

#[test]
fn a_waiter_wakes_to_what_its_holder_left() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path().to_path_buf();

    let holder = flight_at(&dir, "rustc", "abc123").unwrap();
    holder.leave("previous prediction");
    let blocked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiter_blocked = blocked.clone();
    let waiter = std::thread::spawn(move || {
        flight_at_inner(
            &dir,
            "rustc",
            "abc123",
            "crate",
            FlightWait::default(),
            || {
                waiter_blocked.store(true, Ordering::Release);
            },
            |_| {},
        )
        .unwrap()
    });
    wait_until(
        "the second flight to find the first flight's lock held",
        || blocked.load(Ordering::Acquire),
    );
    holder.leave("freshly published");
    drop(holder);

    let waiter = waiter.join().unwrap();
    assert!(waiter.waited(), "the second flight blocked on the first");
    assert_eq!(waiter.inherited(), Some("freshly published"));
    assert!(waiter.published_while_waiting());
}

#[test]
fn a_record_that_does_not_describe_this_flight_is_not_inherited() {
    let directory = tempfile::tempdir().unwrap();

    let holder = flight_at(directory.path(), "rustc", "abc123").unwrap();
    holder.leave("a rustc prediction");
    drop(holder);

    // Same file name could never collide across these, but the record itself
    // must also say what it is: a version bump or a corrupt write reads as
    // nothing rather than as a prediction.
    let other = flight_at(directory.path(), "cc", "abc123").unwrap();
    assert_eq!(other.inherited(), None);
    drop(other);

    let path = directory
        .path()
        .join(INFLIGHT_DIR)
        .join("rustc-abc123.prediction");
    std::fs::write(&path, b"not json").unwrap();
    let corrupt = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert_eq!(corrupt.inherited(), None, "garbage reads as nothing");
}

#[test]
fn the_sweep_keeps_fresh_and_held_flights_and_drops_the_rest() {
    let cache = tempfile::tempdir().unwrap();
    let scheduler = cache.path().join(SCHEDULER_DIR);
    let inflight = scheduler.join(INFLIGHT_DIR);

    let old = flight_at(&scheduler, "rustc", "old").unwrap();
    old.leave("stale");
    drop(old);
    let fresh = flight_at(&scheduler, "rustc", "fresh").unwrap();
    fresh.leave("current");
    drop(fresh);
    let held = flight_at(&scheduler, "rustc", "held").unwrap();

    let backdate = |name: &str| {
        let ancient = std::time::SystemTime::now() - FLIGHT_MAX_AGE - Duration::from_secs(60);
        for path in [
            inflight.join(name),
            inflight.join(format!("{name}.prediction")),
            inflight.join(format!("{name}.attempt")),
        ] {
            if path.exists() {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(ancient)
                    .unwrap();
            }
        }
    };
    backdate("rustc-old");
    backdate("rustc-held");

    prune_flights(cache.path());

    assert!(!inflight.join("rustc-old").exists(), "stale flights go");
    assert!(!inflight.join("rustc-old.prediction").exists());
    assert!(!inflight.join("rustc-old.attempt").exists());
    assert!(inflight.join("rustc-fresh").exists(), "fresh flights stay");
    assert!(inflight.join("rustc-fresh.prediction").exists());
    assert!(
        inflight.join("rustc-held").exists(),
        "a lock that cannot be taken is a live compilation, whatever its age"
    );
    drop(held);
}

/// Set in the child that holds a flight until it is killed, to its pool dir.
const HOLD_FLIGHT_ENV: &str = "MBX_TEST_HOLD_FLIGHT";

#[test]
fn a_flight_whose_holder_was_killed_before_publishing_is_reclaimed() {
    use std::io::BufRead as _;
    if let Some(scheduler) = std::env::var_os(HOLD_FLIGHT_ENV) {
        let _flight = flight_at(Path::new(&scheduler), "rustc", "killed").unwrap();
        // On stderr, which the harness leaves alone.
        eprintln!("joined");
        // Held until the parent kills this process.
        let _ = std::io::stdin().read_line(&mut String::new());
        return;
    }

    let cache = tempfile::tempdir().unwrap();
    let scheduler = cache.path().join(SCHEDULER_DIR);
    let inflight = scheduler.join(INFLIGHT_DIR);
    let lock = inflight.join("rustc-killed");
    let attempt = inflight.join("rustc-killed.attempt");
    // A compiler joins its flight from its own process and is killed before
    // it publishes a prediction: what an OOM kill or a cancelled CI job
    // leaves.
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "scheduler::tests::a_flight_whose_holder_was_killed_before_publishing_is_reclaimed",
            "--exact",
            "--nocapture",
        ])
        .env(HOLD_FLIGHT_ENV, &scheduler)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = std::io::BufReader::new(holder.stderr.take().unwrap());
    assert!(
        stderr
            .lines()
            .any(|line| line.is_ok_and(|line| line == "joined")),
        "the holder never joined its flight"
    );
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(lock.exists() && attempt.exists());
    assert!(!inflight.join("rustc-killed.prediction").exists());

    // Within the hour its holder may still be compiling after releasing the
    // lock, so the sweep leaves it.
    prune_flights(cache.path());
    assert!(lock.exists(), "a fresh unpublished flight stays");

    let past_the_hour = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    backdate(&lock, past_the_hour);
    backdate(&attempt, past_the_hour);
    prune_flights(cache.path());
    assert!(
        !lock.exists(),
        "an unheld flight that never published holds nothing worth keeping"
    );
    assert!(!attempt.exists());
}

/// A background collector removes 200 unused flights, 600 files, at no more
/// than 200 unlinks a second after the first second's burst, so the sweep
/// takes at least two seconds where the collector's own pace takes a few
/// milliseconds.
#[test]
fn a_paced_flight_sweep_keeps_to_two_hundred_unlinks_a_second() {
    let cache = tempfile::tempdir().unwrap();
    let inflight = cache.path().join(SCHEDULER_DIR).join(INFLIGHT_DIR);
    std::fs::create_dir_all(&inflight).unwrap();
    let unused = std::time::SystemTime::now() - FLIGHT_MAX_AGE - Duration::from_secs(60);
    for index in 0..200 {
        let lock = inflight.join(format!("rustc-{index}"));
        for path in [record_path(&lock), attempt_path(&lock), lock] {
            std::fs::write(&path, b"").unwrap();
            backdate(&path, unused);
        }
    }

    let started = Instant::now();
    let _paced = crate::store::unlink_pace::pace();
    prune_flights(cache.path());
    let elapsed = started.elapsed();

    assert_eq!(
        std::fs::read_dir(&inflight).unwrap().count(),
        0,
        "every unused flight went"
    );
    // The 600th unlink is due 2.995 s after the pace was armed and goes a
    // second early, inside the burst: at 1.995 s.
    assert!(
        elapsed >= Duration::from_millis(1_990),
        "600 unlinks at 200 a second after a one-second burst took {elapsed:?}"
    );
}

/// A flight's lock, prediction and attempt, each last changed that long ago;
/// `None` leaves the file out.
fn flight_files(cache: &Path, name: &str, ages: [Option<Duration>; 3]) -> [PathBuf; 3] {
    let inflight = cache.join(SCHEDULER_DIR).join(INFLIGHT_DIR);
    std::fs::create_dir_all(&inflight).unwrap();
    let lock = inflight.join(name);
    let files = [lock.clone(), record_path(&lock), attempt_path(&lock)];
    for (path, age) in files.iter().zip(ages) {
        if let Some(age) = age {
            std::fs::write(path, b"").unwrap();
            backdate(path, std::time::SystemTime::now() - age);
        }
    }
    files
}

/// The flight files `sweep` looked up.
fn flight_lookups(sweep: impl FnOnce()) -> std::collections::BTreeSet<PathBuf> {
    FLIGHT_LOOKUPS.with(|lookups| lookups.borrow_mut().clear());
    sweep();
    FLIGHT_LOOKUPS.with(|lookups| std::mem::take(&mut *lookups.borrow_mut()))
}

const MINUTE: Duration = Duration::from_secs(60);

#[test]
fn the_sweep_keeps_a_flight_used_within_the_hour_by_its_lock_alone() {
    let cache = tempfile::tempdir().unwrap();
    let flights = (0..50)
        .map(|index| flight_files(cache.path(), &format!("rustc-{index}"), [Some(MINUTE); 3]))
        .collect::<Vec<_>>();

    let looked_up = flight_lookups(|| prune_flights(cache.path()));

    let locks = flights.iter().map(|[lock, ..]| lock.clone()).collect();
    assert_eq!(looked_up, locks, "one lookup decides a flight in use");
    assert!(flights.iter().flatten().all(|file| file.exists()));
}

#[test]
fn the_sweep_keeps_a_published_flight_idle_for_days_by_its_lock_and_prediction() {
    let cache = tempfile::tempdir().unwrap();
    let day = Some(Duration::from_secs(24 * 60 * 60));
    let files = flight_files(cache.path(), "rustc-idle", [day; 3]);

    let looked_up = flight_lookups(|| prune_flights(cache.path()));

    assert_eq!(looked_up, files[..2].iter().cloned().collect());
    assert!(files.iter().all(|file| file.exists()));
}

#[test]
fn the_sweep_takes_a_flight_only_past_its_limit() {
    let week = FLIGHT_MAX_AGE;
    let hour = UNPUBLISHED_FLIGHT_MAX_AGE;
    let within = |limit: Duration| Some(limit - MINUTE);
    let past = |limit: Duration| Some(limit + MINUTE);
    // The lock, the prediction and the attempt; whether the flight stays.
    let cases = [
        ([within(week), within(week), within(week)], true),
        ([past(week), past(week), past(week)], false),
        ([past(week), within(week), past(week)], true),
        ([past(week), past(week), within(week)], true),
        ([past(week), past(week), None], false),
        ([within(hour), None, within(hour)], true),
        ([past(hour), None, past(hour)], false),
        ([past(hour), None, within(hour)], true),
        ([within(hour), None, None], true),
        ([past(hour), None, None], false),
        // Left by an interrupted sweep, with no lock.
        ([None, past(week), past(week)], false),
        ([None, within(week), within(week)], true),
        ([None, past(hour), past(hour)], true),
    ];
    for (ages, stays) in cases {
        let cache = tempfile::tempdir().unwrap();
        let files = flight_files(cache.path(), "rustc-flight", ages);
        prune_flights(cache.path());
        for (file, age) in files.iter().zip(ages) {
            assert_eq!(file.exists(), stays && age.is_some(), "{ages:?} {file:?}");
        }
    }
}

#[test]
fn a_flight_used_while_the_sweep_takes_its_lock_stays() {
    let stale = Some(FLIGHT_MAX_AGE + MINUTE);
    let idle = Some(UNPUBLISHED_FLIGHT_MAX_AGE + MINUTE);
    // What the sweep listed, and the sidecar a compilation that released the
    // lock early then writes: its prediction, or its next attempt.
    let cases = [
        ([stale, stale, stale], 1),
        ([stale, stale, stale], 2),
        ([idle, None, idle], 1),
        ([idle, None, idle], 2),
        ([idle, None, None], 1),
    ];
    for (ages, written) in cases {
        let cache = tempfile::tempdir().unwrap();
        let files = flight_files(cache.path(), "rustc-raced", ages);
        prune_flights_with(cache.path(), |lock| {
            assert_eq!(lock, files[0]);
            std::fs::write(&files[written], b"fresh").unwrap();
        });
        assert!(files[0].exists(), "{ages:?}: the flight was just used");
        assert_eq!(std::fs::read(&files[written]).unwrap(), b"fresh");
        for (file, age) in files.iter().zip(ages) {
            assert!(file.exists() || age.is_none(), "{ages:?} {file:?}");
        }
    }
}

#[test]
fn an_oversized_payload_is_not_left_behind() {
    let directory = tempfile::tempdir().unwrap();

    let holder = flight_at(directory.path(), "rustc", "abc123").unwrap();
    holder.leave(&"x".repeat(MAX_FLIGHT_PAYLOAD + 1));
    drop(holder);

    let next = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert_eq!(next.inherited(), None);
}

#[test]
fn session_environment_states_off_explicitly() {
    let config = crate::config::Config::for_test(Path::new("/cache"));
    assert_eq!(
        session_environment_with_jobs(&config, None),
        vec![(SCHED_DIR_ENV.to_string(), String::new())]
    );

    let mut config = crate::config::Config::for_test(Path::new("/cache"));
    config.scheduler.enabled = true;
    config.scheduler.cpus = 8;
    config.scheduler.reserve_cpus = 2;
    config.scheduler.memory_bytes = Some(8000);
    config.scheduler.job_id = Some("job-99".into());
    let environment = session_environment_with_jobs(&config, None);
    let value = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    };
    assert_eq!(
        value(SCHED_DIR_ENV),
        Path::new("/cache").join("scheduler").to_str().unwrap()
    );
    // One share is the local memory ceiling over the local CPUs, both after
    // the reserve; the pool itself keeps the configured size.
    let local = 6.min(local_cpus(2));
    assert_eq!(value(SCHED_SLOTS_ENV), "6");
    assert_eq!(value(SCHED_SLOT_BYTES_ENV), (8000 / local).to_string());
    assert_eq!(value(SCHED_MEMORY_DEFAULT_ENV), "0");
    assert_eq!(value(SCHED_PRIORITY_ENV), "normal");
    assert_eq!(value(SCHED_JOB_ID_ENV), "job-99");
    assert!(!value(SCHED_BUILD_ID_ENV).is_empty());
    assert_eq!(value(SCHED_BUILD_SLOTS_ENV), local.to_string());

    let environment = session_environment_with_jobs(&config, Some(3));
    let value = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    };
    assert_eq!(value(SCHED_SLOTS_ENV), "6", "the machine pool stays global");
    assert_eq!(value(SCHED_SLOT_BYTES_ENV), (8000 / local).to_string());
    assert_eq!(value(SCHED_BUILD_SLOTS_ENV), 3.min(local).to_string());
}

#[test]
fn pressure_blocks_unknown_demands_but_keeps_idle_progress() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, 100);
    pool.pressure = true;
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    };
    let first = pool.try_admit(1, None).unwrap().unwrap();
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // Even a demand with no history, or an expired prediction gate, waits.
    CLOCK.store(2_000, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    drop(first);
    let first = pool.try_admit(1, None).unwrap().unwrap();
    pool.pressure = false;
    let second = pool.try_admit(1, None).unwrap().unwrap();
    drop((first, second));
}

#[test]
fn recovery_spaces_admissions_and_probe_failure_fails_open() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 8, 100);
    pool.pressure = true;
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    };
    let first = pool.try_admit(1, None).unwrap().unwrap();
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(50),
        ..Default::default()
    };
    for now in (2_000..7_000).step_by(500) {
        CLOCK.store(now, Ordering::SeqCst);
        assert!(pool.try_admit(1, None).unwrap().is_none());
    }
    CLOCK.store(7_000, Ordering::SeqCst);
    let second = pool.try_admit(1, None).unwrap().unwrap();
    assert!(pool.try_admit(1, None).unwrap().is_none());
    CLOCK.store(7_500, Ordering::SeqCst);
    let third = pool.try_admit(1, None).unwrap().unwrap();
    pool.pressure_probe = Default::default;
    CLOCK.store(8_000, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop((first, second, third));
}

#[test]
fn containers_sharing_a_pool_are_gated_by_their_own_pressure() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    fn container(counter: u64) -> crate::pressure::Reading {
        crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            // The same pathname names a different cgroup in each container.
            stalls: [("/sys/fs/cgroup/memory.pressure".into(), counter)].into(),
            ..Default::default()
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let container_pool = |domain, probe| {
        let mut pool = pool_at(directory.path(), 64, 100);
        pool.pressure = true;
        pool.pressure_domain = domain;
        pool.pressure_probe = probe;
        pool.clock = || CLOCK.load(Ordering::SeqCst);
        pool
    };
    // Three idle containers whose stall counters never move, as in the
    // reported build, plus one that is genuinely short of memory.
    let idle = [
        container_pool("one", || container(21_764_622)),
        container_pool("two", || container(200_000_000)),
        container_pool("three", || container(393_795_795)),
    ];
    let short = container_pool("short", || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    });
    let held = short
        .try_admit(1, None)
        .unwrap()
        .expect("an idle pool admits");
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(short.try_admit(1, None).unwrap().is_none());
    for (step, now) in (2_000..60_000).step_by(500).enumerate() {
        CLOCK.store(now, Ordering::SeqCst);
        let permit = idle[step % 3].try_admit(1, None).unwrap();
        assert!(
            permit.is_some(),
            "another container's pressure gated this one"
        );
        assert!(short.try_admit(1, None).unwrap().is_none());
    }
    drop(held);
}

/// A pool in its own container, sitting in `cgroups`, whose pressure lives in
/// `domain` and is read by `probe`.
fn container_pool(
    directory: &Path,
    domain: &'static str,
    cgroups: &'static [String],
    probe: fn() -> crate::pressure::Reading,
    clock: fn() -> u64,
) -> Pool {
    let mut pool = pool_at(directory, 64, 100);
    pool.pressure = true;
    pool.pressure_domain = domain;
    pool.memory_cgroups = cgroups;
    pool.pressure_probe = probe;
    pool.clock = clock;
    pool
}

fn cgroups(ids: &[&str]) -> &'static [String] {
    Box::leak(ids.iter().map(|id| id.to_string()).collect())
}

/// Latch `pool`'s pressure without admitting anything.
fn latch_pressure(pool: &Pool, start: u64) {
    let state = crate::pressure::domain_state(&pool.dir, pool.pressure_domain);
    for now in [start, start + 500] {
        let state = crate::pressure::sample(&state, now, pool.pressure_probe).unwrap();
        assert!(state.pressured || now == start);
    }
}

#[test]
fn a_container_short_of_its_own_memory_waits_only_for_its_own_compilations() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let clock = || CLOCK.load(Ordering::SeqCst);
    let directory = tempfile::tempdir().unwrap();
    let other = container_pool(
        directory.path(),
        "other",
        cgroups(&["0:1", "0:20"]),
        || crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            ..Default::default()
        },
        clock,
    );
    // At its own limit: the container's cgroup, not the host, is short.
    let short = container_pool(
        directory.path(),
        "short",
        cgroups(&["0:1", "0:30"]),
        || cgroup_short("0:30"),
        clock,
    );
    let elsewhere = other.try_admit(1, None).unwrap().expect("healthy");
    latch_pressure(&short, 1_000);
    CLOCK.store(1_500, Ordering::SeqCst);
    // Another container's compilation returns nothing to this one, so it
    // does not hold this container's admissions closed.
    let first = short.try_admit(1, None).unwrap();
    assert!(first.is_some(), "another container's work gated this one");
    // Its own compilation does: this container runs one at a time.
    for now in [2_000, 2_500] {
        CLOCK.store(now, Ordering::SeqCst);
        assert!(short.try_admit(1, None).unwrap().is_none());
    }
    drop(first);
    CLOCK.store(3_000, Ordering::SeqCst);
    let second = short.try_admit(1, None).unwrap();
    assert!(second.is_some(), "a finished compilation lets the next run");
    drop((second, elsewhere));
}

#[test]
fn a_lease_follows_its_compiler_into_a_supervised_cgroup() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 100);
    pool.memory_cgroups = cgroups(&["0:1"]);
    let earlier = pool.try_admit(1, None).unwrap().unwrap();
    let compiler = pool.try_admit(1, None).unwrap().unwrap();
    pool.relocate_lease(Some("0:9"));
    let read = |permit: &Permit| {
        serde_json::from_slice::<Lease>(&std::fs::read(&permit.path).unwrap())
            .unwrap()
            .cgroups
    };
    // Only the lease for the compiler just launched moves.
    assert_eq!(read(&compiler), Some(vec!["0:9".to_string()]));
    assert_eq!(read(&earlier), Some(vec!["0:1".to_string()]));
    // A finished supervised compiler puts the lease back for a retry.
    pool.relocate_lease(None);
    assert_eq!(read(&compiler), Some(vec!["0:1".to_string()]));
    drop((earlier, compiler));
}

#[test]
fn a_host_short_of_memory_or_an_unplaced_lease_still_gates_every_container() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let clock = || CLOCK.load(Ordering::SeqCst);
    let healthy = || crate::pressure::Reading {
        total: Some(100),
        available: Some(50),
        ..Default::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let other = container_pool(
        directory.path(),
        "other",
        cgroups(&["0:20"]),
        healthy,
        clock,
    );
    // The host's own figure is the smaller one, so every compilation on the
    // machine holds memory this container is short of.
    let host_short = container_pool(
        directory.path(),
        "host-short",
        cgroups(&["0:30"]),
        || crate::pressure::Reading {
            total: Some(100),
            available: Some(0),
            ..Default::default()
        },
        clock,
    );
    let elsewhere = other.try_admit(1, None).unwrap().expect("healthy");
    latch_pressure(&host_short, 1_000);
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(host_short.try_admit(1, None).unwrap().is_none());
    drop(elsewhere);

    // A lease that does not say where it sits, as older wrappers write, may
    // be inside the cgroup that is short.
    let unplaced = container_pool(directory.path(), "unplaced", &[], healthy, clock);
    let unplaced = unplaced.try_admit(1, None).unwrap().expect("healthy");
    let short = container_pool(
        directory.path(),
        "short",
        cgroups(&["0:40"]),
        || cgroup_short("0:40"),
        clock,
    );
    latch_pressure(&short, 1_000);
    assert!(short.try_admit(1, None).unwrap().is_none());
    drop(unplaced);
    assert!(short.try_admit(1, None).unwrap().is_some());
}

#[test]
fn the_available_memory_gate_waits_only_for_compilations_holding_the_short_memory() {
    let directory = tempfile::tempdir().unwrap();
    let mut other = pool_at(directory.path(), 64, 100);
    other.memory_cgroups = cgroups(&["0:20"]);
    let elsewhere = other.try_admit(1, None).unwrap().unwrap();
    let mut short = pool_at(directory.path(), 64, 100);
    short.memory_cgroups = cgroups(&["0:30"]);
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![
                crate::util::Limit {
                    cgroup: None,
                    bytes: 1_000,
                },
                crate::util::Limit {
                    cgroup: Some("0:30".into()),
                    bytes: 0,
                },
            ],
        })
    };
    let first = short.try_admit(1, Some(100)).unwrap();
    assert!(first.is_some(), "another container's work gated this one");
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    // A sibling under a parent cgroup that is also too small counts.
    drop(first);
    let mut sibling = pool_at(directory.path(), 64, 100);
    sibling.memory_cgroups = cgroups(&["0:31", "0:10"]);
    let beside = sibling.try_admit(1, None).unwrap().unwrap();
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![
                crate::util::Limit {
                    cgroup: Some("0:30".into()),
                    bytes: 0,
                },
                crate::util::Limit {
                    cgroup: Some("0:10".into()),
                    bytes: 50,
                },
            ],
        })
    };
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(beside);
    // Short on the host's figure, the other container's work counts too.
    short.available_memory = || Some(crate::util::Available::host(0));
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(elsewhere);
}

#[test]
fn an_incompletely_identified_lease_gates_available_memory_in_every_container() {
    let directory = tempfile::tempdir().unwrap();
    let mut unidentified = pool_at(directory.path(), 64, 100);
    // Failed cgroup metadata collection produces no IDs, never a partial list.
    unidentified.memory_cgroups = &[];
    let compiler = unidentified.try_admit(1, None).unwrap().unwrap();
    let lease: Lease = serde_json::from_slice(&std::fs::read(&compiler.path).unwrap()).unwrap();
    assert!(lease.cgroups.is_none());

    let mut short = pool_at(directory.path(), 64, 100);
    short.memory_cgroups = cgroups(&["0:30"]);
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![crate::util::Limit {
                cgroup: Some("0:30".into()),
                bytes: 0,
            }],
        })
    };
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(compiler);
    assert!(short.try_admit(1, Some(100)).unwrap().is_some());
}

#[test]
fn an_oversized_idle_grant_spaces_the_next_pools_admission() {
    let directory = tempfile::tempdir().unwrap();
    let mut low = pool_at(directory.path(), 4, 100);
    low.pressure = true;
    low.priority = SchedulerPriority::Low;
    low.clock = || 7_000;
    // Establish a recovered state without granting a compilation in the ramp.
    let state = crate::pressure::domain_state(directory.path(), low.pressure_domain);
    crate::pressure::sample(&state, 1_000, || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    })
    .unwrap();
    crate::pressure::sample(&state, 1_500, || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    })
    .unwrap();
    for now in (2_000..=7_000).step_by(500) {
        crate::pressure::sample(&state, now, || crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            ..Default::default()
        })
        .unwrap();
    }
    let first = low.try_admit(4, None).unwrap().unwrap();
    let mut wider = pool_at(directory.path(), 8, 100);
    wider.pressure = true;
    wider.clock = || 7_000;
    assert!(wider.try_admit(1, None).unwrap().is_none());
    drop(first);
}

#[test]
fn frozen_work_has_admission_priority_until_its_heartbeat_expires() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 100);
    pool.pressure = true;
    pool.pressure_probe = Default::default;
    pool.clock = || 1_000;
    let first = pool.try_admit(1, None).unwrap().unwrap();
    let pending = directory.path().join("suspended");
    std::fs::create_dir(&pending).unwrap();
    std::fs::write(pending.join("generation"), "1000").unwrap();
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // A dead supervisor cannot hold admissions closed indefinitely.
    pool.clock = || 4_000;
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(first);
}

#[test]
fn link_profile_separates_release_from_dev_links() {
    let args = |flags: &[&str]| -> Vec<std::ffi::OsString> {
        flags.iter().map(std::ffi::OsString::from).collect()
    };
    let release = args(&["-C", "opt-level=3", "-C", "lto", "-C", "codegen-units=1"]);
    let dev = args(&["-C", "debuginfo=0", "-C", "opt-level=0"]);
    let release_demand = Demand::new("fallow", true).with_link_profile(&release);
    let dev_demand = Demand::new("fallow", true).with_link_profile(&dev);
    assert_ne!(
        ledger_key(&release_demand.name, true),
        ledger_key(&dev_demand.name, true)
    );

    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1024);
    pool.record_peak(&ledger_key(&release_demand.name, true), 10_000_000, true)
        .unwrap();
    let (_, predicted) = pool.plan(&dev_demand);
    assert_ne!(
        predicted,
        Some(10_000_000),
        "a release peak must not charge a dev link"
    );
    let (_, predicted) = pool.plan(&release_demand);
    // Before link calibration, the window peak is the warmup cap.
    assert_eq!(predicted, Some(10_000_000));

    // Spelled `-Clto=fat` or as separate arguments, the profile is the same;
    // non-links are untouched.
    assert_eq!(
        link_profile(&args(&["-Clto=fat", "-Copt-level=3", "-Ccodegen-units=1"])),
        link_profile(&release)
    );
    assert_eq!(
        Demand::new("lib", false).with_link_profile(&release).name,
        "lib"
    );
}

#[test]
fn link_profile_reads_every_spelling_and_keeps_windows_apart() {
    let args = |flags: &[&str]| -> Vec<std::ffi::OsString> {
        flags.iter().map(std::ffi::OsString::from).collect()
    };
    assert_eq!(
        link_profile(&args(&["-O"])),
        link_profile(&args(&["-C", "opt-level=3"]))
    );
    assert_eq!(
        link_profile(&args(&["--codegen=lto", "--codegen", "codegen-units=1"])),
        link_profile(&args(&["-Clto", "-Ccodegen-units=1"]))
    );
    assert_ne!(
        link_profile(&args(&[])),
        link_profile(&args(&["-C", "lto=off"])),
        "an absent lto setting is not an explicit off"
    );

    // Three release links must not make a never-measured dev link
    // inherit a release-sized prediction.
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1024);
    let release = Demand::new("bin", true).with_link_profile(&args(&["-Clto", "-Copt-level=3"]));
    for _ in 0..3 {
        pool.record_link_peak(
            &ledger_key(&release.name, true),
            1_000_000,
            true,
            release.profile.as_deref(),
        )
        .unwrap();
    }
    let dev = Demand::new("bin", true).with_link_profile(&args(&["-Copt-level=0"]));
    let (_, predicted) = pool.plan(&dev);
    assert_eq!(predicted, Some(LINK_WEIGHT * 1024));
    let (_, predicted) = pool.plan(&release);
    assert!(predicted.unwrap() >= 1_000_000);
}

#[test]
fn nextest_history_only_raises_measurements() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "project/package::integration";
    pool.record_test_history(binary, "test_a", Some(20), Some(2))
        .unwrap();
    pool.record_test_history(binary, "test_a", Some(10), Some(1))
        .unwrap();
    let path = test_history_path(&directory.path().join(TEST_HISTORY_DIR), binary);
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        TEST_HISTORY_HEADER_LEN + TEST_HISTORY_RECORD_LEN
    );

    pool.record_test_history(binary, "test_a", Some(25), Some(3))
        .unwrap();
    let records = read_test_history_records(&path, binary);
    assert_eq!(
        records
            .iter()
            .find(|record| record.hash == test_history_hash("test_a"))
            .map(|record| record.measurement),
        Some(TestMeasurement {
            peak: Some(25),
            cores: Some(3),
        })
    );
}

#[test]
fn nextest_history_binary_search_finds_first_last_and_missing_records() {
    let directory = tempfile::tempdir().unwrap();
    for count in [1, 2, 512] {
        let binary = format!("project/package-{count}");
        let names: Vec<_> = (0..count).map(|index| format!("test_{index}")).collect();
        let mut records = BTreeMap::new();
        for (index, name) in names.iter().enumerate() {
            records.insert(
                test_history_hash(name),
                TestMeasurement {
                    peak: Some(index as u64 + 10),
                    cores: Some(index as u64 % 8 + 1),
                },
            );
        }
        assert_eq!(records.len(), count);
        let path = test_history_path(directory.path(), &binary);
        std::fs::write(&path, encode_history_map(&binary, &records)).unwrap();

        let mut ordered: Vec<_> = names
            .iter()
            .map(|name| (test_history_hash(name), name.as_str()))
            .collect();
        ordered.sort_unstable_by_key(|(hash, _)| *hash);
        for (_, name) in [ordered[0], ordered[count - 1]] {
            let lookup = lookup_test_history(&path, &binary, name);
            assert_eq!(lookup.test, Some(records[&test_history_hash(name)]));
            assert_eq!(lookup.header.count, count as u64);
        }
        let missing = "not-in-this-file";
        assert!(!records.contains_key(&test_history_hash(missing)));
        assert_eq!(
            lookup_test_history(&path, &binary, missing).test,
            None,
            "missing hash in {count}-record file"
        );
    }
}

#[test]
fn nextest_plan_uses_header_maxima_for_a_new_test() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "project/bin";
    pool.record_test_history(binary, "heavy", Some(450), Some(3))
        .unwrap();
    pool.record_test_history(binary, "small", Some(100), Some(1))
        .unwrap();

    let new_test = Demand::nextest(binary, "new");
    assert_eq!(pool.plan(&new_test), (5, Some(450)));
    assert_eq!(
        new_test.per_test.as_ref().unwrap().known.get(),
        Some(TestMeasurement::default()),
        "a missing test keeps its own measurement unknown"
    );
}

#[test]
fn nextest_history_rejects_bad_headers_and_ignores_partial_tail() {
    let directory = tempfile::tempdir().unwrap();
    let binary = "binary-a";
    let path = test_history_path(directory.path(), binary);
    let records = BTreeMap::from([
        (
            test_history_hash("first"),
            TestMeasurement {
                peak: Some(12),
                cores: Some(2),
            },
        ),
        (
            test_history_hash("last"),
            TestMeasurement {
                peak: Some(42),
                cores: Some(4),
            },
        ),
    ]);
    let bytes = encode_history_map(binary, &records);

    std::fs::write(&path, []).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);
    std::fs::write(&path, &bytes[..17]).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);

    let mut bad_magic = bytes.clone();
    bad_magic[0] ^= 1;
    std::fs::write(&path, bad_magic).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);

    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        lookup_test_history(&path, "binary-b", "first").header.count,
        0
    );

    let mut partial_tail = bytes;
    partial_tail.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7]);
    std::fs::write(&path, partial_tail).unwrap();
    let lookup = lookup_test_history(&path, binary, "last");
    assert_eq!(lookup.header.count, 2);
    assert_eq!(lookup.test, Some(records[&test_history_hash("last")]));
    assert_eq!(read_test_history_records(&path, binary).len(), 2);

    let pool = pool_at(directory.path(), 8, 100);
    let collision_path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), binary);
    std::fs::create_dir_all(collision_path.parent().unwrap()).unwrap();
    std::fs::write(&collision_path, encode_history_map("binary-b", &records)).unwrap();
    pool.record_test_history(binary, "replacement", Some(7), None)
        .unwrap();
    let rewritten = read_test_history_records(&collision_path, binary);
    assert_eq!(rewritten.len(), 1);
    assert_eq!(rewritten[0].hash, test_history_hash("replacement"));
    assert_eq!(
        read_test_history_header(&File::open(collision_path).unwrap(), binary)
            .unwrap()
            .maximum
            .peak,
        Some(7)
    );
}

#[test]
fn nextest_history_cap_drops_the_smallest_peak_first() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "binary-with-many-tests";
    let path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), binary);
    let records: BTreeMap<_, _> = (1..=MAX_TEST_HISTORY_ENTRIES as u64 + 1)
        .map(|hash| {
            (
                hash,
                TestMeasurement {
                    peak: Some(hash),
                    cores: Some(1),
                },
            )
        })
        .collect();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, encode_history_map(binary, &records)).unwrap();

    let new_test = "new-test";
    let new_hash = test_history_hash(new_test);
    assert!(!records.contains_key(&new_hash));
    pool.record_test_history(
        binary,
        new_test,
        Some(MAX_TEST_HISTORY_ENTRIES as u64 + 10),
        None,
    )
    .unwrap();
    let capped = read_test_history_records(&path, binary);
    assert_eq!(capped.len(), MAX_TEST_HISTORY_ENTRIES);
    assert!(
        !capped.iter().any(|record| record.hash == 1),
        "the smallest peak should be dropped"
    );
    assert!(capped.iter().any(|record| record.hash == new_hash));
    assert_eq!(
        std::fs::metadata(path).unwrap().len(),
        TEST_HISTORY_HEADER_LEN + TEST_HISTORY_RECORD_LEN * MAX_TEST_HISTORY_ENTRIES as u64
    );
}

#[test]
fn nextest_history_cap_breaks_equal_peak_ties_by_cores() {
    let mut records = vec![
        TestHistoryRecord {
            hash: 1,
            measurement: TestMeasurement {
                peak: Some(10),
                cores: Some(1),
            },
        },
        TestHistoryRecord {
            hash: 2,
            measurement: TestMeasurement {
                peak: Some(10),
                cores: Some(2),
            },
        },
        TestHistoryRecord {
            hash: 3,
            measurement: TestMeasurement {
                peak: Some(20),
                cores: Some(1),
            },
        },
    ];
    assert!(enforce_test_history_cap(&mut records, 2));
    assert!(!records.iter().any(|record| record.hash == 1));
    assert!(records.iter().any(|record| record.hash == 2));
    assert!(records.iter().any(|record| record.hash == 3));
}

#[test]
fn nextest_plan_uses_test_then_sibling_history_and_cold_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let measured = Demand::nextest("project/bin", "known");
    pool.record_test_history("project/bin", "known", Some(350), Some(3))
        .unwrap();
    assert_eq!(pool.plan(&measured), (4, Some(350)));

    let sibling = Demand::nextest("project/bin", "new");
    assert_eq!(pool.plan(&sibling), (4, Some(350)));

    let cold = Demand::nextest("project/cold", "first");
    assert_eq!(pool.plan(&cold), (2, Some(200)));
    let no_memory = pool_at(directory.path(), 8, 0);
    assert_eq!(no_memory.plan(&cold), (1, None));
}

#[test]
fn nextest_plan_clamps_to_capacity_and_ignores_suite_ledger_history() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    let nextest = Demand::nextest("project/bin", "case");
    assert_eq!(pool.plan(&nextest), (2, Some(200)));

    pool.record_test_history("project/bin", "case", Some(900), Some(12))
        .unwrap();
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
    assert!(read_ledger(&pool.ledger_path()).cpus.is_empty());
    assert_eq!(pool.plan(&nextest), (4, Some(900)));

    pool.record_peak(&nextest.name, 9_000, false).unwrap();
    pool.record_cpu(&nextest.name, 9).unwrap();
    assert_eq!(pool.plan(&nextest), (4, Some(900)));

    let suite = Demand::test("project/bin", None);
    pool.record_peak(&suite.name, 100, false).unwrap();
    pool.record_cpu(&suite.name, 3).unwrap();
    assert_eq!(pool.plan(&suite), (3, Some(100)));
    let history = read_test_history_records(
        &test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "project/bin"),
        "project/bin",
    );
    assert_eq!(history.len(), 1);
    assert!(
        history
            .iter()
            .any(|record| record.hash == test_history_hash("case"))
    );
}

#[test]
fn nextest_plan_clamps_heavy_measurements_to_pool_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "heavy", Some(900), Some(12))
        .unwrap();
    assert_eq!(pool.plan(&Demand::nextest("bin", "heavy")), (4, Some(900)));
}

/// Set a file's modification time. Opened for writing, because Windows
/// refuses to change the times of a file opened read-only.
fn backdate(path: &Path, time: std::time::SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(time))
        .unwrap();
}

#[test]
fn nextest_history_pruning_removes_old_regular_files() {
    use std::time::{Duration, SystemTime};

    let directory = tempfile::tempdir().unwrap();
    let scheduler = directory.path().join(SCHEDULER_DIR);
    let history_dir = scheduler.join(TEST_HISTORY_DIR);
    std::fs::create_dir_all(&history_dir).unwrap();
    let stale = history_dir.join("stale.hist");
    let legacy = history_dir.join("legacy.jsonl");
    let recent = history_dir.join("recent.hist");
    std::fs::write(&stale, b"old\n").unwrap();
    std::fs::write(&legacy, b"old\n").unwrap();
    std::fs::write(&recent, b"new\n").unwrap();
    let old = SystemTime::now() - TEST_HISTORY_MAX_AGE - Duration::from_secs(1);
    backdate(&stale, old);
    backdate(&legacy, old);

    // A writer holding the history lock keeps even stale history for now.
    let mut held = fslock::LockFile::open(&scheduler.join(TEST_HISTORY_LOCK)).unwrap();
    held.lock().unwrap();
    prune_test_history(directory.path());
    assert!(stale.exists());
    assert!(legacy.exists());
    drop(held);

    prune_test_history(directory.path());
    assert!(!stale.exists());
    assert!(!legacy.exists());
    assert!(recent.exists());
    // The lock is shared by every writer and is never removed.
    assert!(scheduler.join(TEST_HISTORY_LOCK).exists());
}

#[test]
fn planning_keeps_history_a_stable_suite_still_uses_from_looking_unused() {
    use std::time::{Duration, SystemTime};

    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "case", Some(50), Some(1))
        .unwrap();
    let path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "bin");
    let age = |path: &Path| {
        std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap_or_default()
    };
    let old = SystemTime::now() - TEST_HISTORY_MAX_AGE + Duration::from_secs(60);
    backdate(&path, old);

    pool.plan(&Demand::nextest("bin", "case"));
    assert!(age(&path) < TEST_HISTORY_REFRESH);
    prune_test_history(directory.path());
    assert!(path.exists());
}

#[test]
fn a_test_that_raises_nothing_records_without_the_history_lock() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "case", Some(50), Some(2))
        .unwrap();
    let demand = Demand::nextest("bin", "case");
    pool.plan(&demand);
    let identity = demand.per_test.as_ref().unwrap();

    // Held elsewhere for the whole call: a recording that needed it would
    // block here instead of returning.
    let mut held = fslock::LockFile::open(&pool.dir.join(TEST_HISTORY_LOCK)).unwrap();
    held.lock().unwrap();
    pool.record_test_measurement(identity, Some(40), Some(2))
        .unwrap();
    pool.record_test_measurement(identity, None, None).unwrap();
    drop(held);

    pool.record_test_measurement(identity, Some(80), None)
        .unwrap();
    let history = read_test_history_records(
        &test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "bin"),
        "bin",
    );
    assert_eq!(
        history
            .iter()
            .find(|record| record.hash == test_history_hash("case"))
            .map(|record| record.measurement),
        Some(TestMeasurement {
            peak: Some(80),
            cores: Some(2)
        })
    );
}

// Regression: S40's eight-permit analysis compile waited over an hour while
// newer small compiles repeatedly refilled the shared pool. They may pass it
// until it has waited the aging bound; from then on none starts before it.
#[test]
fn a_heavy_waiter_drains_the_pool_before_new_small_compilations() {
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 0);
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    let first = pool.try_admit(2, None).unwrap().unwrap();
    let second = pool.try_admit(1, None).unwrap().unwrap();
    let mut heavy = None;
    assert!(
        pool.try_admit_queued(4, None, &mut heavy)
            .unwrap()
            .is_none()
    );
    assert!(pool.try_admit(1, None).unwrap().is_some());
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    for _ in 0..10 {
        assert!(pool.try_admit(1, None).unwrap().is_none());
    }
    drop(first);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    assert!(
        pool.try_admit_queued(4, None, &mut heavy)
            .unwrap()
            .is_none()
    );
    drop(second);
    let admitted = pool.try_admit_queued(4, None, &mut heavy).unwrap().unwrap();
    assert!(heavy.is_none());
    drop(admitted);
    assert!(pool.try_admit(1, None).unwrap().is_some());
}

#[test]
fn cancelled_and_crashed_waiters_release_their_queue_positions() {
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 0);
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    let held = pool.try_admit(3, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    // Aged, the head holds back the core it cannot start on yet.
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    drop(queued.take());
    assert!(
        scan_waiters(&directory.path().join(WAITERS_DIR))
            .unwrap()
            .is_empty()
    );
    assert!(pool.try_admit(1, None).unwrap().is_some());
    assert!(
        pool.try_admit_queued(4, None, &mut queued)
            .unwrap()
            .is_none()
    );
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // Leave the file behind with its lock released, as after process death.
    let mut crashed = queued.take().unwrap();
    drop(crashed._guard.lock.take());
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(held);
}

#[test]
fn container_limits_cover_separate_builds_without_blocking_other_containers() {
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.pressure_domain = "container-a";
    a.domain_capacity = 3;
    a.build = Some(("build-a1".into(), 8));
    a.clock = || CLOCK.load(Ordering::SeqCst);
    let mut a2 = pool_at(directory.path(), 8, 0);
    a2.pressure_domain = "container-a";
    a2.domain_capacity = 3;
    a2.build = Some(("build-a2".into(), 8));
    a2.clock = || CLOCK.load(Ordering::SeqCst);
    let mut b = pool_at(directory.path(), 8, 0);
    b.pressure_domain = "container-b";
    b.domain_capacity = 3;
    b.clock = || CLOCK.load(Ordering::SeqCst);
    let held = a.try_admit(2, None).unwrap().unwrap();
    let mut queued = None;
    assert!(a2.try_admit_queued(3, None, &mut queued).unwrap().is_none());
    // Until a2's request has waited the aging bound, a's last slot is a's.
    assert!(a.try_admit(1, None).unwrap().is_some());
    // Then nothing else of container a takes it, while b can progress.
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    assert!(a.try_admit(1, None).unwrap().is_none());
    let other = b.try_admit(3, None).unwrap().unwrap();
    assert!(b.try_admit(1, None).unwrap().is_none());
    drop(held);
    assert!(a2.try_admit_queued(3, None, &mut queued).unwrap().is_some());
    drop(other);
}

#[test]
fn a_build_ceiling_does_not_reserve_the_host_for_that_build() {
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.build = Some(("a".into(), 3));
    a.clock = || CLOCK.load(Ordering::SeqCst);
    let mut b = pool_at(directory.path(), 8, 0);
    b.clock = || CLOCK.load(Ordering::SeqCst);
    let held = a.try_admit(2, None).unwrap().unwrap();
    let mut queued = None;
    assert!(a.try_admit_queued(3, None, &mut queued).unwrap().is_none());
    assert!(a.try_admit(1, None).unwrap().is_some());
    // Aged, the request short of its build's ceiling holds back that build
    // alone.
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    assert!(a.try_admit(1, None).unwrap().is_none());
    assert!(b.try_admit(3, None).unwrap().is_some());
    drop(held);
    assert!(a.try_admit_queued(3, None, &mut queued).unwrap().is_some());
}

#[test]
fn an_available_memory_gate_releases_the_waiters_place() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 1024);
    let held = pool.try_admit(3, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    pool.available_memory = || Some(crate::util::Available::host(0));
    assert!(
        pool.try_admit_queued(2, Some(2048), &mut queued)
            .unwrap()
            .is_none()
    );
    assert!(queued.is_none());
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(held);
}

#[test]
fn a_budget_change_preserves_the_memory_and_cpu_charges_of_live_leases() {
    let directory = tempfile::tempdir().unwrap();
    let old = pool_at(directory.path(), 4, 1024);
    let new = pool_at(directory.path(), 16, 4096);
    let large_unit = new.try_admit(1, None).unwrap().unwrap();
    // One new permit consumes all four old permits, not just one.
    assert!(old.try_admit(1, None).unwrap().is_none());
    drop(large_unit);
    let cores = old.try_admit(4, None).unwrap().unwrap();
    // Conversely, a four-core reservation cannot shrink to one core merely
    // because the memory budget per permit grew.
    assert!(new.try_admit(13, None).unwrap().is_none());
    drop(cores);
    assert!(new.try_admit(13, None).unwrap().is_some());
}

#[test]
fn queued_domain_limits_use_the_waiters_original_byte_budget() {
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let directory = tempfile::tempdir().unwrap();
    let mut old = pool_at(directory.path(), 4, 1024);
    old.pressure_domain = "a";
    old.clock = || CLOCK.load(Ordering::SeqCst);
    let mut new = pool_at(directory.path(), 16, 4096);
    new.pressure_domain = "a";
    new.clock = || CLOCK.load(Ordering::SeqCst);
    let held = new.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        old.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    // Another process's pass judges the queued request by the byte budget it
    // was published with, which the held lease fills, and leaves it queued.
    assert!(new.try_admit(1, None).unwrap().is_some());
    assert_eq!(
        scan_waiters(&directory.path().join(WAITERS_DIR))
            .unwrap()
            .len(),
        1
    );
    // Aged, it holds back what it is short of.
    CLOCK.fetch_add(AGING_MS, Ordering::SeqCst);
    assert!(new.try_admit(1, None).unwrap().is_none());
    drop(held);
    assert!(
        old.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_waiter_removed_after_its_lock_check_has_left_the_queue() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("released");
    assert!(read_waiter(&path).unwrap().is_none());
    std::fs::write(&path, b"{").unwrap();
    assert!(
        read_waiter(&path).is_err(),
        "a record that is present but unreadable must not be skipped"
    );
}

#[test]
fn an_unlocked_malformed_waiter_is_reclaimed_before_parsing() {
    let directory = tempfile::tempdir().unwrap();
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&waiters).unwrap();
    let path = waiters.join("abandoned");
    std::fs::write(&path, b"{").unwrap();

    assert!(scan_waiters(&waiters).unwrap().is_empty());
    assert!(!path.exists());
}

#[test]
fn a_locked_empty_waiter_has_left_the_queue() {
    let directory = tempfile::tempdir().unwrap();
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&waiters).unwrap();
    let path = waiters.join("released");
    std::fs::write(&path, b"").unwrap();
    let mut lock = fslock::LockFile::open(&path).unwrap();
    assert!(lock.try_lock().unwrap());

    assert!(scan_waiters(&waiters).unwrap().is_empty());
    assert!(path.exists(), "a locked waiter must not be reclaimed");
}

const GIB: u64 = 1 << 30;

#[test]
fn a_cpu_only_local_ceiling_ignores_memory() {
    assert_eq!(
        local_ceiling(16, 0, 4, Some(GIB)),
        Resources {
            cpu: 4,
            memory_bytes: 0
        }
    );
    assert_eq!(local_ceiling(16, 0, 32, Some(GIB)).cpu, 16);
}

#[test]
fn the_local_ceiling_limits_cpu_and_memory_independently() {
    let ceiling = local_ceiling(16, 64 * GIB, 8, Some(20 * GIB));
    assert_eq!(ceiling.cpu, 8);
    assert_eq!(ceiling.memory_bytes, 20 * GIB / 100 * 85);
    assert_eq!(local_ceiling(16, GIB, 2, Some(64 * GIB)).cpu, 2);
    assert_eq!(local_ceiling(3, GIB, 8, Some(64 * GIB)).cpu, 3);
    assert_eq!(local_ceiling(16, GIB, 8, None).memory_bytes, GIB);
}

#[test]
fn an_explicit_local_memory_budget_keeps_its_full_capacity() {
    let budget = 98_590_438_452;
    assert_eq!(
        local_ceiling(120, budget, 120, Some(105_444_319_232)).memory_bytes,
        budget
    );
}

#[test]
fn a_budget_equal_to_local_memory_keeps_its_full_capacity() {
    assert_eq!(
        local_ceiling(10, 100 * GIB, 10, Some(100 * GIB)).memory_bytes,
        100 * GIB
    );
}

#[test]
fn a_budget_above_local_memory_uses_the_85_percent_ceiling() {
    assert_eq!(
        local_ceiling(10, 100 * GIB + 1, 10, Some(100 * GIB)).memory_bytes,
        100 * GIB / 100 * 85
    );
}

#[test]
fn a_container_smaller_than_one_memory_permit_still_admits_one_compilation() {
    let budget = local_ceiling(16, 128 * GIB, 8, Some(4 * GIB));
    assert_eq!(budget.cpu, 8);
    assert!(budget.fits(
        Resources::default(),
        Resources {
            cpu: 1,
            memory_bytes: 8 * GIB
        }
    ));
    assert!(!budget.fits(
        Resources {
            cpu: 1,
            memory_bytes: 8 * GIB
        },
        Resources {
            cpu: 1,
            memory_bytes: GIB
        }
    ));
}

fn compile_demand(name: &str, arguments: &[&str]) -> Demand {
    Demand::new(name, false).with_link_profile(
        &arguments
            .iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>(),
    )
}

#[test]
fn compile_mode_keys_cover_effective_rustc_settings() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    assert_eq!(
        mode(&[]),
        "crate [compile emit=link crate-type= opt0 lto-default cgu- debug0 incremental-off]"
    );
    assert_eq!(
        mode(&["--emit=dep-info,metadata"]),
        "crate [compile emit=metadata crate-type= opt0 lto-default cgu- debug0 incremental-off]"
    );
    assert!(
        mode(&["--emit", "metadata=out,dep-info=dep"])
            .contains("compile emit=metadata crate-type=")
    );
    assert!(
        mode(&["--emit=metadata,llvm-ir"]).contains("compile emit=llvm-ir,metadata crate-type=")
    );
    assert_eq!(
        mode(&[
            "--emit=metadata",
            "--emit=link",
            "--emit",
            "metadata",
            "--test",
            "-O",
            "-Copt-level=1",
            "--codegen=opt-level=2",
            "-C",
            "opt-level=0",
            "-Clto=fat",
            "--codegen",
            "lto=off",
            "-Ccodegen-units=16",
            "-Ccodegen-units=1",
            "-g",
            "-Cdebuginfo=line-tables-only",
            "-Cincremental=first",
            "--codegen=incremental=",
            "-Zthreads=8",
            "-Z",
            "threads=2"
        ]),
        "crate [compile emit=link,metadata crate-type= test opt0 lto-off cgu1 debugline-tables-only incremental-off threads=2]"
    );
    assert!(mode(&["-C", "incremental=second"]).contains("incremental-on"));
    for args in [
        vec!["--emit=link"],
        vec!["--test"],
        vec!["-Copt-level=3"],
        vec!["-Clto"],
        vec!["-Ccodegen-units=2"],
        vec!["-g"],
        vec!["-Cincremental=dir"],
        vec!["-Zthreads=4"],
    ] {
        let baseline = if args == ["--emit=link"] {
            mode(&["--emit=metadata"])
        } else {
            mode(&[])
        };
        assert_ne!(mode(&args), baseline, "{args:?}");
    }
}

#[test]
fn compile_keys_do_not_collide_with_existing_workloads() {
    let demand = compile_demand("crate", &["--test", "--emit=metadata"]);
    let key = demand.compile_mode.unwrap();
    let link = Demand::new("crate", true).with_link_profile(&[]);
    for old in [
        ledger_key("crate", false),
        ledger_key("crate", true),
        ledger_key(&link.name, true),
        Demand::test("crate", None).name,
        Demand::test("crate", Some(2)).name,
    ] {
        assert_ne!(key, old);
    }
    assert!(link.compile_mode.is_none());
    assert!(Demand::test("crate", None).compile_mode.is_none());
}

#[test]
fn compile_modes_use_the_window_from_the_first_successful_sample() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &["--emit=metadata"]);
    pool.record_peak("heavy", 1000, false).unwrap();
    assert_eq!(pool.plan(&demand), (10, Some(1000)));
    for count in 1..=4 {
        pool.record_compile(&demand, 81, false, true).unwrap();
        // After three successes, the previous rule's mode headroom caps the
        // uncalibrated estimate at 122 bytes.
        let charge = [366_u64, 245, 122, 122][count as usize - 1];
        let expected = (charge.div_ceil(100), Some(charge));
        assert_eq!(pool.plan(&demand), expected);
        let ledger = read_ledger(&pool.ledger_path());
        assert_eq!(
            ledger.compile_samples[demand.compile_mode.as_ref().unwrap()],
            count.min(3)
        );
        assert_eq!(ledger.crates["heavy"], 1000);
    }
}

#[test]
fn compile_window_ignores_legacy_caps_and_handles_a_missing_bare_peak() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    for _ in 0..3 {
        pool.record_compile(&demand, 401, false, true).unwrap();
    }
    // The bare crate entry keeps this window at its measured 401-byte peak.
    assert_eq!(pool.plan(&demand), (5, Some(401)));
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.crates.remove("heavy");
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    // Without the bare entry, the previous mode rule supplies 602 bytes.
    assert_eq!(pool.plan(&demand), (7, Some(602)));
    ledger.crates.insert(key.clone(), u64::MAX);
    assert_eq!(
        legacy_compile_prediction(&ledger, "heavy", key),
        (Some(u64::MAX), true)
    );
}

#[test]
fn recreating_a_missing_fallback_covers_all_retained_modes() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let old = compile_demand("heavy", &["--emit=metadata"]);
    for _ in 0..3 {
        pool.record_compile(&old, 1000, false, true).unwrap();
    }
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.crates.remove("heavy");
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let new = compile_demand("heavy", &[]);
    pool.record_compile(&new, 200, false, true).unwrap();
    assert_eq!(read_ledger(&pool.ledger_path()).crates["heavy"], 1000);
    assert_eq!(pool.plan(&old), (10, Some(1000)));
}

#[test]
fn compile_failures_and_oom_raise_peaks_without_successful_samples() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    pool.record_compile(&demand, 200, false, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates["heavy"], 200);
    assert_eq!(ledger.crates[key], 200);
    assert!(!ledger.compile_samples.contains_key(key));
    pool.record_compile(&demand, 301, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates["heavy"], 602);
    assert_eq!(ledger.crates[key], 602);
    assert!(!ledger.compile_samples.contains_key(key));
    pool.record_compile(&demand, 1, true, false).unwrap();
    assert_eq!(read_ledger(&pool.ledger_path()).crates[key], 602);
    assert_eq!(pool.plan(&demand), (7, Some(602)));
}

#[test]
fn light_crates_learn_windows_without_legacy_peaks_and_cpu_only_does_not_learn() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("light", &[]);
    for _ in 0..3 {
        pool.record_compile(&demand, 99, false, true).unwrap();
    }
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
    assert!(directory.path().join(LEDGER_LOCK).exists());
    // Warm-up caps the light crate at the one-permit default the previous rule
    // charged; its uncapped bound would be 248 bytes.
    assert_eq!(pool.plan(&demand), (1, Some(100)));
    let cpu = pool_at(directory.path(), 100, 0);
    cpu.record_compile(&demand, 999, false, true).unwrap();
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
}

#[test]
fn old_ledgers_drop_compile_trust_but_keep_the_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    std::fs::write(
        pool.ledger_path(),
        serde_json::to_vec(&serde_json::json!({
            "version": LEDGER_VERSION, "crates": {"heavy": 1000, key: 200}, "link_peaks": []
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pool.plan(&demand), (10, Some(1000)));
}

#[test]
fn evicted_compile_peaks_cannot_reuse_old_sample_counts() {
    let mut ledger = MemoryLedger::default();
    let key =
        "heavy [compile emit=metadata crate-type= opt0 lto-default cgu- debug0 incremental-off]";
    ledger.crates.insert("heavy".into(), 1000);
    ledger.crates.insert(key.into(), 200);
    ledger.compile_samples.insert(key.into(), 3);
    for n in 0..MAX_LEDGER_ENTRIES {
        ledger.crates.insert(format!("other{n}"), 2000);
    }
    trim_compile_ledger(&mut ledger);
    assert!(!ledger.crates.contains_key(key));
    assert!(!ledger.compile_samples.contains_key(key));
    assert!(!ledger.crates.contains_key("heavy"));
    ledger.crates.insert("heavy".into(), 1000);
    ledger.crates.insert(key.into(), 1);
    assert_eq!(
        legacy_compile_prediction(&ledger, "heavy", key),
        (Some(1000), false)
    );
}

#[test]
fn scheduler_stats_read_old_records_without_locking_or_reclaiming_them() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &["--emit=metadata"]);
    pool.record_peak("heavy", 1000, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&demand, 81, false, true).unwrap();
    }
    let leases = directory.path().join(LEASES_DIR);
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&leases).unwrap();
    std::fs::create_dir_all(&waiters).unwrap();
    let old_lease = br#"{"version":1,"weight":2,"priority":"normal"}"#;
    let old_waiter = br#"{"ticket":1,"weight":3,"priority":"normal","domain":"old-domain","domain_capacity":10,"bytes_per_permit":100,"build":null}"#;
    assert!(
        serde_json::from_slice::<Lease>(old_lease)
            .unwrap()
            .name
            .is_none()
    );
    assert!(
        serde_json::from_slice::<Waiting>(old_waiter)
            .unwrap()
            .name
            .is_none()
    );
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let held = pool
        .try_admit_named(
            Resources {
                cpu: 2,
                memory_bytes: 200,
            },
            2,
            None,
            &mut None,
            Some(&demand),
        )
        .unwrap()
        .unwrap();
    // Admission reclaimed the deliberately stale records; restore them before
    // reading stats to prove the read-only path leaves them in place.
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            Resources {
                cpu: 100,
                memory_bytes: 10000
            },
            100,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    // Queue admission also reclaims stale records. Restore once more so the
    // stats reader sees both old and current records of each kind.
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let snapshot = scheduler_snapshot(directory.path(), 100, 100, true);
    let text = snapshot.text();
    assert!(
        text.contains("n=3, window max=81 B, bound=203 B, charge=1 cores + 122 B (window)"),
        "{text}"
    );
    assert!(text.contains("lease unknown: mode=unknown, build=unknown, domain=unknown"));
    assert!(text.contains("waiter unknown: mode=unknown, build=unknown, domain=old-domain"));
    assert!(text.contains("lease heavy: mode=heavy [compile emit=metadata crate-type="));
    assert!(text.contains("waiter heavy: mode=heavy [compile emit=metadata crate-type="));
    assert!(text.contains("age="));
    assert!(leases.join("stale").exists());
    assert!(waiters.join("stale").exists());
    let mut lock = fslock::LockFile::open(&held.path).unwrap();
    assert!(
        !lock.try_lock().unwrap(),
        "stats must leave held locks alone"
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["entries"][1]["source"], "window");
    assert_eq!(json["activity"].as_array().unwrap().len(), 4);
    for row in json["activity"].as_array().unwrap() {
        for field in ["pid", "ticket", "queue_position", "live"] {
            assert!(row.get(field).is_some(), "missing {field}: {row}");
        }
        if row["kind"] == "lease" {
            for field in ["pid", "ticket", "queue_position", "live"] {
                assert!(row[field].is_null(), "lease has no {field}: {row}");
            }
        } else if row["name"] == "unknown" {
            assert!(row["pid"].is_null());
            assert_eq!(row["ticket"], 1);
            assert!(row["queue_position"].is_null());
            assert_eq!(row["live"], false);
        }
    }
    assert_eq!(std::fs::read(leases.join("stale")).unwrap(), old_lease);
    assert_eq!(std::fs::read(waiters.join("stale")).unwrap(), old_waiter);
    let cpu = scheduler_snapshot(directory.path(), 100, 0, true);
    assert_eq!(cpu.entries[1].charge_permits, None);
    assert_eq!(cpu.entries[1].charge_bytes, None);
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.compile_samples.clear();
    ledger.memory_windows.clear();
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let fallback = scheduler_snapshot(directory.path(), 100, 100, true);
    assert!(fallback.text().contains("charge=1 cores + 1000 B (legacy)"));
}

#[test]
fn scheduler_stats_rank_live_waiters_by_ticket_and_exclude_grants() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);
    let leases = directory.path().join(LEASES_DIR);
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&leases).unwrap();
    std::fs::create_dir_all(&waiters).unwrap();
    let mut locks = Vec::new();
    for (file, name, ticket, pid) in [
        ("a-last", "last", 30, 42003),
        ("z-first", "first", 10, 42001),
        ("m-second", "second", 20, 42002),
    ] {
        let mut record = pool.waiting_record(
            Resources {
                cpu: 1,
                memory_bytes: 0,
            },
            1,
            None,
            0,
            Shape::Rigid,
            None,
            None,
            None,
            None,
            ticket,
        );
        record.pid = Some(pid);
        record.name = Some(name.into());
        let path = waiters.join(file);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let mut lock = fslock::LockFile::open(&path).unwrap();
        assert!(lock.try_lock().unwrap());
        locks.push(lock);
    }
    let old_waiter = br#"{"ticket":15,"weight":1,"priority":"normal","domain":"old-domain","domain_capacity":1,"bytes_per_permit":0,"build":null}"#;
    let legacy = waiters.join("y-legacy");
    std::fs::write(&legacy, old_waiter).unwrap();
    let mut lock = fslock::LockFile::open(&legacy).unwrap();
    assert!(lock.try_lock().unwrap());
    locks.push(lock);
    let mut abandoned = pool.waiting_record(
        Resources {
            cpu: 1,
            memory_bytes: 0,
        },
        1,
        None,
        0,
        Shape::Rigid,
        None,
        None,
        None,
        None,
        5,
    );
    abandoned.name = Some("abandoned".into());
    // Even a record naming this still-live PID is abandoned without its lock.
    abandoned.pid = Some(std::process::id());
    let abandoned_bytes = serde_json::to_vec(&abandoned).unwrap();
    let abandoned_path = waiters.join("b-abandoned");
    std::fs::write(&abandoned_path, &abandoned_bytes).unwrap();
    let mut granted = Lease::from(&abandoned);
    granted.name = Some("granted-before-rename".into());
    let grant_path = waiters.join("c-granted");
    std::fs::write(&grant_path, serde_json::to_vec(&granted).unwrap()).unwrap();
    let mut lock = fslock::LockFile::open(&grant_path).unwrap();
    assert!(lock.try_lock().unwrap());
    locks.push(lock);
    let empty = waiters.join("d-released");
    std::fs::write(&empty, b"").unwrap();
    let mut lock = fslock::LockFile::open(&empty).unwrap();
    assert!(lock.try_lock().unwrap());
    locks.push(lock);

    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    let activity = json["activity"].as_array().unwrap();
    assert_eq!(
        activity.len(),
        5,
        "granted and released rows are not pending"
    );
    let row = |name: &str| activity.iter().find(|row| row["name"] == name).unwrap();
    for (name, ticket, position, pid) in [
        ("first", 10, 1, 42001),
        ("second", 20, 3, 42002),
        ("last", 30, 4, 42003),
    ] {
        assert_eq!(row(name)["pid"], pid);
        assert_eq!(row(name)["ticket"], ticket);
        assert_eq!(row(name)["queue_position"], position, "{name}");
        assert_eq!(row(name)["live"], true);
    }
    assert!(row("unknown")["pid"].is_null());
    assert_eq!(row("unknown")["ticket"], 15);
    assert_eq!(row("unknown")["queue_position"], 2);
    assert_eq!(row("unknown")["live"], true);
    assert_eq!(row("abandoned")["pid"], std::process::id());
    assert_eq!(row("abandoned")["ticket"], 5);
    assert!(row("abandoned")["queue_position"].is_null());
    assert_eq!(row("abandoned")["live"], false);
    assert_eq!(std::fs::read(&abandoned_path).unwrap(), abandoned_bytes);
    assert_eq!(std::fs::read(&legacy).unwrap(), old_waiter);

    let first_path = waiters.join("z-first");
    let first = read_waiter(&first_path).unwrap().unwrap();
    assert!(hand_off(&first_path, &leases, &Lease::from(&first)).unwrap());
    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    let activity = json["activity"].as_array().unwrap();
    let row = |name: &str| activity.iter().find(|row| row["name"] == name).unwrap();
    assert_eq!(row("first")["kind"], "lease");
    for field in ["pid", "ticket", "queue_position", "live"] {
        assert!(
            row("first")[field].is_null(),
            "granted lease has no {field}"
        );
    }
    assert_eq!(row("unknown")["queue_position"], 1);
    assert_eq!(row("second")["queue_position"], 2);
    assert_eq!(row("last")["queue_position"], 3);
    assert!(!first_path.exists(), "the grant left the queue");
    assert_eq!(std::fs::read(&abandoned_path).unwrap(), abandoned_bytes);
    drop(locks);
}

#[test]
fn scheduler_stats_observe_queued_identity_with_events_disabled() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 1, 0);
    pool.events = false;
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    let row = json["activity"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "waiter")
        .unwrap();
    assert_eq!(row["pid"], std::process::id());
    assert_eq!(row["ticket"], 1);
    assert_eq!(row["queue_position"], 1);
    assert_eq!(row["live"], true);
    drop(queued);
    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    assert!(
        json["activity"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["kind"] != "waiter")
    );
    drop(held);
}

#[test]
fn scheduler_stats_observe_a_new_waiter_only_under_its_publication_lock() {
    thread_local! {
        static OBSERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    fn inspect_after_write(path: &Path) {
        RECORD_AFTER_WRITE.with(|probe| probe.set(None));
        let directory = path.parent().unwrap().parent().unwrap();
        let bytes = std::fs::read(path).unwrap();
        let json = serde_json::to_value(scheduler_snapshot(directory, 1, 0, true)).unwrap();
        let row = json["activity"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "waiter")
            .unwrap();
        assert_eq!(row["pid"], std::process::id());
        assert_eq!(row["ticket"], 1);
        assert_eq!(row["queue_position"], 1);
        assert_eq!(
            row["live"], true,
            "published bytes must already be owned: {json}"
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        OBSERVED.with(|observed| observed.set(true));
    }

    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 1, 0);
    pool.events = false;
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    RECORD_AFTER_WRITE.with(|probe| probe.set(Some(inspect_after_write)));
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    RECORD_AFTER_WRITE.with(|probe| probe.set(None));
    assert!(OBSERVED.with(|observed| observed.replace(false)));
    assert!(
        queued.is_some(),
        "observation must not refuse queue publication"
    );
    drop(queued);
    drop(held);
}

#[test]
fn scheduler_stats_omit_a_waiter_granted_after_its_record_was_read() {
    fn grant_after_read(path: &Path) {
        if path.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new(WAITERS_DIR)) {
            return;
        }
        SNAPSHOT_AFTER_READ.with(|probe| probe.set(None));
        let record = read_waiter(path).unwrap().unwrap();
        let leases = path.parent().unwrap().parent().unwrap().join(LEASES_DIR);
        assert!(hand_off(path, &leases, &Lease::from(&record)).unwrap());
    }

    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    drop(held);
    SNAPSHOT_AFTER_READ.with(|probe| probe.set(Some(grant_after_read)));
    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    SNAPSHOT_AFTER_READ.with(|probe| probe.set(None));
    assert!(
        json["activity"].as_array().unwrap().is_empty(),
        "a renamed waiter must be absent, not live:null: {json}"
    );
    let json = serde_json::to_value(scheduler_snapshot(directory.path(), 1, 0, true)).unwrap();
    let activity = json["activity"].as_array().unwrap();
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0]["kind"], "lease");
    for field in ["pid", "ticket", "queue_position", "live"] {
        assert!(activity[0][field].is_null(), "granted lease has no {field}");
    }
    drop(queued);
}
#[test]
fn scheduler_stats_activity_only_excludes_history_and_full_report_fields() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config::for_test(directory.path());
    let pool = pool_at(&config.cache_dir.join(SCHEDULER_DIR), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    let ledger_reads = LEDGER_READS.with(|reads| reads.get());
    let summary_reads = REPORT_SUMMARY_READS.with(|reads| reads.get());

    let json = serde_json::to_value(scheduler_activity_report(&config)).unwrap();
    assert_eq!(LEDGER_READS.with(|reads| reads.get()), ledger_reads);
    assert_eq!(
        REPORT_SUMMARY_READS.with(|reads| reads.get()),
        summary_reads
    );
    assert_eq!(json.as_object().unwrap().len(), 2);
    assert_eq!(json["version"], 2);
    let scheduler_keys: Vec<_> = json["scheduler"].as_object().unwrap().keys().collect();
    assert_eq!(scheduler_keys, ["activity", "first_admitted"]);
    assert_eq!(json["scheduler"]["first_admitted"], serde_json::json!([]));
    let activity = json["scheduler"]["activity"].as_array().unwrap();
    assert_eq!(activity.len(), 2);
    let waiter = activity.iter().find(|row| row["kind"] == "waiter").unwrap();
    assert_eq!(waiter["pid"], std::process::id());
    assert_eq!(waiter["ticket"], 1);
    assert_eq!(waiter["queue_position"], 1);
    assert_eq!(waiter["live"], true);
    let lease = activity.iter().find(|row| row["kind"] == "lease").unwrap();
    for field in ["pid", "ticket", "queue_position", "live"] {
        assert!(lease[field].is_null(), "lease has no {field}");
    }

    let _full_report = scheduler_report(&config);
    assert!(LEDGER_READS.with(|reads| reads.get()) > ledger_reads);
    assert_eq!(
        REPORT_SUMMARY_READS.with(|reads| reads.get()),
        summary_reads + 2
    );
    drop(queued);
    drop(held);
}

#[test]
fn scheduler_stats_publish_first_admitted_without_modifying_records() {
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    const GRANTED_START: u64 = 1_000_000;
    const GRANT_MS: u64 = 1_050_000;
    const QUEUED_START: u64 = 1_010_000;
    const QUEUED_ASK_MS: u64 = 1_060_000;

    let directory = tempfile::tempdir().unwrap();
    let config = Config::for_test(directory.path());
    let scheduler_dir = config.cache_dir.join(SCHEDULER_DIR);
    let record_path = scheduler_dir.join(FIRST_ADMITTED_FILE);

    let full_empty = serde_json::to_value(scheduler_report(&config)).unwrap();
    let activity_empty = serde_json::to_value(scheduler_activity_report(&config)).unwrap();
    assert_eq!(full_empty["first_admitted"], serde_json::json!([]));
    assert_eq!(
        activity_empty["scheduler"]["first_admitted"],
        serde_json::json!([])
    );

    let mut granted_pool = pool_at(&scheduler_dir, 1, 0);
    granted_pool.priority = SchedulerPriority::Interactive;
    granted_pool.job_id = Some("job-granted".into());
    granted_pool.job_started_ms = Some(GRANTED_START);
    granted_pool.clock = || CLOCK.load(Ordering::SeqCst);

    CLOCK.store(GRANT_MS, Ordering::SeqCst);
    let held = granted_pool
        .try_admit_named(
            Resources {
                cpu: 1,
                memory_bytes: 0,
            },
            1,
            None,
            &mut None,
            Some(&Demand::new("granted-crate", false)),
        )
        .unwrap()
        .expect("interactive job is granted");

    let mut queued_pool = pool_at(&scheduler_dir, 1, 0);
    queued_pool.priority = SchedulerPriority::Interactive;
    queued_pool.job_id = Some("job-never-granted".into());
    queued_pool.job_started_ms = Some(QUEUED_START);
    queued_pool.clock = || CLOCK.load(Ordering::SeqCst);

    CLOCK.store(QUEUED_ASK_MS, Ordering::SeqCst);
    let mut queued = None;
    assert!(
        queued_pool
            .try_admit_named(
                Resources {
                    cpu: 1,
                    memory_bytes: 0,
                },
                1,
                None,
                &mut queued,
                Some(&Demand::new("queued-crate", false)),
            )
            .unwrap()
            .is_none(),
        "second interactive job queues without a grant"
    );

    let before_bytes = std::fs::read(&record_path).unwrap();
    let expected = serde_json::json!([{
        "job_id": "job-granted",
        "job_started_ms": GRANTED_START,
        "first_admitted_ms": GRANT_MS,
    }]);

    let full = serde_json::to_value(scheduler_report(&config)).unwrap();
    let activity = serde_json::to_value(scheduler_activity_report(&config)).unwrap();
    assert_eq!(full["first_admitted"], expected);
    assert_eq!(activity["scheduler"]["first_admitted"], expected);
    assert_eq!(
        std::fs::read(&record_path).unwrap(),
        before_bytes,
        "stats read must leave first_admitted.json byte-identical"
    );

    // Dropping the live lease and waiter makes the entry stale; stats still must not prune it.
    drop(queued);
    drop(held);
    let full_stale = serde_json::to_value(scheduler_report(&config)).unwrap();
    let activity_stale = serde_json::to_value(scheduler_activity_report(&config)).unwrap();
    assert_eq!(full_stale["first_admitted"], expected);
    assert_eq!(activity_stale["scheduler"]["first_admitted"], expected);
    assert_eq!(
        std::fs::read(&record_path).unwrap(),
        before_bytes,
        "stats read must not prune stale first_admitted.json records"
    );

    let corrupt = b"not json";
    std::fs::write(&record_path, corrupt).unwrap();
    let full_corrupt = serde_json::to_value(scheduler_report(&config)).unwrap();
    let activity_corrupt = serde_json::to_value(scheduler_activity_report(&config)).unwrap();
    assert_eq!(full_corrupt["first_admitted"], serde_json::json!([]));
    assert_eq!(
        activity_corrupt["scheduler"]["first_admitted"],
        serde_json::json!([])
    );
    assert_eq!(std::fs::read(&record_path).unwrap(), corrupt);
}

#[test]
fn scheduler_stats_report_links_and_defer_test_charges_to_admission() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    pool.record_peak("crate [link]", 200, true).unwrap();
    pool.record_peak("crate [test]", 200, false).unwrap();
    pool.record_peak("crate [test, 3 threads]", 200, false)
        .unwrap();
    pool.record_cpu("crate [test]", 4).unwrap();
    for unit in [0, 100] {
        let report = scheduler_snapshot(directory.path(), 10, unit, true);
        for entry in &report.entries {
            if unit > 0 && entry.key.ends_with(" [link]") {
                assert_eq!(entry.charge_bytes, Some(200));
                assert_eq!(entry.charge_permits, Some(2));
            } else {
                assert_eq!(entry.charge_bytes, None, "{}", entry.key);
                assert_eq!(entry.charge_permits, None, "{}", entry.key);
            }
            assert_eq!(entry.recorded_peak_bytes, 200);
        }
        assert!(report.text().contains(
            "peak=200 B, samples=0, n=0, window max=unknown, bound=unknown, charge=see admission"
        ));
        assert!(!report.text().contains("see admission (see admission)"));
    }
}

#[test]
fn compile_emit_sets_combine_normalize_and_distinguish_codegen_outputs() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    assert_eq!(mode(&[]), mode(&["--emit=link"]));
    assert_eq!(
        mode(&["--emit=metadata"]),
        mode(&["--emit", "dep-info=dep,metadata=one", "--emit=metadata=two"])
    );
    assert_eq!(
        mode(&["--emit=link", "--emit", "metadata"]),
        mode(&["--emit=metadata,link,link"])
    );
    assert!(mode(&["--emit=link", "--emit=metadata"]).contains("emit=link,metadata "));
    assert_ne!(
        mode(&["--emit=link", "--emit=metadata"]),
        mode(&["--emit=metadata"])
    );
    let mut keys = std::collections::BTreeSet::new();
    for emit in [
        "metadata", "link", "mir", "obj", "asm", "llvm-ir", "llvm-bc", "dep-info",
    ] {
        assert!(keys.insert(mode(&[&format!("--emit={emit}")])), "{emit}");
    }
    assert!(mode(&["--emit=dep-info"]).contains("emit= crate-type="));
}

#[test]
fn compile_modes_include_all_crate_types_and_every_target() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    let types = mode(&["--crate-type=rlib,bin", "--crate-type", "rlib,cdylib"]);
    assert!(types.contains("crate-type=bin,cdylib,rlib "));
    assert_eq!(types, mode(&["--crate-type", "cdylib,bin,rlib"]));
    assert_ne!(mode(&["--crate-type=rlib"]), mode(&["--crate-type=bin"]));
    let repeated = mode(&["--target", "first", "--target=wasm32-unknown-unknown"]);
    assert_ne!(repeated, mode(&["--target=wasm32-unknown-unknown"]));
    assert_ne!(repeated, mode(&["--target=first"]));
    assert!(repeated.contains("targets=[\"first\", \"wasm32-unknown-unknown\"]"));
    assert!(
        mode(&["--target=wasm32-unknown-unknown"]).contains("target=\"wasm32-unknown-unknown\"")
    );
    assert_ne!(mode(&[]), mode(&["--target=wasm32-unknown-unknown"]));
    assert_ne!(
        mode(&["--target=host test"]),
        mode(&["--target=host", "--test"])
    );
}

#[test]
fn unsampled_compile_modes_use_the_sibling_bound_above_the_charge_floor() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    pool.record_peak("crate", 1000, false).unwrap();
    let metadata = compile_demand("crate", &["--crate-type=rlib", "--emit=metadata"]);
    let mir = compile_demand("crate", &["--crate-type=rlib", "--emit=mir"]);
    for _ in 0..3 {
        pool.record_compile(&metadata, 100, false, true).unwrap();
        pool.record_compile(&mir, 100, false, true).unwrap();
    }
    assert_eq!(pool.plan(&metadata), (2, Some(150)));
    for args in [
        vec!["--crate-type=rlib", "--emit=link", "--emit=metadata"],
        vec!["--crate-type=rlib", "--emit=link"],
        vec![
            "--crate-type=bin",
            "--emit=metadata",
            "--target=wasm32-unknown-unknown",
        ],
        vec![
            "--crate-type=rlib",
            "--emit=metadata",
            "--target=wasm32-unknown-unknown",
        ],
        vec!["--crate-type=bin", "--emit=metadata"],
    ] {
        assert_eq!(
            pool.plan(&compile_demand("crate", &args)),
            (4, Some(302)),
            "{args:?}"
        );
    }
}

#[test]
fn wrapper_observations_raise_peaks_but_never_train_a_light_mode() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    pool.record_peak("crate", 1000, false).unwrap();
    let args = vec![std::ffi::OsString::from("--emit=metadata")];
    let wrapped = Demand::new("crate", false).with_compiler_execution(&args, None, true, false);
    let direct = Demand::new("crate", false).with_compiler_execution(&args, None, false, false);
    let key = direct.compile_mode.as_ref().unwrap();
    assert_eq!(wrapped.compile_mode, direct.compile_mode);
    for _ in 0..3 {
        pool.record_compile(&wrapped, 81, false, true).unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates[key], 81);
    assert!(!ledger.compile_samples.contains_key(key));
    assert_eq!(pool.plan(&direct), (10, Some(1000)));
    pool.record_compile(&direct, 81, false, true).unwrap();
    pool.record_compile(&wrapped, 1200, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.compile_samples[key], 1);
    assert_eq!(ledger.crates[key], 1200);
    assert_eq!(ledger.crates["crate"], 1200);
    pool.record_compile(&wrapped, 800, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.compile_samples[key], 1);
    assert_eq!(ledger.crates[key], 1600);
    assert_eq!(ledger.crates["crate"], 1600);
}

#[test]
fn compile_keys_do_not_reuse_legacy_classification_samples() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let mut ledger = MemoryLedger::default();
    let old = "crate [compile metadata opt0 lto-default cgu- debug0 incremental-off]";
    ledger.crates.insert("crate".into(), 1000);
    ledger.crates.insert(old.into(), 100);
    ledger.compile_samples.insert(old.into(), 3);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    assert_eq!(
        pool.plan(&compile_demand("crate", &["--emit=metadata"])),
        (10, Some(1000))
    );
}

#[test]
fn scheduler_stats_compile_charges_match_admission_predictions() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("crate", &["--emit=metadata"]);
    pool.record_peak("crate", 1000, false).unwrap();
    for _ in 0..4 {
        let snapshot = scheduler_snapshot(directory.path(), 100, 100, true);
        let planned = pool.plan(&demand);
        for entry in &snapshot.entries {
            if entry.key == demand.compile_mode.as_ref().unwrap().as_str() {
                assert_eq!(
                    (entry.charge_permits, entry.charge_bytes),
                    (Some(planned.0), planned.1)
                );
            } else if entry.key == "crate" {
                assert_eq!(entry.charge_bytes, Some(1000));
                assert_eq!(entry.charge_permits, Some(10));
            }
        }
        pool.record_compile(&demand, 81, false, true).unwrap();
    }
}

#[test]
fn queued_builds_share_only_capacity_they_cannot_use_in_each_scope() {
    for scope in ["global", "domain", "build"] {
        let directory = tempfile::tempdir().unwrap();
        let mut pool = pool_at(
            directory.path(),
            if scope == "global" { 120 } else { 240 },
            0,
        );
        pool.domain_capacity = if scope == "domain" { 120 } else { 240 };
        if scope == "build" {
            pool.build = Some(("bounded-build".into(), 120));
        }
        let first = pool.try_admit(54, None).unwrap().unwrap();
        let second = pool.try_admit(54, None).unwrap().unwrap();
        let mut head = None;
        assert!(
            pool.try_admit_queued(54, None, &mut head)
                .unwrap()
                .is_none(),
            "{scope}"
        );
        let mut newer = None;
        let small = pool
            .try_admit_queued(1, None, &mut newer)
            .unwrap()
            .expect(scope);
        assert!(newer.is_none());
        let additional: Vec<_> = (0..11)
            .map(|_| {
                pool.try_admit_queued(1, None, &mut None)
                    .unwrap()
                    .expect(scope)
            })
            .collect();
        assert!(pool.try_admit_queued(1, None, &mut None).unwrap().is_none());
        drop(first);
        // The passer is still live when the head starts, at exactly the same
        // completion that would have admitted it without any passing.
        let admitted = pool
            .try_admit_queued(54, None, &mut head)
            .unwrap()
            .expect(scope);
        assert!(head.is_none());
        drop((admitted, small, additional, second));
    }
}

/// A waiting request as a version that names no exact charge or cap
/// publishes it.
fn waiter(ticket: u64, weight: u64, domain: (&str, u64), build: Option<(&str, u64)>) -> Waiting {
    Waiting {
        first_arrival_ms: None,
        pid: None,
        name: None,
        mode_key: None,
        ticket,
        weight,
        cpu: None,
        memory_bytes: None,
        cpu_cap: None,
        mem_cap: None,
        domain_memory_cap: None,
        domain_cpu_cap: None,
        priority: "normal".into(),
        domain: domain.0.into(),
        cgroups: None,
        written: None,
        domain_capacity: domain.1,
        global_capacity: None,
        bytes_per_permit: 0,
        build: build.map(|(id, capacity)| (id.into(), capacity)),
        shape: None,
        predicted_ms: None,
        decayed: None,
        handoff: None,
        min: None,
        party: None,
        job_id: None,
        job_started_ms: None,
    }
}
fn vector_attempt(pool: &Pool, cpu: u64, memory_bytes: u64) -> Option<Permit> {
    let weight = if pool.bytes_per_permit == 0 {
        cpu
    } else {
        cpu.max(memory_bytes.div_ceil(pool.bytes_per_permit))
    }
    .max(1);
    pool.try_admit_named(
        Resources { cpu, memory_bytes },
        weight,
        None,
        &mut None,
        None,
    )
    .unwrap()
}

#[test]
fn memory_heavy_compiles_leave_cpu_capacity_for_light_requests() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, GIB);
    pool.record_peak("large", 24 * GIB, false).unwrap();
    let large = pool.admit(&Demand::new("large", false)).unwrap();
    let small = pool.admit(&Demand::new("small", false)).unwrap();
    let leases = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(
        scope_used(leases.iter()),
        Resources {
            cpu: 2,
            memory_bytes: 25 * GIB
        }
    );
    assert!(
        vector_attempt(&pool, 1, 8 * GIB).is_none(),
        "free CPUs cannot replace full memory"
    );
    drop((large, small));
}

#[test]
fn oversize_alone_applies_independently_to_each_dimension() {
    let cap = Resources {
        cpu: 4,
        memory_bytes: 100,
    };
    assert!(cap.fits(
        Resources::default(),
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(!cap.fits(
        Resources {
            cpu: 1,
            memory_bytes: 0
        },
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(!cap.fits(
        Resources {
            cpu: 0,
            memory_bytes: 1
        },
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(cap.fits(
        Resources {
            cpu: 0,
            memory_bytes: 50
        },
        Resources {
            cpu: 8,
            memory_bytes: 50
        }
    ));
    assert!(cap.fits(
        Resources {
            cpu: 2,
            memory_bytes: 0
        },
        Resources {
            cpu: 2,
            memory_bytes: 200
        }
    ));
}

#[test]
fn domain_budgets_are_independent_and_build_slots_only_limit_cpu() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, GIB);
    pool.domain_capacity = 4;
    pool.domain_memory_capacity = 8 * GIB;
    pool.build = Some(("build".into(), 2));
    let first = vector_attempt(&pool, 1, 7 * GIB).unwrap();
    let second = vector_attempt(&pool, 1, GIB).expect("build slots do not count memory permits");
    assert!(vector_attempt(&pool, 1, 0).is_none());
    drop(second);
    assert!(vector_attempt(&pool, 1, 2 * GIB).is_none());
    let second = vector_attempt(&pool, 1, GIB).unwrap();
    pool.build = Some(("other".into(), 2));
    let cpu_only = vector_attempt(&pool, 2, 0).unwrap();
    assert!(vector_attempt(&pool, 1, 0).is_none());
    drop((first, second, cpu_only));
}

#[test]
fn reservation_vector_and_legacy_charge_are_both_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    let lease = pool
        .reserve(
            Some(2),
            Some(5 * GIB + 1),
            None,
            None,
            Job::default(),
            &AtomicBool::default(),
        )
        .unwrap()
        .unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 2,
            memory_bytes: 5 * GIB + 1
        }
    );
    assert_eq!(record.weight, 6);
    assert_eq!(record.bytes_per_permit, GIB);
    drop(lease);
    let lease = pool
        .reserve(
            Some(2),
            None,
            None,
            None,
            Job::default(),
            &AtomicBool::default(),
        )
        .unwrap()
        .unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 2,
            memory_bytes: 0
        }
    );
    drop(lease);
    let lease = pool
        .reserve(
            None,
            Some(GIB),
            None,
            None,
            Job::default(),
            &AtomicBool::default(),
        )
        .unwrap()
        .unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 0,
            memory_bytes: GIB
        }
    );
}

#[test]
fn legacy_records_charge_full_weight_on_both_axes() {
    let lease: Lease = serde_json::from_str(
        r#"{"version":1,"weight":4,"priority":"normal","bytes_per_permit":1073741824}"#,
    )
    .unwrap();
    let waiter: Waiting = serde_json::from_str(r#"{"ticket":1,"weight":4,"priority":"normal","domain":"host","domain_capacity":8,"bytes_per_permit":1073741824,"build":null}"#).unwrap();
    let expected = Resources {
        cpu: 4,
        memory_bytes: 4 * GIB,
    };
    assert_eq!(lease.resources(), expected);
    assert_eq!(waiter.resources(), expected);
}

#[test]
fn demand_vectors_keep_legacy_weights_and_unmeasured_memory_guesses() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    for demand in [
        Demand::new("cold", false),
        Demand::new("cold-link", true),
        Demand::nextest("cold-bin", "case"),
    ] {
        let plan = pool.demand_vector(&demand);
        assert!(plan.resources.memory_bytes >= plan.weight * GIB);
        assert_eq!(
            (plan.weight, plan.predicted, plan.source),
            pool.prediction(&demand)
        );
    }
    assert_eq!(
        pool.demand_vector(&Demand::test("cold-suite", None))
            .resources,
        Resources {
            cpu: 4,
            memory_bytes: GIB
        },
        "a cold test binary charges one memory share independently of its CPU guess"
    );
    pool.record_peak("crate", GIB, false).unwrap();
    let mut demand = Demand::new("crate", false);
    demand.threads = Some(4);
    let plan = pool.demand_vector(&demand);
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 4,
            memory_bytes: GIB
        }
    );
    assert_eq!(plan.weight, 4);
    pool.record_cpu(&Demand::test("suite", None).name, 3)
        .unwrap();
    let suite = Demand::test("suite", None);
    pool.record_peak(&suite.name, 2 * GIB, false).unwrap();
    assert_eq!(
        pool.demand_vector(&suite).resources,
        Resources {
            cpu: 3,
            memory_bytes: 2 * GIB
        }
    );
    pool.record_test_history("bin", "case", Some(123), Some(2))
        .unwrap();
    assert_eq!(
        pool.demand_vector(&Demand::nextest("bin", "case"))
            .resources,
        Resources {
            cpu: 2,
            memory_bytes: 123
        }
    );
    let cpu_only = pool_at(dir.path(), 8, 0);
    assert_eq!(
        cpu_only.demand_vector(&demand).resources,
        Resources {
            cpu: 4,
            memory_bytes: 0
        }
    );
}

#[test]
fn demand_vectors_keep_mode_link_window_and_nextest_predictions_in_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let demand = compile_demand("crate", &["--emit=metadata"]);
    pool.record_peak("crate", 1000, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&demand, 200, false, true).unwrap();
    }
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.source, "window");
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 1,
            memory_bytes: 300
        }
    );
    assert_eq!(plan.weight, 3);
    for _ in 0..MIN_LINK_SAMPLES {
        pool.record_link_peak("known [link]", 301, true, None)
            .unwrap();
    }
    let plan = pool.demand_vector(&Demand::new("unknown", true));
    assert_eq!(plan.source, "link-window");
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 1,
            memory_bytes: 301
        }
    );
    assert_eq!(plan.weight, 4);
    pool.record_test_history("bin", "case", Some(123), Some(64))
        .unwrap();
    let plan = pool.demand_vector(&Demand::nextest("bin", "case"));
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 64,
            memory_bytes: 123
        }
    );
    assert_eq!(plan.weight, 32, "legacy charge retains its capacity clamp");
}

#[test]
fn exact_memory_budget_and_legacy_transport_defaults_are_conservative() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_test(dir.path());
    config.scheduler.enabled = true;
    config.scheduler.cpus = 8;
    config.scheduler.reserve_cpus = 2;
    config.scheduler.memory_bytes = Some(12001);
    let pool = Pool::from_config(&config).unwrap();
    let share = 12001 / 6.min(local_cpus(2));
    assert_eq!(pool.capacity, 6);
    assert_eq!(pool.bytes_per_permit, share);
    assert_eq!(pool.memory_capacity, 12001);
    assert_eq!(scheduler_report(&config).memory_capacity, 12001);
    let env = session_environment_with_jobs(&config, None);
    assert!(env.contains(&(SCHED_MEMORY_BYTES_ENV.into(), "12001".into())));
    assert!(env.contains(&(SCHED_SLOT_BYTES_ENV.into(), share.to_string())));
    assert!(env.contains(&(SCHED_SLOTS_ENV.into(), "6".into())));
    assert_eq!(
        Pool::new(dir.path().into(), 6, 2000, SchedulerPriority::Normal).memory_capacity,
        12000
    );
}

#[test]
fn old_and_new_readers_share_records_without_losing_legacy_charges() {
    #[derive(Deserialize)]
    struct OldLease {
        weight: u64,
        bytes_per_permit: u64,
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    pool.record_peak("measured", GIB + 1, false).unwrap();
    let mut demand = Demand::new("measured", false);
    demand.threads = Some(4);
    let permit = pool.admit(&demand).unwrap();
    let bytes = std::fs::read(&permit.path).unwrap();
    let old: OldLease = serde_json::from_slice(&bytes).unwrap();
    let new: Lease = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(old.weight, 4);
    assert_eq!(old.bytes_per_permit, GIB);
    assert!(old.weight >= new.resources().cpu);
    assert!(old.weight * old.bytes_per_permit >= new.resources().memory_bytes);
    // Strip the vector to stand in for an old process's live lease.
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value.as_object_mut().unwrap().remove("cpu");
    value.as_object_mut().unwrap().remove("memory_bytes");
    let legacy: Lease = serde_json::from_value(value).unwrap();
    assert_eq!(
        legacy.resources(),
        Resources {
            cpu: 4,
            memory_bytes: 4 * GIB
        }
    );
    let mut queued = None;
    pool.try_admit_named(
        Resources {
            cpu: 8,
            memory_bytes: GIB,
        },
        8,
        None,
        &mut queued,
        Some(&demand),
    )
    .unwrap();
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].cpu_cap, Some(8));
    assert_eq!(waiting[0].mem_cap, Some(8 * GIB));
    let snapshot = scheduler_snapshot(dir.path(), 8, GIB, true);
    assert!(snapshot.text().contains("charge=4 cores + 1.0 GiB"));
    let activity = snapshot
        .activity
        .iter()
        .find(|item| item.kind == "lease")
        .unwrap();
    assert_eq!(activity.charged_cpu, 4);
    assert_eq!(activity.charged_memory_bytes, GIB + 1);
}

#[test]
fn resource_admission_refuses_arithmetic_overflow() {
    assert!(!fits(u64::MAX, 1, u64::MAX));
    assert!(!fits(u64::MAX - 1, 2, u64::MAX));
    assert!(fits(0, u64::MAX, 1));
}

#[test]
fn new_processes_with_different_capacities_read_exact_oversize_memory() {
    let dir = tempfile::tempdir().unwrap();
    let small = pool_at(dir.path(), 8, GIB);
    let large = pool_at(dir.path(), 128, GIB);
    small.record_peak("oversize", 100 * GIB, false).unwrap();
    let demand = Demand::new("oversize", false);
    let held = small.admit(&demand).expect("oversize request runs alone");
    let records = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(records[0].weight, 8, "retain the old writer-capacity clamp");
    assert_eq!(
        records[0].resources(),
        Resources {
            cpu: 1,
            memory_bytes: 100 * GIB
        }
    );
    assert!(
        vector_attempt(&large, 1, 29 * GIB).is_none(),
        "the larger pool reads 100 GiB, not eight legacy permits"
    );
    let admitted = vector_attempt(&large, 1, 28 * GIB).expect("exactly the remaining memory fits");
    drop((held, admitted));
}

// Pure scalar policy and prediction copied from fe73826 for compatibility
// assertions. This reader deliberately knows no vector or exact-cap fields.
mod legacy {
    use super::*;
    include!("scheduler_legacy_tests.rs");
}

#[test]
fn old_reader_refuses_passing_a_new_memory_limited_domain_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, GIB);
    pool.pressure_domain = "host";
    pool.domain_capacity = 8;
    pool.domain_memory_capacity = local_memory_ceiling(16 * GIB, Some(5 * GIB));
    pool.legacy_domain_capacity = legacy_local_ceiling(16, GIB, 8, Some(5 * GIB));
    let first = vector_attempt(&pool, 1, GIB).unwrap();
    let second = vector_attempt(&pool, 1, GIB).unwrap();
    pool.record_peak("head", 3 * GIB, false).unwrap();
    let demand = Demand::new("head", false);
    let plan = pool.demand_vector(&demand);
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            plan.resources,
            plan.weight,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    let mut value = serde_json::to_value(&waiting[0]).unwrap();
    assert_eq!(value["domain_capacity"], 4);
    assert_eq!(value["domain_cpu_cap"], 8);
    assert_eq!(
        waiting[0].domain_budget(),
        Resources {
            cpu: 8,
            memory_bytes: pool.domain_memory_capacity
        }
    );
    let older: legacy::Waiting = serde_json::from_value(value.clone()).unwrap();
    let live: Vec<legacy::Lease> = scan_leases(&dir.path().join(LEASES_DIR))
        .unwrap()
        .into_iter()
        .map(|lease| serde_json::from_value(serde_json::to_value(lease).unwrap()).unwrap())
        .collect();
    let younger: legacy::Waiting = serde_json::from_value(serde_json::json!({
        "ticket": 2, "weight": 2, "bytes_per_permit": GIB / 2,
        "priority": "normal", "domain": "host", "domain_capacity": 8,
        "global_capacity": 16, "build": null,
    }))
    .unwrap();
    assert_eq!(
        legacy::admission_decision(16, &live, [&older].into_iter(), &younger),
        legacy::AdmissionDecision::Waiting
    );
    // The reviewer observed this unsafe pass before the legacy field was fixed.
    value["domain_capacity"] = serde_json::json!(8);
    let incorrect: legacy::Waiting = serde_json::from_value(value).unwrap();
    assert_eq!(
        legacy::admission_decision(16, &live, [&incorrect].into_iter(), &younger),
        legacy::AdmissionDecision::Passing
    );
    drop((first, second, queued));
}

#[test]
fn missing_exact_domain_caps_fall_back_to_the_legacy_scalar_on_both_axes() {
    let mut record = waiter(1, 3, ("host", 4), None);
    record.bytes_per_permit = GIB;
    let mut value = serde_json::to_value(record).unwrap();
    value.as_object_mut().unwrap().remove("domain_cpu_cap");
    value.as_object_mut().unwrap().remove("domain_memory_cap");
    let mut record: Waiting = serde_json::from_value(value).unwrap();
    assert_eq!(record.domain_cpu_cap, None);
    assert_eq!(record.domain_memory_cap, None);
    assert_eq!(
        record.domain_budget(),
        Resources {
            cpu: 4,
            memory_bytes: 4 * GIB
        }
    );
    record.domain_cpu_cap = Some(8);
    record.domain_memory_cap = Some(17 * GIB / 4);
    assert_eq!(
        record.domain_budget(),
        Resources {
            cpu: 8,
            memory_bytes: 17 * GIB / 4
        }
    );
}

fn assert_legacy_record_fields(
    pool: &Pool,
    demand: Option<&Demand>,
    weight: u64,
    resources: Resources,
) {
    let held = vector_attempt(pool, pool.capacity, 0).unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(resources, weight, None, &mut queued, demand)
            .unwrap()
            .is_none()
    );
    let records = scan_waiters(&pool.dir.join(WAITERS_DIR)).unwrap();
    assert_eq!(records.len(), 1);
    let waiting = &records[0];
    let legacy_waiting: legacy::Waiting =
        serde_json::from_value(serde_json::to_value(waiting).unwrap()).unwrap();
    let name = demand.map(|d| d.name.clone());
    let mode = demand.map(|d| {
        d.compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&d.name, d.links))
    });
    assert_eq!(
        serde_json::to_value(legacy_waiting).unwrap(),
        serde_json::json!({
            "name": name, "mode_key": mode, "ticket": 1, "weight": weight,
            "priority": pool.priority.as_str(), "domain": pool.pressure_domain,
            "domain_capacity": pool.legacy_domain_capacity, "global_capacity": pool.capacity,
            "bytes_per_permit": pool.bytes_per_permit, "build": pool.build,
        })
    );
    assert_eq!(waiting.domain_cpu_cap, Some(pool.domain_capacity));
    assert_eq!(waiting.domain_memory_cap, Some(pool.domain_memory_capacity));
    assert_eq!(waiting.domain_budget().cpu, pool.domain_capacity);
    drop((held, queued));
    let permit = pool
        .try_admit_named(resources, weight, None, &mut None, demand)
        .unwrap()
        .unwrap();
    let lease: legacy::Lease =
        serde_json::from_slice(&std::fs::read(&permit.path).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(lease).unwrap(),
        serde_json::json!({
            "version": 1, "name": name, "mode_key": mode, "weight": weight,
            "priority": pool.priority.as_str(), "build_id": pool.build.as_ref().map(|(id, _)| id),
            "domain": pool.pressure_domain, "bytes_per_permit": pool.bytes_per_permit,
        })
    );
}

#[test]
fn legacy_lease_and_waiter_schema_is_preserved_across_estimator_demands_and_limits() {
    for (unit, local_cpus, local_memory) in [
        (GIB, 8, Some(5 * GIB)),
        (GIB / 2, 8, Some(5 * GIB)),
        (0, 8, Some(5 * GIB)),
        (GIB, 8, Some(64 * GIB)),
        (GIB, 32, Some(GIB)),
        (GIB, 32, None),
        (13, 32, Some(208)),
    ] {
        for priority in [SchedulerPriority::Normal, SchedulerPriority::Low] {
            let dir = tempfile::tempdir().unwrap();
            let mut pool = Pool::new(dir.path().into(), 16, unit, priority);
            assert_eq!(
                pool.legacy_domain_capacity,
                legacy::local_ceiling(
                    16,
                    unit,
                    default_capacity(),
                    crate::util::memory_total_bytes()
                )
            );
            pool.available_memory = || None;
            pool.pressure = false;
            pool.pressure_domain = "host";
            pool.build = Some(("build".into(), 12));
            pool.domain_capacity = 16.min(local_cpus);
            // The old ceiling uses the rounded permit budget even when the
            // exact byte budget crosses the local-memory boundary.
            pool.memory_capacity = 16 * unit + u64::from(unit == 13);
            pool.domain_memory_capacity = local_memory_ceiling(pool.memory_capacity, local_memory);
            pool.legacy_domain_capacity = legacy_local_ceiling(16, unit, local_cpus, local_memory);
            assert_eq!(
                pool.legacy_domain_capacity,
                legacy::local_ceiling(16, unit, local_cpus, local_memory)
            );
            pool.record_peak("measured", 7 * GIB + 1, false).unwrap();
            let mode = compile_demand("mode", &["--emit=metadata"]);
            pool.record_peak("mode", 7 * GIB, false).unwrap();
            for _ in 0..3 {
                pool.record_compile(&mode, GIB + 1, false, true).unwrap();
            }
            pool.record_peak("measured-link", 3 * GIB + 1, true)
                .unwrap();
            for _ in 0..MIN_LINK_SAMPLES {
                pool.record_link_peak("window-sample [link]", 2 * GIB + 1, true, None)
                    .unwrap();
            }
            let suite = Demand::test("suite", None);
            pool.record_peak(&suite.name, 2 * GIB + 1, false).unwrap();
            pool.record_cpu(&suite.name, 3).unwrap();
            pool.record_test_history("bin", "case", Some(GIB + 1), Some(2))
                .unwrap();
            let mut measured = Demand::new("measured", false);
            measured.threads = Some(4);
            for demand in [
                Demand::new("cold", false),
                Demand::new("cold-link", true)
                    .with_link_profile(&[std::ffi::OsString::from("-Clto=fat")]),
                Demand::test("cold-suite", Some(3)),
                Demand::test("default-suite", None),
                Demand::nextest("cold-bin", "case"),
                measured,
                mode,
                Demand::new("measured-link", true),
                Demand::new("window-link", true),
                suite,
                Demand::nextest("bin", "case"),
            ] {
                // Request sizing retains the legacy calculation at the local
                // CPU ceiling, rather than the shared host capacity.
                let host_capacity = pool.capacity;
                pool.capacity = pool.domain_capacity;
                let expected = legacy::prediction(&pool, &demand);
                pool.capacity = host_capacity;
                let plan = pool.demand_vector(&demand);
                if demand.compile_mode.is_none()
                    && !demand.links
                    && !(demand.learns_cpu && plan.predicted.is_none())
                {
                    assert_eq!((plan.weight, plan.predicted), (expected.0, expected.1));
                }
                assert_legacy_record_fields(&pool, Some(&demand), plan.weight, plan.resources);
            }
            let memory = (unit > 0).then_some(3 * unit + 1);
            let reservation_weight = 2.max(memory.map_or(0, |bytes| bytes.div_ceil(unit)));
            assert_eq!(
                pool.reservation_weight(Some(2), memory, None).unwrap(),
                reservation_weight
            );
            assert_legacy_record_fields(
                &pool,
                None,
                reservation_weight,
                Resources {
                    cpu: 2,
                    memory_bytes: memory.unwrap_or(0),
                },
            );
        }
    }
}

#[test]
fn calibrated_windows_preserve_legacy_ledger_fields_against_f47d416() {
    for unit in [0, 10, 100, 1000] {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old = pool_at(old_dir.path(), 100, unit);
        let new = pool_at(new_dir.path(), 100, unit);
        for (index, (peak, oom, success, wrapped)) in [
            (1, false, true, false),
            (99, false, true, false),
            (200, false, false, false),
            (81, false, true, true),
            (1000, false, true, false),
            (81, false, true, false),
            (81, false, true, false),
            (81, false, true, false),
            (80, true, false, false),
            (1200, false, true, true),
            (900, true, false, true),
            (1, true, false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut demand = compile_demand(
                "crate",
                if index % 2 == 0 {
                    &["--emit=metadata"]
                } else {
                    &[]
                },
            );
            demand.count_compile_samples = !wrapped;
            legacy::record_compile(&old, &demand, peak, oom, success).unwrap();
            new.record_compile(&demand, peak, oom, success).unwrap();
            let before = read_ledger(&old.ledger_path());
            let after = read_ledger(&new.ledger_path());
            assert_eq!(before.crates, after.crates, "step={index}, unit={unit}");
            assert_eq!(before.compile_samples, after.compile_samples);
            assert_eq!(before.link_peaks, after.link_peaks);
            assert_eq!(before.profile_link_peaks, after.profile_link_peaks);
        }
        for peak in [1000, 200, 300, 400, 200, 1].into_iter().cycle().take(40) {
            for (key, links, profile) in [
                ("crate [link]", true, None),
                ("other [opt3] [link]", true, Some("opt3")),
                ("suite [test]", false, None),
            ] {
                legacy::record_link_peak(&old, key, peak, links, profile).unwrap();
                new.record_link_peak(key, peak, links, profile).unwrap();
                let before = read_ledger(&old.ledger_path());
                let after = read_ledger(&new.ledger_path());
                assert_eq!(before.crates, after.crates);
                assert_eq!(before.compile_samples, after.compile_samples);
                assert_eq!(before.link_peaks, after.link_peaks);
                assert_eq!(before.profile_link_peaks, after.profile_link_peaks);
            }
        }
    }
}

#[test]
fn calibrated_compile_oom_windows_roll_and_residual_features_are_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    pool.record_compile(&demand, 200, false, true).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key],
        vec![200]
    );
    pool.demand_vector(&demand);
    // A concurrent completion changes the window after this plan was admitted.
    let concurrent = compile_demand("crate", &[]);
    pool.record_compile(&concurrent, 100, false, true).unwrap();
    pool.record_compile(&demand, 400, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert!((ledger.memory_residuals["compile"].last().unwrap() - 2.0_f64.ln()).abs() < 1e-12);
    pool.record_compile(&demand, 900, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows[key], vec![200, 100, 400, 1800]);
    calibrate_kind(&pool, "compile");
    assert!(pool.demand_vector(&demand).resources.memory_bytes >= 1800);
    let mut wrapped = compile_demand("crate", &[]);
    wrapped.count_compile_samples = false;
    pool.record_compile(&wrapped, 9999, false, true).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key],
        vec![200, 100, 400, 1800]
    );
    pool.record_compile(&wrapped, 2000, true, false).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key].last(),
        Some(&4000)
    );
    for _ in 0..16 {
        pool.record_compile(&demand, 100, false, true).unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows[key], vec![100; 16]);
    assert!(pool.demand_vector(&demand).resources.memory_bytes < 1800);
    assert_eq!(ledger.crates["crate"], 9999);
}

#[test]
fn calibrated_link_hierarchy_and_wrapped_failures_preserve_legacy_windows() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = Demand::new("crate", true);
    assert_eq!(pool.demand_vector(&demand).source, "link-floor");
    pool.record_link_measurement("crate [link]", Some(300), true, None, None)
        .unwrap();
    assert_eq!(pool.demand_vector(&demand).source, "legacy");
    assert_eq!(pool.demand_vector(&demand).resources.memory_bytes, 300);
    assert!(
        !read_ledger(&pool.ledger_path())
            .memory_windows
            .contains_key("crate [link]")
    );
    pool.record_link_measurement(
        "crate [link]",
        Some(200),
        true,
        None,
        Some(memory::Sample {
            peak: 200,
            features: None,
            calibrate: true,
        }),
    )
    .unwrap();
    calibrate_kind(&pool, "link");
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.source, "window");
    // One sample of its own: held to its legacy 300 bytes, not the 904-byte bound.
    assert_eq!(plan.resources.memory_bytes, 300);
    pool.record_link_measurement(
        "crate [link]",
        Some(1000),
        true,
        None,
        Some(memory::Sample {
            peak: 1000,
            features: demand.memory_features.take(),
            calibrate: false,
        }),
    )
    .unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows["crate [link]"], vec![200, 1000]);
    assert!(!ledger.memory_residuals.contains_key("link"));
    let profiled = Demand::new("new", true).with_link_profile(&["-Clto=fat".into()]);
    assert_eq!(pool.demand_vector(&profiled).source, "link-floor");
}

#[test]
fn calibrated_stats_show_window_math_and_kind_calibration() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = compile_demand("crate", &[]);
    pool.record_compile(&demand, 100, false, true).unwrap();
    calibrate_kind(&pool, "compile");
    let report = scheduler_snapshot(dir.path(), 100, 100, true);
    let json = serde_json::to_value(&report).unwrap();
    let entry = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == demand.compile_mode.as_ref().unwrap().as_str())
        .unwrap();
    assert_eq!(entry["n"], 1);
    assert_eq!(entry["window_max_bytes"], 100);
    assert_eq!(entry["bound_bytes"], 452);
    // One sample of its own: a light crate is held to the one-permit default.
    assert_eq!(entry["charge_bytes"], 100);
    assert_eq!(entry["source"], "window");
    assert_eq!(
        json["memory_calibration"][0]["sigma_pool"],
        0.5002389229311026
    );
    assert_eq!(json["memory_calibration"][0]["target_p"], 0.95);
    assert_eq!(json["memory_calibration"][0]["residual_count"], 0);
    let text = report.text();
    assert!(
        text.contains("n=1, window max=100 B, bound=452 B"),
        "{text}"
    );
    assert!(text.contains("sigma_pool=0.500000, residuals=0, p=0.95"));
}

#[test]
fn native_filename_collisions_keep_the_legacy_maximum_and_never_teach_windows() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    for name in ["cc:common.cpp", "other-plain-key"] {
        let demand = Demand::new(name, false);
        assert_eq!(pool.demand_vector(&demand).source, "legacy");
        assert_eq!(pool.demand_vector(&demand).resources.memory_bytes, unit);
        for peak in std::iter::once(GIB).chain(std::iter::repeat_n(unit, 16)) {
            pool.record_link_measurement(
                name,
                ledger_peak(peak, false, false, true, unit),
                false,
                None,
                Some(memory::Sample {
                    peak,
                    features: None,
                    calibrate: true,
                }),
            )
            .unwrap();
        }
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(pool.ledger_path()).unwrap()).unwrap();
        assert!(
            !stored["memory_windows"]
                .as_object()
                .unwrap()
                .contains_key(name)
        );
        assert!(stored["memory_log_ratios"].as_object().unwrap().is_empty());
        // Even stale windows from the previous implementation must not retire
        // the filename's maximum or influence the pooled spread on read.
        let mut ledger = read_ledger(&pool.ledger_path());
        ledger.memory_windows.insert(name.into(), vec![unit; 16]);
        std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
        let plan = pool.demand_vector(&demand);
        assert_eq!(plan.predicted, Some(GIB));
        assert_eq!(plan.resources.memory_bytes, GIB);
        assert_eq!(plan.source, "legacy");
        let ledger = read_ledger(&pool.ledger_path());
        assert!(!ledger.memory_windows.contains_key(name));
        assert!(ledger.memory_residuals.is_empty());
        let report = scheduler_snapshot(dir.path(), 100, unit, true);
        let entry = report.entries.iter().find(|e| e.key == name).unwrap();
        assert_eq!(entry.charge_bytes, Some(GIB));
        assert_eq!(entry.source, "legacy");
        assert_eq!(entry.n, 0);
    }
}

#[test]
fn a_cold_compile_does_not_calibrate_from_another_completion_while_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let waiting = compile_demand("crate", &[]);
    assert_eq!(pool.demand_vector(&waiting).source, "default");
    let first = compile_demand("crate", &[]);
    pool.record_compile(&first, 200, false, true).unwrap();
    pool.record_compile(&waiting, 300, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(
        ledger.memory_windows[waiting.compile_mode.as_ref().unwrap()],
        vec![200, 300]
    );
    assert!(ledger.memory_residuals.is_empty());
}

#[test]
fn missing_windows_consult_legacy_keys_before_siblings_and_profile_links() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    let heavy_link = Demand::new("heavy", true).with_link_profile(&[]);
    let mode = compile_demand("crate", &["--emit=metadata"]);
    let sibling = compile_demand("crate", &["--emit=mir"]);
    pool.record_link_peak(
        &ledger_key(&heavy_link.name, true),
        GIB,
        true,
        heavy_link.profile.as_deref(),
    )
    .unwrap();
    for _ in 0..16 {
        pool.record_link_peak("tiny [link]", unit, true, heavy_link.profile.as_deref())
            .unwrap();
        pool.record_compile(&sibling, unit, false, true).unwrap();
    }
    pool.record_peak("crate", 2 * GIB, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&mode, GIB, false, true).unwrap();
    }
    let mut ledger = read_ledger(&pool.ledger_path());
    // Reproduce eviction without dropping the sibling or profile windows.
    ledger
        .memory_windows
        .remove(&ledger_key(&heavy_link.name, true));
    ledger
        .memory_windows
        .remove(mode.compile_mode.as_ref().unwrap());
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    for (demand, expected) in [(&heavy_link, GIB), (&mode, GIB + GIB / 2)] {
        let plan = pool.demand_vector(demand);
        assert_eq!(plan.source, "legacy");
        assert_eq!(plan.resources.memory_bytes, expected);
        let report = scheduler_snapshot(dir.path(), 100, unit, true);
        let key = demand
            .compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&demand.name, true));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap();
        assert_eq!(entry.source, plan.source);
        assert_eq!(entry.charge_bytes, plan.predicted);
    }
}

#[test]
fn an_old_writer_rewrite_preserves_at_least_f47d416_mode_and_link_charges() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    let mut demands = Vec::new();
    // Include untrusted modes (1/2 samples), trusted modes, and different
    // profile links. Old charges include the original headroom/capping rule.
    for count in 1..=4 {
        let name = format!("crate{count}");
        pool.record_peak(&name, 2 * GIB, false).unwrap();
        let mode = compile_demand(&name, &["--emit=metadata"]);
        for _ in 0..count {
            pool.record_compile(&mode, GIB, false, true).unwrap();
        }
        demands.push(mode);
    }
    for flags in [vec![], vec!["-Clto=fat".into()]] {
        let link = Demand::new("heavy", true).with_link_profile(&flags);
        pool.record_link_peak(
            &ledger_key(&link.name, true),
            GIB,
            true,
            link.profile.as_deref(),
        )
        .unwrap();
        for _ in 0..16 {
            pool.record_link_peak("tiny [link]", unit, true, link.profile.as_deref())
                .unwrap();
        }
        demands.push(link);
    }
    // Include the unrelated small link too: check every recorded link key.
    demands.push(Demand::new("tiny", true));
    let mut json = serde_json::to_value(read_ledger(&pool.ledger_path())).unwrap();
    let object = json.as_object_mut().unwrap();
    object.remove("memory_windows");
    object.remove("memory_residuals");
    assert!(!object.contains_key("pooled_spreads"));
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&json).unwrap()).unwrap();
    let report = scheduler_snapshot(dir.path(), 100, unit, true);
    for demand in demands {
        let (_, old_charge, _) = legacy::prediction(&pool, &demand);
        let plan = pool.demand_vector(&demand);
        assert!(
            plan.predicted.unwrap() >= old_charge.unwrap(),
            "{}",
            demand.name
        );
        assert_eq!(plan.source, "legacy");
        let key = demand
            .compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&demand.name, true));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap();
        assert_eq!(entry.source, plan.source);
        assert_eq!(entry.charge_bytes, plan.predicted);
    }
    assert!(read_ledger(&pool.ledger_path()).memory_windows.is_empty());
}

#[test]
fn sibling_residuals_only_use_frozen_successful_unwrapped_admissions() {
    for (succeeded, oom, wrapped) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool_at(dir.path(), 100, 100);
        let sibling = compile_demand("crate", &["--emit=metadata"]);
        pool.record_compile(&sibling, 200, false, true).unwrap();
        let mut demand = compile_demand("crate", &[]);
        demand.count_compile_samples = !wrapped;
        assert_eq!(pool.demand_vector(&demand).source, "sibling");
        let features = demand.sibling_features.get().unwrap();
        assert_eq!(demand.memory_features.get().unwrap().scale, 0.0);
        // A concurrent completion changes both windows before this admission
        // finishes. Neither residual history may use those newer features.
        pool.record_compile(&sibling, 1000, false, true).unwrap();
        let concurrent = compile_demand("crate", &[]);
        pool.record_compile(&concurrent, 250, false, true).unwrap();
        let own_residual_count = read_ledger(&pool.ledger_path())
            .memory_residuals
            .get("compile")
            .map_or(0, Vec::len);
        pool.record_compile(&demand, 300, oom, succeeded).unwrap();
        let ledger = read_ledger(&pool.ledger_path());
        assert_eq!(
            ledger.memory_residuals.get("compile").map_or(0, Vec::len),
            own_residual_count
        );
        if succeeded && !oom && !wrapped {
            assert_eq!(ledger.sibling_residuals.len(), 1);
            assert!(
                (ledger.sibling_residuals[0] - (300.0_f64.ln() - features.mean) / features.scale)
                    .abs()
                    < 1e-12
            );
            assert_eq!(
                ledger.memory_windows[demand.compile_mode.as_ref().unwrap()].last(),
                Some(&300)
            );
        } else {
            assert!(ledger.sibling_residuals.is_empty());
        }
        // Direct recording and an own-window admission do not train siblings.
        let count = ledger.sibling_residuals.len();
        let own = compile_demand("crate", &[]);
        assert_eq!(pool.demand_vector(&own).source, "window");
        assert!(own.sibling_features.get().is_none());
        pool.record_compile(&own, 400, false, true).unwrap();
        assert_eq!(
            read_ledger(&pool.ledger_path()).sibling_residuals.len(),
            count
        );
        let report = scheduler_snapshot(dir.path(), 100, 100, true);
        let calibration = report
            .memory_calibration
            .iter()
            .find(|c| c.kind == "compile-sibling")
            .unwrap();
        assert_eq!(calibration.residual_count, count);
        assert_eq!(calibration.sigma_pool, 0.5);
        assert!(
            report
                .text()
                .contains("compile-sibling: between_mode_spread=0.500000")
        );
    }
}

#[test]
fn sibling_stats_include_the_bound_for_an_unsampled_active_mode() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let sibling = compile_demand("crate", &["--emit=metadata"]);
    pool.record_compile(&sibling, 200, false, true).unwrap();
    let demand = compile_demand("crate", &[]);
    let mode = demand.compile_mode.as_ref().unwrap();
    // Active modes need not have a ledger key yet.
    std::fs::create_dir_all(dir.path().join(WAITERS_DIR)).unwrap();
    std::fs::write(
        dir.path().join(WAITERS_DIR).join("active.json"),
        serde_json::to_vec(&serde_json::json!({
            "pid": std::process::id(), "weight": 2, "ticket": 1,
            "name": "crate", "mode_key": mode,
            "bytes_per_permit": 100, "domain": "test",
            "domain_capacity": 100, "priority": "background", "build": null
        }))
        .unwrap(),
    )
    .unwrap();
    let report = scheduler_snapshot(dir.path(), 100, 100, true);
    let entry = report.entries.iter().find(|e| &e.key == mode).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    let estimate = memory::sibling_estimate(&ledger, "crate", 100).unwrap();
    assert_eq!(entry.source, "sibling");
    assert_eq!(entry.bound_bytes, Some(estimate.bound));
    assert_eq!(entry.q, Some(estimate.q));
    assert_eq!(entry.charge_bytes, Some(estimate.charge));
    assert!(report.text().contains("(sibling)"));
}

#[test]
fn waiting_prediction_refreshes_charge_and_admission_features() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let mut cache = LedgerCache::default();
    let plan = pool.demand_vector_with_ledger(&demand, cache.read(&pool.ledger_path()));
    let live = pool.try_admit(9, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            plan.resources,
            plan.weight,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let ticket = queued.as_ref().unwrap().ticket;
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let refreshed = pool.demand_vector_with_ledger(&demand, cache.read(&pool.ledger_path()));
    assert!(refreshed.resources.memory_bytes < plan.resources.memory_bytes);
    // Still queued: publish the new charge while preserving queue order.
    assert!(
        pool.try_admit_named(
            Resources {
                cpu: 2,
                ..refreshed.resources
            },
            10,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(queued.as_ref().unwrap().ticket, ticket);
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    assert_eq!(
        waiting[0].memory_bytes,
        Some(refreshed.resources.memory_bytes)
    );
    let permit = pool
        .try_admit_named(
            refreshed.resources,
            refreshed.weight,
            None,
            &mut queued,
            Some(&demand),
        )
        .unwrap()
        .unwrap();
    ledger.memory_windows.insert(key.clone(), vec![1000; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    pool.record_compile(&demand, 20, false, true).unwrap();
    let recorded = read_ledger(&pool.ledger_path());
    assert!((recorded.memory_residuals["compile"].last().unwrap() - 2.0_f64.ln()).abs() < 1e-12);
    drop((permit, live));
}

#[test]
#[cfg(unix)]
fn ledger_cache_notices_atomic_replacement_with_same_time_and_size() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER_FILE);
    let mut ledger = MemoryLedger::default();
    ledger.crates.insert("crate".into(), 100);
    crate::util::write_advisory(&path, &serde_json::to_vec(&ledger).unwrap()).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mut cache = LedgerCache::default();
    assert_eq!(cache.read(&path).crates["crate"], 100);
    ledger.crates.insert("crate".into(), 200);
    let mut replacement = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    replacement
        .write_all(&serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    crate::filetime_compat::set_file_mtime(
        replacement.path(),
        crate::filetime_compat::modified(&metadata),
    )
    .unwrap();
    replacement.persist(&path).unwrap();
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(metadata.len(), after.len());
    assert_eq!(metadata.modified().unwrap(), after.modified().unwrap());
    assert_eq!(cache.read(&path).crates["crate"], 200);
}

#[test]
fn ledger_cache_bounds_staleness_when_file_metadata_does_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER_FILE);
    let mut ledger = MemoryLedger::default();
    ledger.crates.insert("crate".into(), 100);
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mut cache = LedgerCache::default();
    assert_eq!(cache.read(&path).crates["crate"], 100);
    ledger.crates.insert("crate".into(), 200);
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    crate::filetime_compat::set_file_mtime(&path, crate::filetime_compat::modified(&metadata))
        .unwrap();
    assert!(cache.stamp == LedgerStamp::read(&path));
    assert_eq!(cache.read(&path).crates["crate"], 100);
    cache.loaded_at = Some(Instant::now() - LEDGER_CACHE_MAX_AGE);
    assert_eq!(cache.read(&path).crates["crate"], 200);
}

#[test]
fn a_waiting_admission_plan_refreshes_when_history_changes() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let mut cache = None;
    let first = pool.admission_plan(&demand, &mut cache);
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let mut state = AdmissionState::new(100, Shape::Rigid);
    assert!(
        pool.try_admit_state(
            first.resources,
            first.weight,
            first.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );

    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let changed = pool.admission_plan(&demand, &mut cache);
    assert!(changed.resources.memory_bytes < first.resources.memory_bytes);
    assert_eq!(demand.memory_features.get().unwrap().mean, 10.0_f64.ln());
    assert!(
        pool.try_admit_state(
            changed.resources,
            changed.weight,
            changed.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_some()
    );
    drop(held);
}

#[test]
fn a_waiting_compile_refreshes_its_plan_before_admission() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap().clone();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let ledger_path = pool.ledger_path();
    thread_local! {
        static QUEUED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }
    let (queued, published) = std::sync::mpsc::channel();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        QUEUED.set(Some(queued));
        RECORD_AFTER_WRITE.set(Some(|path| {
            if path.parent().and_then(Path::file_name) == Some(WAITERS_DIR.as_ref()) {
                RECORD_AFTER_WRITE.set(None);
                QUEUED.take().unwrap().send(()).unwrap();
            }
        }));
        let _permit = pool.admit(&demand).unwrap();
        let admission = demand.observation.get().unwrap();
        send.send((
            admission.resources.memory_bytes,
            demand.memory_features.get().unwrap().mean,
        ))
        .unwrap();
    });
    published
        .recv_timeout(Duration::from_secs(30))
        .expect("the compile published its waiter");
    ledger.memory_windows.insert(key, vec![10; 4]);
    // Windows refuses to replace a file the waiting compile has open while it
    // rereads history; production drops such a write, the test retries it.
    let contents = serde_json::to_vec(&ledger).unwrap();
    let mut written = crate::util::write_advisory(&ledger_path, &contents);
    for _ in 0..500 {
        if written.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        written = crate::util::write_advisory(&ledger_path, &contents);
    }
    written.unwrap();

    let admitted = receive.recv_timeout(Duration::from_secs(30));
    // Always release the blocker so a stale plan fails without stranding a worker.
    drop(held);
    worker.join().unwrap();
    let (memory, mean) = admitted.expect("the refreshed compile fits beside the held permit");
    assert!(memory <= 100);
    assert_eq!(mean, 10.0_f64.ln());
}

#[test]
fn waiting_prediction_is_reused_until_ledger_reload() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let mut cache = LedgerCache::default();
    let predictions = std::cell::Cell::new(0);
    let predict = |ledger: &MemoryLedger| {
        predictions.set(predictions.get() + 1);
        pool.demand_vector_with_ledger(&demand, ledger)
    };
    let first = cache.prediction(&pool.ledger_path(), predict);
    let features = demand.memory_features.get().unwrap();
    for _ in 0..10 {
        let reused = cache.prediction(&pool.ledger_path(), predict);
        assert_eq!(reused.resources, first.resources);
        assert_eq!(reused.weight, first.weight);
        assert_eq!(reused.predicted, first.predicted);
        assert_eq!(reused.source, first.source);
    }
    assert_eq!(predictions.get(), 1);
    // Expiry with identical content recomputes once without changing the plan
    // or its admission-time calibration features.
    cache.loaded_at = Some(Instant::now() - LEDGER_CACHE_MAX_AGE);
    let same = cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 2);
    assert_eq!(same.resources, first.resources);
    assert_eq!(same.weight, first.weight);
    assert_eq!(same.predicted, first.predicted);
    assert_eq!(same.source, first.source);
    assert_eq!(demand.memory_features.get().unwrap().mean, features.mean);
    assert_eq!(demand.memory_features.get().unwrap().scale, features.scale);
    cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 2);
    // A changed ledger refreshes both the charge and the frozen denominator.
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let changed = cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 3);
    assert!(changed.resources.memory_bytes < first.resources.memory_bytes);
    assert_eq!(demand.memory_features.get().unwrap().mean, 10.0_f64.ln());
}

#[test]
fn repredicted_waiter_gate_logs_current_charge_and_dequeues_old_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 10, 100);
    pool.events = true;
    pool.clock = || 1_000;
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    let plan = pool.demand_vector_with_ledger(&demand, &ledger);
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let mut state = AdmissionState::new(100, Shape::Rigid);
    assert!(
        pool.try_admit_state(
            plan.resources,
            plan.weight,
            plan.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let ticket = state.queued.as_ref().unwrap().ticket;
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    let refreshed = pool.demand_vector_with_ledger(&demand, &ledger);
    assert!(refreshed.resources.memory_bytes < plan.resources.memory_bytes);
    pool.available_memory = || Some(crate::util::Available::host(0));
    for _ in 0..2 {
        assert!(
            pool.try_admit_state(
                refreshed.resources,
                refreshed.weight,
                refreshed.predicted,
                &mut state,
                Some(&demand)
            )
            .unwrap()
            .is_none()
        );
    }
    assert!(state.queued.is_none());
    let events: Vec<serde_json::Value> =
        std::fs::read_to_string(dir.path().join("decisions.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let gated: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "gated")
        .collect();
    assert_eq!(gated.len(), 1, "same-reason retry is suppressed");
    assert_eq!(gated[0]["memory_bytes"], refreshed.resources.memory_bytes);
    assert_eq!(gated[0]["first_arrival_ms"], 100);
    assert_eq!(gated[0]["reason"], "available-memory");
    let dequeued = events
        .iter()
        .find(|event| event["event"] == "dequeued")
        .unwrap();
    assert_eq!(dequeued["memory_bytes"], plan.resources.memory_bytes);
    assert_eq!(dequeued["ticket"], ticket);
    assert_eq!(dequeued["first_arrival_ms"], 100);
    assert_eq!(dequeued["waited_ms"], 900);
    drop(held);
}

#[test]
fn nextest_admission_reads_only_per_test_history() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 100);
    pool.record_test_history("project/bin", "case", Some(350), Some(3))
        .unwrap();
    let demand = Demand::nextest("project/bin", "case");
    let mut cache = None;
    let plan = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 3,
            memory_bytes: 350
        }
    );
    LEDGER_READS.with(|reads| reads.set(0));
    let permit = pool.admit(&demand).unwrap();
    // One read, for its class's run-time prediction: no compiler history.
    assert_eq!(LEDGER_READS.with(|reads| reads.get()), 1);
    let observation = demand.observation.get().unwrap();
    assert_eq!(observation.resources, plan.resources);
    assert_eq!(observation.source, "test-history");
    drop(permit);
    // Per-test history changes must be visible without a compiler-ledger reload.
    pool.record_test_history("project/bin", "case", Some(450), Some(4))
        .unwrap();
    let refreshed = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    assert_eq!(
        refreshed.resources,
        Resources {
            cpu: 4,
            memory_bytes: 450
        }
    );
}

#[test]
fn cpu_only_compile_admission_does_not_read_compiler_history() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let demand = compile_demand("crate", &[]);
    let mut cache = None;
    let plan = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    LEDGER_READS.with(|reads| reads.set(0));
    let permit = pool.admit(&demand).unwrap();
    // One read, for its class's run-time prediction: no memory history.
    assert_eq!(LEDGER_READS.with(|reads| reads.get()), 1);
    assert_eq!(demand.observation.get().unwrap().resources, plan.resources);
    assert_eq!(plan.resources.memory_bytes, 0);
    drop(permit);
}

#[test]
fn a_released_flight_can_still_publish() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = flight_at(dir.path(), "rustc", "release").unwrap();
    first.release();
    let second = flight_at(dir.path(), "rustc", "release").unwrap();
    assert!(!second.waited());
    first.leave("published after release");
    drop(second);
    assert_eq!(
        flight_at(dir.path(), "rustc", "release")
            .unwrap()
            .inherited(),
        Some("published after release")
    );
}

#[test]
fn an_unpublished_holder_does_not_release_its_waiter_on_a_miss() {
    for old_record in [None, Some("unchanged prediction")] {
        let dir = tempfile::tempdir().unwrap();
        if let Some(payload) = old_record {
            let previous = flight_at(dir.path(), "rustc", "unchanged").unwrap();
            previous.leave(payload);
        }
        let holder = flight_at(dir.path(), "rustc", "unchanged").unwrap();
        let mut waiter = flight_at_inner(
            dir.path(),
            "rustc",
            "unchanged",
            "crate",
            FlightWait::default(),
            || drop(holder),
            |_| {},
        )
        .unwrap();
        assert!(!waiter.published_while_waiting());
        waiter.finish_restore(false);
        let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
        assert!(!probe.try_lock().unwrap());
    }
}

#[test]
fn a_flight_wait_warns_once() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "notice").unwrap();
    let mut messages = Vec::new();
    // The notice is checked before each lock attempt, so a zero threshold
    // fires on the first pass whatever the scheduling, and the holder is gone
    // by then so the wait ends there.
    let waiter = flight_at_inner(
        dir.path(),
        "rustc",
        "notice",
        "example_crate",
        FlightWait {
            notice: Duration::ZERO,
            limit: None,
        },
        || drop(holder),
        |message| messages.push(message.to_owned()),
    )
    .unwrap();
    assert!(waiter.waited());
    assert_eq!(messages.len(), 1, "one notice: {messages:?}");
    assert!(messages[0].contains("example_crate"));
}

#[test]
fn a_flight_wait_times_out_without_a_phantom_holder() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "timeout").unwrap();
    let mut messages = Vec::new();
    let result = flight_at_inner(
        dir.path(),
        "rustc",
        "timeout",
        "example_crate",
        FlightWait {
            notice: Duration::MAX,
            limit: Some(Duration::from_millis(35)),
        },
        || {},
        |message| messages.push(message.to_owned()),
    );
    assert!(result.is_err());
    assert_eq!(messages.len(), 1, "one timeout warning: {messages:?}");
    assert!(messages[0].contains("stopped waiting"));
    assert!(messages[0].contains("example_crate"));
    drop(holder);
    let next = flight_at(dir.path(), "rustc", "timeout").unwrap();
    assert!(!next.waited());
}

#[test]
fn flight_wait_limit_uses_the_previous_compiler_duration() {
    for (payload, expected) in [
        ("{}", 600),
        ("not json", 600),
        (r#"{"compiler_duration_ns":1000000000}"#, 600),
        (r#"{"compiler_duration_ns":200000000000}"#, 800),
        (r#"{"compiler_duration_ns":-1}"#, 600),
    ] {
        let record = serde_json::to_vec(&FlightRecord {
            version: FLIGHT_VERSION,
            adapter: "rustc".into(),
            invocation: "limit".into(),
            payload: payload.into(),
            attempt: None,
        })
        .unwrap();
        assert_eq!(
            flight_wait_limit(Some(&record)),
            Duration::from_secs(expected)
        );
    }
    assert_eq!(flight_wait_limit(None), FLIGHT_WAIT_MIN);
}

#[test]
fn a_holder_publishing_before_the_waiter_arrives_releases_it_on_a_miss() {
    for adapter in ["rustc", "cc"] {
        let dir = tempfile::tempdir().unwrap();
        let holder = flight_at(dir.path(), adapter, "early").unwrap();
        holder.leave("already published");
        let mut waiter = flight_at_inner(
            dir.path(),
            adapter,
            "early",
            "crate",
            FlightWait::default(),
            || drop(holder),
            |_| {},
        )
        .unwrap();
        assert!(waiter.waited());
        assert_eq!(waiter.inherited(), Some("already published"));
        assert!(waiter.published_while_waiting());
        waiter.finish_restore(false);
        let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
        assert!(
            probe.try_lock().unwrap(),
            "{adapter} waiter must compile in parallel"
        );
    }
}

#[test]
fn legacy_predictions_do_not_release_waiters_on_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "legacy").unwrap();
    holder.leave("old format");
    let path = record_path(&holder.path);
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("attempt");
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    let mut waiter = flight_at_inner(
        dir.path(),
        "rustc",
        "legacy",
        "crate",
        FlightWait::default(),
        || drop(holder),
        |_| {},
    )
    .unwrap();
    assert_eq!(waiter.inherited(), Some("old format"));
    assert!(!waiter.published_while_waiting());
    waiter.finish_restore(false);
    let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
    assert!(!probe.try_lock().unwrap());
}

#[test]
fn a_released_publish_is_not_attributed_to_the_current_holder() {
    let dir = tempfile::tempdir().unwrap();
    let mut released = flight_at(dir.path(), "cc", "late").unwrap();
    released.release();
    let holder = flight_at(dir.path(), "cc", "late").unwrap();
    released.leave("late publication from an earlier attempt");
    let mut waiter = flight_at_inner(
        dir.path(),
        "cc",
        "late",
        "file.c",
        FlightWait::default(),
        || drop(holder),
        |_| {},
    )
    .unwrap();
    assert!(waiter.inherited().is_some());
    assert!(!waiter.published_while_waiting());
    waiter.finish_restore(false);
    let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
    assert!(!probe.try_lock().unwrap());
}

#[test]
fn a_compiler_beneath_a_permit_holder_does_not_ask_for_a_second_permit() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 1, 0);
    pool.build = Some(("nested-build".into(), 1));
    pool.export_permit_marker = true;
    let outer = pool.admit(&Demand::new("outer", false)).unwrap();
    // The outer admission must hand the marker to the compiler it runs.
    let mut child = std::process::Command::new("true");
    outer.mark_held(&mut child);
    let marked = child
        .get_envs()
        .find(|(name, _)| *name == SCHED_PERMIT_HELD_ENV);
    assert_eq!(
        marked.and_then(|(_, value)| value),
        Some("nested-build".as_ref())
    );
    // A nested mbx-rustc inherits it. Without this it would block forever on
    // this one-slot pool, since the only slot is held by its own parent.
    assert!(
        pool.admit_unless_held(&Demand::new("inner", false), Some("nested-build"))
            .is_none()
    );
    drop(outer);
}

const PASS_BUDGET: Resources = Resources {
    cpu: 18,
    memory_bytes: 108 * GIB,
};

/// A one-build, one-domain, low-priority request as an admission pass sees
/// it; without `handoff` it comes from a version that admits only itself.
fn pass_record(ticket: u64, cpu: u64, memory_bytes: u64, handoff: bool) -> Waiting {
    let mut record = waiter(
        ticket,
        cpu,
        ("host", PASS_BUDGET.cpu),
        Some(("run", PASS_BUDGET.cpu)),
    );
    record.cpu = Some(cpu);
    record.memory_bytes = Some(memory_bytes);
    record.priority = "low".into();
    record.global_capacity = Some(PASS_BUDGET.cpu);
    record.cpu_cap = Some(PASS_BUDGET.cpu);
    record.mem_cap = Some(PASS_BUDGET.memory_bytes);
    record.domain_cpu_cap = Some(PASS_BUDGET.cpu);
    record.domain_memory_cap = Some(PASS_BUDGET.memory_bytes);
    record.handoff = handoff.then_some(Handoff {
        budget: PASS_BUDGET,
        gate: None,
    });
    record.shape = handoff.then_some(Shape::Rigid);
    record
}

/// The ticket a request that has not queued yet carries.
const NEW: u64 = u64::MAX;

struct PassCase<'a> {
    name: &'static str,
    /// CPU and memory of each live lease.
    live: Vec<(u64, u64)>,
    queue: Vec<Waiting>,
    request: Waiting,
    context: PassContext<'a>,
    /// Granted tickets in grant order, `true` marking the caller's request,
    /// with the cores each grant holds.
    granted: Vec<(u64, bool, u64)>,
}

fn pass_grants(case: &PassCase<'_>) -> Vec<(u64, bool, u64)> {
    let live = case
        .live
        .iter()
        .map(|&(cpu, memory)| Lease::from(&pass_record(0, cpu, memory, true)))
        .collect();
    let handoff = case
        .request
        .handoff
        .expect("a caller always publishes its handoff");
    let pass = admission_pass(
        live,
        &case.queue,
        case.request.clone(),
        handoff,
        case.context,
        false,
    );
    pass.grants
        .iter()
        .map(|grant| {
            let cores = pass.live[grant.live_before].resources().cpu;
            match grant.grantee {
                Grantee::Queued(index) => (pass.queue[index].ticket, false, cores),
                Grantee::Request => (pass.request.ticket, true, cores),
            }
        })
        .collect()
}

#[test]
fn an_admission_pass_grants_what_the_pool_rule_admits() {
    let idle = PassContext {
        now_ms: 0,
        available_memory: None,
        single: false,
    };
    let aging = PassContext {
        now_ms: AGING_MS,
        ..idle
    };
    let available = crate::util::Available::host(GIB);
    let short = PassContext {
        available_memory: Some(MemoryGate {
            available: &available,
            dir: Path::new(""),
            contains: listed,
        }),
        ..idle
    };
    let small = |ticket| pass_record(ticket, 1, 0, true);
    let rigid = |ticket, cpu| pass_record(ticket, cpu, 0, true);
    let moldable = |ticket, cpu| Waiting {
        shape: Some(Shape::Moldable),
        ..pass_record(ticket, cpu, 0, true)
    };
    let aged = |record: Waiting| Waiting {
        first_arrival_ms: Some(0),
        ..record
    };
    let predicted = |ms: u64, record: Waiting| Waiting {
        predicted_ms: Some(ms),
        ..record
    };
    let elsewhere = |record: Waiting| Waiting {
        domain: "other".into(),
        ..record
    };
    let gated = Waiting {
        handoff: Some(Handoff {
            budget: PASS_BUDGET,
            gate: Some(Gate {
                bytes: 2 * GIB,
                until_ms: 10_000,
            }),
        }),
        ..pass_record(1, 1, 2 * GIB, true)
    };
    let normal = Waiting {
        priority: "normal".into(),
        ..small(NEW)
    };
    let at = |priority: &str, record: Waiting| Waiting {
        priority: priority.into(),
        ..record
    };
    let at_its_build_ceiling = aged(Waiting {
        build: Some(("run".into(), 2)),
        ..rigid(1, 2)
    });
    let at_its_domain_ceiling = aged(Waiting {
        domain_cpu_cap: Some(2),
        ..rigid(1, 2)
    });
    let in_another_build = Waiting {
        build: Some(("other".into(), PASS_BUDGET.cpu)),
        ..small(NEW)
    };
    let cases = [
        PassCase {
            name: "the recorded wedge: a head that fits but has not polled",
            // 02:06:20Z: twelve cores free while ticket 4946 waited at the
            // head for 122 s and younger tests passed it one at a time.
            live: vec![(1, GIB); 6],
            queue: [4946].into_iter().chain(4948..=4960).map(small).collect(),
            request: small(NEW),
            context: idle,
            granted: [4946]
                .into_iter()
                .chain(4948..=4958)
                .map(|ticket| (ticket, false, 1))
                .collect(),
        },
        PassCase {
            name: "a younger request passes an older rigid one that does not fit",
            live: vec![(1, 0); 17],
            queue: vec![rigid(1, 4)],
            request: small(NEW),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "an older moldable one starts on the one core that is free",
            live: vec![(1, 0); 17],
            queue: vec![moldable(1, 4)],
            request: small(NEW),
            context: idle,
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "and on all it asked for once they are free",
            live: vec![(1, 0); 14],
            queue: vec![moldable(1, 4)],
            request: small(NEW),
            context: idle,
            granted: vec![(1, false, 4)],
        },
        PassCase {
            name: "an aged request short of the pool holds back every request behind it",
            live: vec![(1, 0); 17],
            queue: vec![aged(rigid(1, 4))],
            request: small(NEW),
            context: aging,
            granted: vec![],
        },
        PassCase {
            name: "but not normal work, which goes before it",
            live: vec![(1, 0); 17],
            queue: vec![aged(rigid(1, 4))],
            request: normal.clone(),
            context: aging,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "normal work goes before an older low request",
            live: vec![(1, 0); 17],
            queue: vec![small(1)],
            request: normal,
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "an aged request short only of its build's ceiling holds back only that build",
            live: vec![(2, 0)],
            queue: vec![at_its_build_ceiling, small(2)],
            request: in_another_build,
            context: aging,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "one short only of its domain's ceiling holds back that domain",
            live: vec![(2, 0)],
            queue: vec![at_its_domain_ceiling.clone(), small(2)],
            request: small(NEW),
            context: aging,
            granted: vec![],
        },
        PassCase {
            name: "and leaves other domains their room",
            live: vec![(2, 0)],
            queue: vec![at_its_domain_ceiling],
            request: elsewhere(small(NEW)),
            context: aging,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "another memory domain's request is left to that domain",
            live: vec![],
            queue: vec![elsewhere(small(1))],
            request: small(NEW),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "which keeps the room it could start on",
            live: vec![(1, 0); 17],
            queue: vec![elsewhere(small(1))],
            request: small(NEW),
            context: idle,
            granted: vec![],
        },
        PassCase {
            name: "a version that admits only itself is left to its own rule",
            live: vec![(1, 0); 14],
            queue: vec![pass_record(1, 2, 0, false), pass_record(2, 2, 0, true)],
            request: small(NEW),
            context: idle,
            granted: vec![(2, false, 2), (NEW, true, 1)],
        },
        PassCase {
            name: "a moldable request on an idle pool starts on all of it, not more",
            live: vec![],
            queue: vec![],
            request: moldable(NEW, 20),
            context: idle,
            granted: vec![(NEW, true, 18)],
        },
        PassCase {
            name: "aged requests go oldest first, whatever their tickets",
            live: vec![(1, 0); 17],
            queue: vec![
                Waiting {
                    first_arrival_ms: Some(10),
                    ..small(1)
                },
                aged(small(2)),
            ],
            request: small(NEW),
            context: PassContext {
                now_ms: AGING_MS + 10,
                ..idle
            },
            granted: vec![(2, false, 1)],
        },
        PassCase {
            name: "pressure recovery grants one request per pass",
            live: vec![],
            queue: vec![small(1), small(2)],
            request: small(NEW),
            context: PassContext {
                single: true,
                ..idle
            },
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "a queued request's memory gate holds it while memory is short",
            live: vec![(1, 0)],
            queue: vec![gated.clone()],
            request: small(NEW),
            context: short,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "and lets it go at its deadline",
            live: vec![(1, 0)],
            queue: vec![gated],
            request: small(NEW),
            context: PassContext {
                now_ms: 10_000,
                ..short
            },
            granted: vec![(1, false, 1), (NEW, true, 1)],
        },
        PassCase {
            name: "the caller's published record is superseded by its request",
            live: vec![],
            queue: vec![small(3), small(5)],
            request: pass_record(5, 2, 0, true),
            context: idle,
            granted: vec![(3, false, 1), (5, true, 2)],
        },
        PassCase {
            name: "a younger request predicted shorter goes before an older, longer one",
            live: vec![(1, 0); 17],
            queue: vec![predicted(600_000, small(1))],
            request: predicted(1_000, small(NEW)),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "an aged request still goes before a shorter, younger one",
            live: vec![(1, 0); 17],
            queue: vec![aged(predicted(600_000, small(1)))],
            request: predicted(1_000, small(NEW)),
            context: aging,
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "requests that aged together go by ticket, whatever their predictions",
            live: vec![(1, 0); 17],
            queue: vec![
                aged(predicted(600_000, small(1))),
                aged(predicted(1_000, small(2))),
            ],
            request: small(NEW),
            context: aging,
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "an unpredicted request goes after the predicted ones of its priority",
            live: vec![(1, 0); 17],
            queue: vec![small(1)],
            request: predicted(600_000, small(NEW)),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "interactive work goes before an older, shorter gate request",
            live: vec![(1, 0); 17],
            queue: vec![at("normal", predicted(1_000, small(1)))],
            request: at("interactive", predicted(600_000, small(NEW))),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "with a gate leaf and an interactive leaf both waiting, the interactive one goes first",
            live: vec![(1, 0); 17],
            queue: vec![at("normal", small(1)), at("interactive", small(2))],
            request: small(NEW),
            context: idle,
            granted: vec![(2, false, 1)],
        },
        PassCase {
            name: "fresh interactive work goes before an aged gate request: each band waits for the bands above it",
            live: vec![(1, 0); 17],
            queue: vec![aged(at("normal", small(1)))],
            request: at("interactive", small(NEW)),
            context: aging,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "interactive work goes before an older low request",
            live: vec![(1, 0); 17],
            queue: vec![small(1)],
            request: at("interactive", small(NEW)),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "a priority this version does not know goes with low, never failing the pass",
            live: vec![(1, 0); 17],
            queue: vec![at("urgent", small(1))],
            request: predicted(1_000, small(NEW)),
            context: idle,
            granted: vec![(NEW, true, 1)],
        },
    ];
    for case in &cases {
        assert_eq!(pass_grants(case), case.granted, "{}", case.name);
    }
}

#[test]
fn a_reservation_gathers_its_minimum_before_it_starts() {
    let gathering = PassContext {
        now_ms: 1_000,
        available_memory: None,
        single: false,
    };
    let at = |now_ms| PassContext {
        now_ms,
        ..gathering
    };
    // A `normal` reservation of one run's endpoint (`party`), asked at 0.
    let reservation = |ticket, cpu, party: &str| Waiting {
        shape: Some(Shape::Moldable),
        priority: "normal".into(),
        first_arrival_ms: Some(0),
        party: Some(party.into()),
        ..pass_record(ticket, cpu, 0, true)
    };
    // cargo-test-host: the whole pool asked, four cores its least, no
    // prediction, so the run's short leaves sort before it.
    let suite = |ticket| Waiting {
        min: Some(4),
        ..reservation(ticket, 18, "gate")
    };
    // A short leaf of a run, asked later: `cpu` cores, predicted at a second.
    let leaf_of = |ticket, cpu, party| Waiting {
        predicted_ms: Some(1_000),
        first_arrival_ms: Some(1_000),
        ..reservation(ticket, cpu, party)
    };
    // One of one core.
    let leaf = |ticket, party| leaf_of(ticket, 1, party);
    // A later low request, rigid, of a Cargo build no run names.
    let low = |ticket| Waiting {
        first_arrival_ms: Some(1_000),
        ..pass_record(ticket, 1, 0, true)
    };
    let cases = [
        PassCase {
            name: "short of its minimum, it gathers rather than start on the one core free",
            live: vec![(1, 0); 17],
            queue: vec![],
            request: suite(NEW),
            context: gathering,
            granted: vec![],
        },
        PassCase {
            name: "with three more freed, it starts on the four, ahead of a later leaf of its run",
            live: vec![(1, 0); 14],
            queue: vec![suite(1)],
            request: leaf(NEW, "gate"),
            context: gathering,
            granted: vec![(1, false, 4)],
        },
        PassCase {
            name: "while it gathers, a later low request waits",
            live: vec![(1, 0); 17],
            queue: vec![suite(1)],
            request: low(NEW),
            context: gathering,
            granted: vec![],
        },
        PassCase {
            name: "and so does a later leaf of its own run",
            live: vec![(1, 0); 17],
            queue: vec![suite(1)],
            request: leaf(NEW, "gate"),
            context: gathering,
            granted: vec![],
        },
        PassCase {
            name: "but a leaf of another run is admitted",
            live: vec![(1, 0); 17],
            queue: vec![suite(1)],
            request: leaf(NEW, "other"),
            context: gathering,
            granted: vec![(NEW, true, 1)],
        },
        PassCase {
            name: "an earlier leaf of its own run is not held",
            live: vec![(1, 0); 16],
            queue: vec![
                Waiting {
                    first_arrival_ms: Some(0),
                    ..leaf(1, "gate")
                },
                suite(2),
            ],
            request: low(NEW),
            context: gathering,
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "a reservation in a Cargo build is not passed by that build's later compiles",
            live: vec![(1, 0); 17],
            queue: vec![Waiting {
                party: Some("run".into()),
                ..suite(1)
            }],
            request: Waiting {
                priority: "normal".into(),
                predicted_ms: Some(1_000),
                ..low(NEW)
            },
            context: gathering,
            granted: vec![],
        },
        PassCase {
            name: "a millisecond short of the aging bound it still gathers",
            live: vec![(1, 0); 17],
            queue: vec![suite(1)],
            request: low(NEW),
            context: at(AGING_MS - 1),
            granted: vec![],
        },
        PassCase {
            name: "at the aging bound it starts on what is free",
            live: vec![(1, 0); 17],
            queue: vec![suite(1)],
            request: low(NEW),
            context: at(AGING_MS),
            granted: vec![(1, false, 1)],
        },
        PassCase {
            name: "with its minimum free it starts at once on all that is free, its ask a ceiling",
            live: vec![(1, 0); 8],
            queue: vec![suite(1)],
            request: low(NEW),
            context: gathering,
            granted: vec![(1, false, 10)],
        },
        PassCase {
            name: "a minimum above its build's ceiling waits only for that ceiling",
            live: vec![],
            queue: vec![Waiting {
                build: Some(("suite".into(), 2)),
                ..suite(1)
            }],
            request: low(NEW),
            context: gathering,
            granted: vec![(1, false, 2), (NEW, true, 1)],
        },
        PassCase {
            // Each would hold the other: the leaf asked after the suite, the
            // suite comes after the leaf. The one ahead in the order goes.
            name: "two gatherers of one run never hold each other back",
            live: vec![(1, 0); 14],
            queue: vec![suite(1)],
            request: Waiting {
                min: Some(2),
                ..leaf_of(NEW, 2, "gate")
            },
            context: gathering,
            granted: vec![(NEW, true, 2)],
        },
        PassCase {
            name: "a minimum of one is no minimum",
            live: vec![(1, 0); 17],
            queue: vec![Waiting {
                min: Some(1),
                ..suite(1)
            }],
            request: low(NEW),
            context: gathering,
            granted: vec![(1, false, 1)],
        },
    ];
    let failed: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let granted = pass_grants(case);
            (granted != case.granted).then(|| {
                format!(
                    "{}: granted {granted:?}, expected {:?}",
                    case.name, case.granted
                )
            })
        })
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// The `predicted_ms` of each admission in `dir`'s decision log, by name.
fn admitted_predictions(dir: &Path) -> Vec<(String, Option<u64>)> {
    std::fs::read_to_string(dir.join("decisions.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|row| row["event"] == "admitted")
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_owned(),
                row.get("predicted_ms").and_then(serde_json::Value::as_u64),
            )
        })
        .collect()
}

#[test]
fn a_recorded_run_predicts_the_next_request_of_its_class() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 4, 0);
    let admit = |demand: &Demand| drop(pool.admit(demand).unwrap());
    let first = Demand::new("first", false);
    admit(&first);
    pool.observe(&first, &ExitStatus::default(), None);
    admit(&Demand::new("first", false));
    // An unseen compile takes the median of the compiles' medians; a link
    // has no history of its kind yet.
    admit(&Demand::new("second", false));
    admit(&Demand::new("first", true));
    let admitted = admitted_predictions(dir.path());
    let names: Vec<&str> = admitted.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["first", "first", "second", "first"]);
    assert_eq!(admitted[0].1, None, "nothing of its class has run");
    let recorded = admitted[1].1.expect("the first run was recorded");
    assert_eq!(admitted[2].1, Some(recorded), "the kind's median");
    assert_eq!(admitted[3].1, None, "no link has run");
}

/// The priority and decay of each admission in `dir`'s decision log, by name.
fn admitted_bands(dir: &Path) -> Vec<(String, String, Option<serde_json::Value>)> {
    std::fs::read_to_string(dir.join("decisions.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|row| row["event"] == "admitted")
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_owned(),
                row["priority"].as_str().unwrap().to_owned(),
                row.get("decayed").cloned(),
            )
        })
        .collect()
}

#[test]
fn an_interactive_request_decays_by_its_jobs_age_when_it_asks() {
    const NOW: u64 = 1_000_000;
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, 0);
    pool.clock = || NOW;
    pool.priority = SchedulerPriority::Interactive;
    for (name, started) in [
        ("unstarted", None),
        ("fresh", Some(NOW - INTERACTIVE_FOR_MS + 1)),
        ("gate", Some(NOW - INTERACTIVE_FOR_MS)),
        ("late-gate", Some(NOW - NORMAL_UNTIL_MS + 1)),
        ("low", Some(NOW - NORMAL_UNTIL_MS)),
    ] {
        pool.job_started_ms = started;
        drop(pool.admit(&Demand::new(name, false)).unwrap());
    }
    // A reservation asks the same way, by the job start it names.
    drop(
        pool.reserve(
            Some(1),
            None,
            None,
            Some("reservation"),
            Job {
                id: None,
                started_ms: Some(NOW - NORMAL_UNTIL_MS),
            },
            &AtomicBool::default(),
        )
        .unwrap()
        .unwrap(),
    );
    // Only an interactive request reads its job start: a gate or low request
    // never decays, however old its job.
    for (priority, name) in [
        (SchedulerPriority::Normal, "normal"),
        (SchedulerPriority::Low, "low-declared"),
    ] {
        pool.priority = priority;
        drop(pool.admit(&Demand::new(name, false)).unwrap());
    }
    let decayed = |to: &str, elapsed_ms: u64| {
        Some(serde_json::json!({"from": "interactive", "to": to, "elapsed_ms": elapsed_ms}))
    };
    let admitted = admitted_bands(dir.path());
    let admitted: Vec<(&str, &str, Option<serde_json::Value>)> = admitted
        .iter()
        .map(|(name, priority, decayed)| (name.as_str(), priority.as_str(), decayed.clone()))
        .collect();
    assert_eq!(
        admitted,
        [
            ("unstarted", "interactive", None),
            ("fresh", "interactive", None),
            ("gate", "normal", decayed("normal", INTERACTIVE_FOR_MS)),
            (
                "late-gate",
                "normal",
                decayed("normal", NORMAL_UNTIL_MS - 1)
            ),
            ("low", "low", decayed("low", NORMAL_UNTIL_MS)),
            ("reservation", "low", decayed("low", NORMAL_UNTIL_MS)),
            ("normal", "normal", None),
            ("low-declared", "low", None),
        ]
    );
}

#[test]
fn an_interactive_job_decays_from_its_first_admitted_ask() {
    // Config::load reads process environment, so run in a child process of its own.
    const CHILD_ENV: &str = "MBX_TEST_DECAY_FIRST_ADMIT";
    const NAME: &str = "scheduler::tests::an_interactive_job_decays_from_its_first_admitted_ask";
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    static CLOCK: AtomicU64 = AtomicU64::new(0);
    const START: u64 = 1_000_000;
    const FIRST_ASK: u64 = START + 274_000;

    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let pool_for = |job_id: Option<&str>, job_started_ms: u64| -> Pool {
        // SAFETY: this test runs alone in its own child process.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var("XDG_CONFIG_HOME", home.path());
            std::env::set_var("MBX_CACHE_DIR", cache.path());
            std::env::set_var("MBX_SCHEDULER", "true");
            std::env::set_var("MBX_SCHEDULER_CPUS", "4");
            std::env::set_var("MBX_SCHEDULER_RESERVE_CPUS", "0");
            std::env::set_var("MBX_SCHEDULER_MEMORY", "none");
            std::env::set_var("MBX_SCHEDULER_PRESSURE", "false");
            std::env::set_var("MBX_SCHEDULER_PRIORITY", "interactive");
            std::env::set_var("MBX_SCHEDULER_JOB_STARTED_MS", job_started_ms.to_string());
            match job_id {
                Some(id) => std::env::set_var("MBX_SCHEDULER_JOB_ID", id),
                None => std::env::set_var("MBX_SCHEDULER_JOB_ID", ""),
            }
        }
        let config = crate::config::Config::load().unwrap();
        let mut pool = Pool::from_config(&config).unwrap();
        pool.domain_capacity = 4;
        pool.legacy_domain_capacity = 4;
        pool.available_memory = || None;
        pool.pressure = false;
        pool.events = true;
        pool.clock = || CLOCK.load(Ordering::SeqCst);
        pool
    };

    let keyed = pool_for(Some("job-274"), START);

    // 1. A job whose first ask comes 274 s after its start enters at interactive.
    CLOCK.store(FIRST_ASK, Ordering::SeqCst);
    let first = keyed.admit(&Demand::new("first-at-274s", false)).unwrap();

    // 2. While its lease is live, asks 130 s and 250 s after first grant decay to normal and low.
    CLOCK.store(FIRST_ASK + 130_000, Ordering::SeqCst);
    let at_130 = keyed.admit(&Demand::new("at-130s", false)).unwrap();
    CLOCK.store(FIRST_ASK + 250_000, Ordering::SeqCst);
    let at_250 = keyed.admit(&Demand::new("at-250s", false)).unwrap();

    // 3. After its last lease ends and the record expires, the next ask restarts the clock.
    drop(first);
    drop(at_130);
    drop(at_250);
    CLOCK.store(FIRST_ASK + 300_000, Ordering::SeqCst);
    let restarted = keyed.admit(&Demand::new("after-expiry", false)).unwrap();
    CLOCK.store(FIRST_ASK + 300_000 + 130_000, Ordering::SeqCst);
    let after_restart_130 = keyed
        .admit(&Demand::new("after-restart-130s", false))
        .unwrap();
    drop(restarted);
    drop(after_restart_130);

    // 4. Without job_id, decay by start is unchanged.
    let unkeyed = pool_for(None, START);
    CLOCK.store(FIRST_ASK, Ordering::SeqCst);
    drop(
        unkeyed
            .admit(&Demand::new("without-job-id", false))
            .unwrap(),
    );

    let decayed = |to: &str, elapsed_ms: u64| {
        Some(serde_json::json!({"from": "interactive", "to": to, "elapsed_ms": elapsed_ms}))
    };
    let admitted = admitted_bands(&cache.path().join(SCHEDULER_DIR));
    let admitted: Vec<(&str, &str, Option<serde_json::Value>)> = admitted
        .iter()
        .map(|(name, priority, decayed)| (name.as_str(), priority.as_str(), decayed.clone()))
        .collect();
    assert_eq!(
        admitted,
        [
            ("first-at-274s", "interactive", None),
            ("at-130s", "normal", decayed("normal", 130_000)),
            ("at-250s", "low", decayed("low", 250_000)),
            ("after-expiry", "interactive", None),
            ("after-restart-130s", "normal", decayed("normal", 130_000)),
            ("without-job-id", "low", decayed("low", 274_000)),
        ]
    );
}

#[test]
fn eight_machine_cpus_allow_two_four_cpu_domains() {
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.pressure_domain = "container-a";
    a.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let mut b = pool_at(directory.path(), 8, 0);
    b.pressure_domain = "container-b";
    b.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let mut c = pool_at(directory.path(), 8, 0);
    c.pressure_domain = "container-c";
    c.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let first = a.try_admit(4, None).unwrap().unwrap();
    assert!(a.try_admit(1, None).unwrap().is_none());
    let second = b.try_admit(4, None).unwrap().unwrap();
    assert!(c.try_admit(1, None).unwrap().is_none());
    drop(first);
    assert!(c.try_admit(4, None).unwrap().is_some());
    drop(second);
}

fn host_pool_with_container_budget(dir: &Path, domain: &'static str) -> Pool {
    let memory = 256 * GIB / 100 * 85;
    let mut pool = pool_at(dir, 32, memory / 32);
    pool.pressure_domain = domain;
    pool.set_local_budget(memory, true, 4, Some(8 * GIB));
    pool
}

#[test]
fn local_estimates_allow_four_cold_compiles_per_container() {
    let dir = tempfile::tempdir().unwrap();
    let a = host_pool_with_container_budget(dir.path(), "a");
    let b = host_pool_with_container_budget(dir.path(), "b");
    assert_eq!(a.bytes_per_permit, (8 * GIB / 100 * 85) / 4);
    let demand = Demand::new("cold", false);
    let mut held = Vec::new();
    for pool in [&a, &b] {
        let plan = pool.demand_vector(&demand);
        for _ in 0..4 {
            held.push(
                pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(
            pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn an_unsized_container_test_uses_local_threads_and_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let demand = Demand::test("cold-suite", None);
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.resources.cpu, 2);
    assert!(
        pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
            .unwrap()
            .is_some()
    );
    // A cold test binary with a high thread count is capped at half the
    // container's ceiling until measured, so it does not hold back the pool.
    let demand = Demand::test("wide", Some(64));
    let wide = pool.demand_vector(&demand);
    assert_eq!(wide.resources.cpu, 2);
    assert!(
        wide.weight <= 4,
        "the legacy weight stays within the container"
    );
    let other = host_pool_with_container_budget(dir.path(), "b");
    let held = other
        .try_admit_named(plan.resources, plan.weight, None, &mut None, None)
        .unwrap()
        .unwrap();
    assert!(
        pool.try_admit_named(wide.resources, wide.weight, None, &mut None, Some(&demand))
            .unwrap()
            .is_some(),
        "the capped cold binary fits beside another container's build"
    );
    drop(held);
    assert!(pool.demand_vector(&Demand::new("link", true)).resources.cpu <= 4);
}

#[test]
fn bare_host_request_estimates_preserve_the_original_units() {
    let dir = tempfile::tempdir().unwrap();
    let memory = 256 * GIB / 100 * 85;
    for reserve in [0, 2] {
        let capacity = 32 - reserve;
        let mut pool = pool_at(dir.path(), capacity, memory / capacity);
        // Callers pass the local CPUs already less the reserve.
        pool.set_local_budget(memory, true, 32 - reserve, Some(256 * GIB));
        assert_eq!(pool.bytes_per_permit, memory / capacity);
        assert_eq!(
            pool.demand_vector(&Demand::test("cold-suite", None))
                .resources
                .cpu,
            capacity.div_ceil(2)
        );
    }
}

#[test]
fn a_default_memory_budget_leaves_a_large_cgroup_its_headroom() {
    // 100 GiB host, so the default shared budget is 85 GiB.
    let host = 100 * GIB / 100 * 85;
    let container = 90 * GIB;
    assert_eq!(
        domain_memory_ceiling(host, true, Some(container)),
        container / 100 * 85,
        "a default leaves the container 15% of its limit"
    );
    assert_eq!(
        domain_memory_ceiling(host, false, Some(container)),
        host,
        "a configured budget that fits the limit applies as configured"
    );
    assert_eq!(domain_memory_ceiling(host, true, Some(100 * GIB)), host);
    assert_eq!(domain_memory_ceiling(host, true, None), host);

    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 32, host / 32);
    pool.set_local_budget(host, true, 32, Some(container));
    assert_eq!(pool.domain_memory_capacity, container / 100 * 85);
    assert_eq!(
        pool.memory_capacity, host,
        "the shared pool keeps the host budget"
    );
}

#[test]
fn first_admission_clock_starts_on_handoff_lives_with_waiters_and_ignores_non_interactive() {
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    const START: u64 = 1_000_000;
    const FIRST_ASK: u64 = START + 274_000;
    const FIRST_GRANT: u64 = FIRST_ASK + 10_000;

    let dir = tempfile::tempdir().unwrap();
    let blocker = pool_at(dir.path(), 1, 0);
    let held = blocker.try_admit(1, None).unwrap().unwrap();

    let mut job = pool_at(dir.path(), 1, 0);
    job.priority = SchedulerPriority::Interactive;
    job.job_id = Some("job-handoff".into());
    job.job_started_ms = Some(START);
    job.clock = || CLOCK.load(Ordering::SeqCst);

    // First ask queues while pool is full: no grant yet, so stays interactive and writes no record.
    CLOCK.store(FIRST_ASK, Ordering::SeqCst);
    let mut queued_first = None;
    assert!(
        job.try_admit_named(
            Resources {
                cpu: 1,
                memory_bytes: 0,
            },
            1,
            None,
            &mut queued_first,
            Some(&Demand::new("queued-first", false)),
        )
        .unwrap()
        .is_none()
    );
    assert!(
        !dir.path().join(FIRST_ADMITTED_FILE).exists(),
        "no first-admission record before any grant"
    );

    // Another process releases and runs a pass that hands off to the queued interactive ask.
    drop(held);
    let mut passer = pool_at(dir.path(), 1, 0);
    passer.clock = || CLOCK.load(Ordering::SeqCst);
    CLOCK.store(FIRST_GRANT, Ordering::SeqCst);
    let mut passer_queued = None;
    assert!(
        passer
            .try_admit_queued(1, None, &mut passer_queued)
            .unwrap()
            .is_none()
    );
    drop(passer_queued);
    let first_permit = job
        .try_admit_queued(1, None, &mut queued_first)
        .unwrap()
        .expect("handed-off interactive ask claims its lease");

    // 130 s after the handoff grant, a second ask queues while the first lease is still held -> normal.
    CLOCK.store(FIRST_GRANT + 130_000, Ordering::SeqCst);
    let mut queued_second = None;
    assert!(
        job.try_admit_named(
            Resources {
                cpu: 1,
                memory_bytes: 0,
            },
            1,
            None,
            &mut queued_second,
            Some(&Demand::new("queued-second", false)),
        )
        .unwrap()
        .is_none()
    );

    // First lease ends while second ask is still waiting: the live waiter keeps the record alive.
    drop(first_permit);
    // Block the pool with an unrelated lease? Actually second ask is waiting so a third ask
    // at +250 s sees the waiter keeping the record alive and decays to low!
    CLOCK.store(FIRST_GRANT + 250_000, Ordering::SeqCst);
    let mut queued_third = None;
    let _ = job
        .try_admit_named(
            Resources {
                cpu: 1,
                memory_bytes: 0,
            },
            1,
            None,
            &mut queued_third,
            Some(&Demand::new("third-at-250s", false)),
        )
        .unwrap();
    // Claim queued_second (handed off by the pass above) and drop everything for this job.
    let second_permit = job.try_admit_queued(1, None, &mut queued_second).unwrap();
    drop(second_permit);
    drop(queued_second);
    drop(queued_third);

    // Lost pool state (deleting first_admitted.json while a lease is held) restarts on next grant.
    CLOCK.store(FIRST_GRANT + 300_000, Ordering::SeqCst);
    let fresh = job
        .admit(&Demand::new("fresh-after-all-gone", false))
        .unwrap();
    std::fs::remove_file(dir.path().join(FIRST_ADMITTED_FILE)).unwrap();
    CLOCK.store(FIRST_GRANT + 300_000 + 250_000, Ordering::SeqCst);
    let mut wide = pool_at(dir.path(), 4, 0);
    wide.priority = SchedulerPriority::Interactive;
    wide.job_id = Some("job-handoff".into());
    wide.job_started_ms = Some(START);
    wide.clock = || CLOCK.load(Ordering::SeqCst);
    let after_loss = wide.admit(&Demand::new("after-state-loss", false)).unwrap();
    drop(fresh);
    drop(after_loss);

    // Non-interactive priorities ignore job_id and job_started_ms completely.
    for (priority, name) in [
        (SchedulerPriority::Normal, "normal-with-key"),
        (SchedulerPriority::Low, "low-with-key"),
    ] {
        wide.priority = priority;
        drop(wide.admit(&Demand::new(name, false)).unwrap());
    }
    assert!(
        !dir.path().join(FIRST_ADMITTED_FILE).exists(),
        "non-interactive admissions never write a first-admission record"
    );

    let decayed = |to: &str, elapsed_ms: u64| {
        Some(serde_json::json!({"from": "interactive", "to": to, "elapsed_ms": elapsed_ms}))
    };
    let rows: Vec<(String, String, String, Option<serde_json::Value>)> =
        std::fs::read_to_string(dir.path().join("decisions.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| matches!(row["event"].as_str(), Some("enqueued" | "admitted")))
            .filter_map(|row| {
                let name = row["name"].as_str()?.to_owned();
                Some((
                    row["event"].as_str()?.to_owned(),
                    name,
                    row["priority"].as_str()?.to_owned(),
                    row.get("decayed").cloned(),
                ))
            })
            .collect();
    let find = |event: &str, name: &str| {
        rows.iter()
            .find(|(e, n, _, _)| e == event && n == name)
            .map(|(_, _, p, d)| (p.as_str(), d.clone()))
            .unwrap_or_else(|| panic!("missing {event} for {name} in {rows:?}"))
    };
    assert_eq!(find("admitted", "queued-first"), ("interactive", None));
    assert_eq!(
        find("enqueued", "queued-second"),
        ("normal", decayed("normal", 130_000))
    );
    assert_eq!(
        find("enqueued", "third-at-250s"),
        ("low", decayed("low", 250_000))
    );
    assert_eq!(
        find("admitted", "fresh-after-all-gone"),
        ("interactive", None)
    );
    assert_eq!(find("admitted", "after-state-loss"), ("interactive", None));
    assert_eq!(find("admitted", "normal-with-key"), ("normal", None));
    assert_eq!(find("admitted", "low-with-key"), ("low", None));
}

#[test]
fn a_release_is_granted_to_the_queue_head_by_whoever_polls_next() {
    let directory = tempfile::tempdir().unwrap();
    let leases = directory.path().join(LEASES_DIR);
    let pool = pool_at(directory.path(), 2, 0);
    let held = pool.try_admit(2, None).unwrap().unwrap();
    let (mut first, mut second) = (None, None);
    assert!(
        pool.try_admit_queued(1, None, &mut first)
            .unwrap()
            .is_none()
    );
    assert!(
        pool.try_admit_queued(1, None, &mut second)
            .unwrap()
            .is_none()
    );
    drop(held);
    // Neither waiter polls again: a newcomer's attempt is the next pass.
    assert!(pool.try_admit(1, None).unwrap().is_none());
    assert_eq!(
        scan_leases(&leases).unwrap().len(),
        2,
        "the pass granted both queued requests on their holders' behalf"
    );
    // Each holder finds its grant while another process holds the registrar.
    let mut registrar = fslock::LockFile::open(&directory.path().join(POOL_LOCK)).unwrap();
    registrar.lock().unwrap();
    let granted = [&mut first, &mut second].map(|queued| {
        pool.try_admit_queued(1, None, queued)
            .unwrap()
            .expect("a granted request claims its lease")
    });
    drop(registrar);
    assert!(first.is_none() && second.is_none());
    assert!(pool.try_admit(1, None).unwrap().is_none());
    drop(granted);
    assert!(pool.try_admit(2, None).unwrap().is_some());
}

#[test]
fn a_handoff_gates_only_on_grants_in_the_short_memory_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut other = pool_at(directory.path(), 3, 100);
    other.memory_cgroups = cgroups(&["other"]);
    let mut local = pool_at(directory.path(), 3, 100);
    local.memory_cgroups = cgroups(&["local"]);
    let held = other.try_admit(3, None).unwrap().unwrap();
    let (mut first, mut second, mut third) = (None, None, None);
    for (pool, waiter) in [
        (&other, &mut first),
        (&local, &mut second),
        (&local, &mut third),
    ] {
        assert!(
            pool.try_admit_queued(1, Some(100), waiter)
                .unwrap()
                .is_none()
        );
    }
    drop(held);

    // One pass can grant the foreign holder and the first local holder,
    // but that new local lease gates the next predicted request in this pass.
    local.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![crate::util::Limit {
                cgroup: Some("local".into()),
                bytes: 0,
            }],
        })
    };
    assert!(local.try_admit(3, None).unwrap().is_none());
    let leases = scan_leases(&directory.path().join(LEASES_DIR)).unwrap();
    assert_eq!(leases.len(), 2);
    let first = other
        .try_admit_queued(1, Some(100), &mut first)
        .unwrap()
        .unwrap();
    let second = local
        .try_admit_queued(1, Some(100), &mut second)
        .unwrap()
        .unwrap();
    assert!(
        local
            .try_admit_queued(1, Some(100), &mut third)
            .unwrap()
            .is_none()
    );
    let recorded = |permit: &Permit| {
        serde_json::from_slice::<Lease>(&std::fs::read(&permit.path).unwrap()).unwrap()
    };
    assert_eq!(
        recorded(&first).cgroups.as_deref(),
        Some(other.memory_cgroups)
    );
    assert!(recorded(&first).written.is_some());
    // The worker that claimed the second handoff can now relocate just that lease.
    local.relocate_lease(Some("supervised"));
    assert_eq!(recorded(&second).cgroups.unwrap(), ["supervised"]);
    assert_eq!(
        recorded(&first).cgroups.as_deref(),
        Some(other.memory_cgroups)
    );
}

#[test]
fn a_queued_request_never_waits_on_the_registrar_behind_a_pass() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    // Another process is mid-pass.
    let mut registrar = fslock::LockFile::open(&directory.path().join(POOL_LOCK)).unwrap();
    registrar.lock().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let attempt = pool.try_admit_queued(1, None, &mut queued).unwrap();
            sent.send(attempt.is_none()).unwrap();
        });
        let attempt = received.recv_timeout(Duration::from_secs(10));
        // Never leave the attempt blocked behind this test.
        drop(registrar);
        assert_eq!(
            attempt,
            Ok(true),
            "a queued request waited on the registrar"
        );
    });
    drop(held);
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_handed_off_lease_lives_exactly_as_long_as_its_holder() {
    let directory = tempfile::tempdir().unwrap();
    let waiters = directory.path().join(WAITERS_DIR);
    let leases = directory.path().join(LEASES_DIR);
    let pool = pool_at(directory.path(), 2, 0);
    let held = pool.try_admit(2, None).unwrap().unwrap();
    let (mut live, mut dead) = (None, None);
    assert!(pool.try_admit_queued(1, None, &mut live).unwrap().is_none());
    assert!(pool.try_admit_queued(1, None, &mut dead).unwrap().is_none());
    drop(held);
    let path = |queued: &Option<QueueEntry>| queued.as_ref().unwrap()._guard.path.clone();
    let (live_path, dead_path) = (path(&live), path(&dead));
    let records: BTreeMap<_, _> = scan_waiters_logged(&waiters, None, &mut Vec::new())
        .unwrap()
        .into_iter()
        .collect();
    // Its holder died after the scan: nothing holds the grant, so it is gone.
    drop(dead.as_mut().unwrap()._guard.lock.take());
    assert!(!hand_off(&dead_path, &leases, &Lease::from(&records[&dead_path])).unwrap());
    assert!(scan_leases(&leases).unwrap().is_empty());
    // A live holder keeps its lock across the rename and claims the lease.
    assert!(hand_off(&live_path, &leases, &Lease::from(&records[&live_path])).unwrap());
    assert_eq!(scan_leases(&leases).unwrap().len(), 1);
    assert!(!live_path.exists());
    let mut state = AdmissionState {
        queued: live.take(),
        ..AdmissionState::new(0, Shape::Rigid)
    };
    let permit = claim(&mut state, &leases).expect("the holder finds its grant");
    assert_eq!(
        state.claimed,
        Some((
            Resources {
                cpu: 1,
                memory_bytes: 0
            },
            1
        ))
    );
    assert_eq!(scan_leases(&leases).unwrap().len(), 1);
    drop(permit);
    assert!(scan_leases(&leases).unwrap().is_empty());
    drop(dead);
}

/// An 18-core host's decision log from 2026-10-29, 02:05:50Z to 02:09:20Z,
/// when two nextest runs queued about 450 one-core tests behind a mostly idle
/// pool; see the file's header.
const RECORDED_WINDOW: &str = include_str!("scheduler_replay_window.txt");

struct RecordedRequest {
    ticket: u64,
    queued: i64,
    resources: Resources,
    build: String,
    run_ms: i64,
    /// When the recorded scheduler admitted it, or its holder was killed.
    left: i64,
    admitted: bool,
    /// How it may start: a reservation on fewer cores than it asked for, a
    /// process mbx runs on all of them.
    shape: Shape,
}

struct RecordedWindow {
    capacity: Resources,
    /// Leases running at the window start, with their builds and ends.
    leases: Vec<(Resources, String, i64)>,
    requests: Vec<RecordedRequest>,
}

fn recorded_window() -> RecordedWindow {
    recorded_window_from(RECORDED_WINDOW)
}

fn recorded_window_from(text: &str) -> RecordedWindow {
    let mut window = RecordedWindow {
        capacity: Resources::default(),
        leases: Vec::new(),
        requests: Vec::new(),
    };
    let number = |field: Option<&str>| field.unwrap().parse::<i64>().unwrap();
    let resources = |cpu: Option<&str>, memory: Option<&str>| Resources {
        cpu: cpu.unwrap().parse().unwrap(),
        memory_bytes: memory.unwrap().parse().unwrap(),
    };
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("capacity") => window.capacity = resources(fields.next(), fields.next()),
            Some("lease") => window.leases.push((
                resources(fields.next(), fields.next()),
                fields.next().unwrap().into(),
                number(fields.next()),
            )),
            Some("request") => window.requests.push(RecordedRequest {
                ticket: number(fields.next()).try_into().unwrap(),
                queued: number(fields.next()),
                resources: resources(fields.next(), fields.next()),
                build: fields.next().unwrap().into(),
                run_ms: number(fields.next()),
                admitted: fields.next() == Some("admitted"),
                left: number(fields.next()),
                // A request that names no kind is a process mbx runs.
                shape: match fields.next() {
                    Some("reservation") => Shape::Moldable,
                    Some("compile" | "link" | "test-binary") | None => Shape::Rigid,
                    Some(kind) => panic!("unexpected request kind {kind}"),
                },
            }),
            other => panic!("unexpected record {other:?}"),
        }
    }
    window
}

/// A recorded request as a current-version waiter publishes it.
fn window_record(
    window: &RecordedWindow,
    ticket: u64,
    resources: Resources,
    build: &str,
    shape: Shape,
) -> Waiting {
    let mut record = waiter(
        ticket,
        resources.cpu,
        ("host", window.capacity.cpu),
        Some((build, window.capacity.cpu)),
    );
    record.cpu = Some(resources.cpu);
    record.memory_bytes = Some(resources.memory_bytes);
    record.priority = "low".into();
    record.shape = Some(shape);
    record.domain_cpu_cap = Some(window.capacity.cpu);
    record.domain_memory_cap = Some(window.capacity.memory_bytes);
    record.handoff = Some(Handoff {
        budget: window.capacity,
        gate: None,
    });
    record
}

/// Request-milliseconds spent waiting, within `[0, end)`, while the global
/// pool had room for the request: capacity left idle with work queued for it.
#[derive(Debug, Default, PartialEq, Eq)]
struct IdleBehindQueue {
    /// Waits behind no older request short of room: head-of-line waits.
    unprotected_ms: i64,
    longest_unprotected_ms: i64,
    /// Waits behind a request the rule replayed holds them back for: an
    /// older one short of room, or under the pool rule an aged one.
    protected_ms: i64,
    longest_protected_ms: i64,
}

/// `waits` holds each request's ticket, charge, and when it waited. A wait is
/// protected while an older request is short of room or, with `aging`, while
/// another that has waited that long is.
fn idle_behind_queue(
    capacity: Resources,
    leases: &[(Resources, i64, i64)],
    waits: &[(u64, Resources, i64, i64)],
    end: i64,
    aging: Option<i64>,
) -> IdleBehindQueue {
    let mut times: Vec<i64> = leases
        .iter()
        .flat_map(|&(_, start, finish)| [start, finish])
        .chain(waits.iter().flat_map(|&(_, _, from, until)| [from, until]))
        .chain([0, end])
        .filter(|time| (0..=end).contains(time))
        .collect();
    times.sort_unstable();
    times.dedup();
    let mut unprotected = vec![0; waits.len()];
    let mut protected = vec![0; waits.len()];
    for span in times.windows(2) {
        let (now, next) = (span[0], span[1]);
        let used = leases
            .iter()
            .filter(|&&(_, start, finish)| start <= now && now < finish)
            .fold(Resources::default(), |used, &(charge, _, _)| Resources {
                cpu: used.cpu + charge.cpu,
                memory_bytes: used.memory_bytes + charge.memory_bytes,
            });
        let waiting =
            |&&(_, _, from, until): &&(u64, Resources, i64, i64)| from <= now && now < until;
        let oldest_short = waits
            .iter()
            .filter(waiting)
            .filter(|&&(_, charge, _, _)| !capacity.fits(used, charge))
            .map(|&(ticket, _, _, _)| ticket)
            .min();
        for (index, wait) in waits.iter().enumerate() {
            let &(ticket, charge, _, _) = wait;
            if waiting(&wait) && capacity.fits(used, charge) {
                let held = match aging {
                    None => oldest_short.is_some_and(|older| older < ticket),
                    Some(aging) => waits.iter().enumerate().any(|(other, held)| {
                        let &(_, short, from, _) = held;
                        other != index
                            && waiting(&held)
                            && now - from >= aging
                            && !capacity.fits(used, short)
                    }),
                };
                if held {
                    protected[index] += next - now;
                } else {
                    unprotected[index] += next - now;
                }
            }
        }
    }
    let longest = |waits: &[i64]| waits.iter().copied().max().unwrap_or(0);
    IdleBehindQueue {
        unprotected_ms: unprotected.iter().sum(),
        longest_unprotected_ms: longest(&unprotected),
        protected_ms: protected.iter().sum(),
        longest_protected_ms: longest(&protected),
    }
}

/// The recorded window's arrivals, run through admission passes on the pool
/// clock, which starts at the earliest arrival: at every arrival, every lease
/// end and every instant a waiter reaches the aging bound some process runs
/// one pass, as a queued request's next poll does within its poll interval.
fn replay_window(window: &RecordedWindow) -> Vec<(i64, Resources, i64)> {
    let origin = window
        .requests
        .iter()
        .map(|request| request.queued)
        .min()
        .unwrap_or(0)
        .min(0);
    let clock = |at: i64| u64::try_from(at - origin).unwrap();
    let aging = i64::try_from(AGING_MS).unwrap();
    let mut live: Vec<(Lease, i64)> = window
        .leases
        .iter()
        .map(|(charge, build, end)| {
            (
                Lease::from(&window_record(window, 0, *charge, build, Shape::Rigid)),
                *end,
            )
        })
        .collect();
    let mut started = vec![None; window.requests.len()];
    let mut queue: Vec<usize> = Vec::new();
    let mut arrivals = 0;
    let mut now = 0;
    loop {
        live.retain(|&(_, end)| end > now);
        while arrivals < window.requests.len() && window.requests[arrivals].queued <= now {
            queue.push(arrivals);
            arrivals += 1;
        }
        if let Some(&head) = queue.first() {
            let records: Vec<_> = queue
                .iter()
                .map(|&index| {
                    let request = &window.requests[index];
                    Waiting {
                        first_arrival_ms: Some(clock(request.queued)),
                        ..window_record(
                            window,
                            request.ticket,
                            request.resources,
                            &request.build,
                            request.shape,
                        )
                    }
                })
                .collect();
            let request = records[0].clone();
            let pass = admission_pass(
                live.iter().map(|(lease, _)| lease.clone()).collect(),
                &records,
                request,
                records[0].handoff.unwrap(),
                PassContext {
                    now_ms: clock(now),
                    available_memory: None,
                    single: false,
                },
                false,
            );
            let granted: Vec<(usize, Lease)> = pass
                .grants
                .iter()
                .map(|grant| {
                    let index = match grant.grantee {
                        Grantee::Queued(position) => queue[position],
                        Grantee::Request => head,
                    };
                    (index, pass.live[grant.live_before].clone())
                })
                .collect();
            for (index, lease) in &granted {
                let request = &window.requests[*index];
                // A grant narrower than its request runs the same work on
                // fewer cpus, for proportionally longer.
                let asked = i64::try_from(request.resources.cpu.max(1)).unwrap();
                let held = i64::try_from(lease.resources().cpu.max(1)).unwrap();
                let end = now + request.run_ms * asked / held;
                started[*index] = Some((now, lease.resources(), end));
                live.push((lease.clone(), end));
            }
            queue.retain(|index| !granted.iter().any(|(granted, _)| granted == index));
        }
        let next = live
            .iter()
            .map(|&(_, end)| end)
            .chain(window.requests.get(arrivals).map(|request| request.queued))
            .chain(
                queue
                    .iter()
                    .map(|&index| window.requests[index].queued + aging)
                    .filter(|&at| at > now),
            )
            .min();
        match next {
            Some(next) => now = next,
            None => break,
        }
    }
    started.into_iter().map(Option::unwrap).collect()
}

#[test]
fn the_recorded_wedge_replays_without_idle_capacity_behind_queued_work() {
    let window = recorded_window();
    let end = 210_000;
    let initial: Vec<_> = window
        .leases
        .iter()
        .map(|&(charge, _, finish)| (charge, i64::MIN, finish))
        .collect();
    let schedule = |starts: &[Option<i64>]| {
        let leases: Vec<_> = initial
            .iter()
            .copied()
            .chain(
                window
                    .requests
                    .iter()
                    .zip(starts)
                    .filter_map(|(request, start)| {
                        start.map(|start| (request.resources, start, start + request.run_ms))
                    }),
            )
            .collect();
        leases
    };
    let recorded_starts: Vec<_> = window
        .requests
        .iter()
        .map(|request| request.admitted.then_some(request.left))
        .collect();
    let waits = |starts: &[Option<i64>]| -> Vec<_> {
        window
            .requests
            .iter()
            .zip(starts)
            .map(|(request, start)| {
                let until = start.unwrap_or(request.left);
                (
                    request.ticket,
                    request.resources,
                    request.queued.max(0),
                    until,
                )
            })
            .collect()
    };
    let replayed: Vec<_> = replay_window(&window)
        .into_iter()
        .map(|(start, _, _)| Some(start))
        .collect();
    let before = idle_behind_queue(
        window.capacity,
        &schedule(&recorded_starts),
        &waits(&recorded_starts),
        end,
        None,
    );
    let after = idle_behind_queue(
        window.capacity,
        &schedule(&replayed),
        &waits(&replayed),
        end,
        None,
    );
    let longest_wait = |starts: &[Option<i64>]| {
        waits(starts)
            .iter()
            .map(|&(_, _, from, until)| until.min(end) - from)
            .max()
            .unwrap()
    };
    eprintln!(
        "{} requests, {} abandoned unrun. Recorded: longest wait {} ms, {before:?}. \
         Replayed: longest wait {} ms, {after:?}.",
        window.requests.len(),
        window
            .requests
            .iter()
            .filter(|request| !request.admitted)
            .count(),
        longest_wait(&recorded_starts),
        longest_wait(&replayed),
    );
    assert!(
        before.longest_unprotected_ms > 100_000,
        "the recording no longer shows the wedge: {before:?}"
    );
    assert_eq!(
        (after.unprotected_ms, after.longest_unprotected_ms),
        (0, 0),
        "a replayed request waited with room for it and nothing older short of room"
    );
}

/// 2026-10-31 00:21-00:42 +04:00 on one 18-core host, from its observation
/// log: `mbx reserve`s for 17 and 18 cpus at the head of the queue held the
/// one-cpu reserves behind them for up to 176 s while cores sat idle.
const CONVOY_WINDOW: &str = include_str!("scheduler_replay_window_20261031.txt");

/// No core idles while a request could start on it, but behind a request that
/// has waited the aging bound: a reservation starts on whatever is free up to
/// its request, so a wide one at the head is no reason to hold narrow ones, and
/// a process's request that does not fit is passed by those that do until it
/// has aged (POOL_RULE, SmoothBricks' admission simulator).
#[test]
fn the_reserve_convoy_replays_with_cores_idle_only_behind_an_aged_request() {
    let window = recorded_window_from(CONVOY_WINDOW);
    let end = window
        .requests
        .iter()
        .map(|request| request.left + request.run_ms)
        .max()
        .unwrap();
    let replayed = replay_window(&window);
    let aging = i64::try_from(AGING_MS).unwrap();
    let initial = window
        .leases
        .iter()
        .map(|&(charge, _, finish)| (charge, i64::MIN, finish));
    // What each request needs to start: a reservation one core, a process
    // all of its cores, either with all of its memory.
    let need = |request: &RecordedRequest| Resources {
        cpu: match request.shape {
            Shape::Rigid => request.resources.cpu,
            Shape::Moldable => request.resources.cpu.min(1),
        },
        ..request.resources
    };
    let leases: Vec<_> = initial
        .chain(
            window
                .requests
                .iter()
                .zip(&replayed)
                .map(|(_, &(start, granted, end))| (granted, start, end)),
        )
        .collect();
    let waits: Vec<_> = window
        .requests
        .iter()
        .zip(&replayed)
        .map(|(request, &(start, _, _))| {
            (request.ticket, need(request), request.queued.max(0), start)
        })
        .collect();
    let idle = idle_behind_queue(window.capacity, &leases, &waits, end, Some(aging));
    let head_wait = window
        .requests
        .iter()
        .zip(&replayed)
        .filter(|(request, _)| request.resources.cpu >= 17)
        .map(|(request, &(start, _, _))| start - request.queued)
        .max()
        .unwrap();
    assert!(
        idle.unprotected_ms == 0 && head_wait < aging,
        "a replayed request waited while a cpu it could start on was free, or \
         the widest reservation waited {head_wait} ms: {idle:?}"
    );
}

/// splitmix64 (Steele, Lea and Flood): the random pool traces' deterministic
/// stream, so a failing seed replays.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform enough in `0..bound` for a trace.
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// One request of a random pool trace.
#[derive(Clone, Copy, Debug)]
struct Arrival {
    at: u64,
    hold_ms: u64,
    want: Resources,
    shape: Shape,
    normal: bool,
}

/// A random pool trace on `PASS_BUDGET`, after SmoothBricks' admission
/// simulator: mostly one-core requests, some mid-sized, a tenth for the whole
/// pool or more; holds over four orders of magnitude; half charging memory, up to a
/// share per core; half moldable; a fifth `normal`.
fn random_trace(seed: u64) -> Vec<Arrival> {
    let mut random = SplitMix(seed);
    let share = PASS_BUDGET.memory_bytes / PASS_BUDGET.cpu;
    let size = 20 + random.below(140);
    let mut at = 0;
    (0..size)
        .map(|_| {
            at += 10 + random.below(5_000);
            let roll = random.below(100);
            let cpu = if roll < 75 {
                1
            } else if roll < 90 {
                2 + random.below(8)
            } else {
                17 + random.below(3)
            };
            Arrival {
                at,
                hold_ms: 10_u64.pow(u32::try_from(random.below(4)).unwrap())
                    * (50 + random.below(150)),
                want: Resources {
                    cpu,
                    memory_bytes: if random.below(2) == 0 {
                        0
                    } else {
                        share * (1 + random.below(cpu))
                    },
                },
                shape: if random.below(2) == 0 {
                    Shape::Rigid
                } else {
                    Shape::Moldable
                },
                normal: random.below(5) == 0,
            }
        })
        .collect()
}

/// `arrival` as its holder publishes it, queued since it arrived.
fn trace_record(ticket: u64, arrival: &Arrival) -> Waiting {
    Waiting {
        first_arrival_ms: Some(arrival.at),
        priority: if arrival.normal { "normal" } else { "low" }.into(),
        shape: Some(arrival.shape),
        build: None,
        ..pass_record(ticket, arrival.want.cpu, arrival.want.memory_bytes, true)
    }
}

/// Whether `arrival` could start beside leases that use `used` of
/// `PASS_BUDGET`, worked out apart from the scheduler: a moldable request on
/// one of its cores, a rigid one on all of them, either with all its memory;
/// an axis nobody holds takes any request.
fn could_start(arrival: &Arrival, used: Resources) -> bool {
    let cores = match arrival.shape {
        Shape::Rigid => arrival.want.cpu,
        Shape::Moldable => arrival.want.cpu.min(1),
    };
    (used.cpu == 0 || used.cpu + cores <= PASS_BUDGET.cpu)
        && (used.memory_bytes == 0
            || used.memory_bytes + arrival.want.memory_bytes <= PASS_BUDGET.memory_bytes)
}

/// The pool rule's properties over one pass at `now` from `queue`, each
/// request an index into `trace`. `granted` names each grant's request and its
/// lease's index in `live`, the leases after the pass.
fn check_pass(
    seed: u64,
    now: u64,
    trace: &[Arrival],
    queue: &[usize],
    live: &[Lease],
    granted: &[(usize, usize)],
) {
    let aged = |index: usize| now - trace[index].at >= AGING_MS;
    // The pool's order, worked out apart from the scheduler.
    let order = |index: usize| {
        (
            !trace[index].normal,
            !aged(index),
            if aged(index) { trace[index].at } else { 0 },
            index,
        )
    };
    let after = scope_used(live.iter());
    // An axis nobody holds takes any request, so an oversize one runs: only a
    // lone holder of an axis may hold more of it than the pool.
    let holders = |axis: fn(Resources) -> u64| {
        live.iter()
            .filter(|lease| axis(lease.resources()) > 0)
            .count()
    };
    assert!(
        (after.cpu <= PASS_BUDGET.cpu || holders(|charge| charge.cpu) == 1)
            && (after.memory_bytes <= PASS_BUDGET.memory_bytes
                || holders(|charge| charge.memory_bytes) == 1),
        "seed {seed} at {now} ms: the grants hold {after:?} of {PASS_BUDGET:?}"
    );
    for &(index, lease) in granted {
        let held = live[lease].resources();
        let arrival = &trace[index];
        // A rigid request holds all of its cores; a moldable one as many of
        // them as were free, all the pool's on an empty pool.
        let cores = match arrival.shape {
            Shape::Rigid => arrival.want.cpu,
            Shape::Moldable => arrival.want.cpu.min(
                PASS_BUDGET
                    .cpu
                    .saturating_sub(scope_used(live[..lease].iter()).cpu),
            ),
        };
        assert!(
            held.cpu == cores && held.memory_bytes == arrival.want.memory_bytes,
            "seed {seed} at {now} ms: request {index} asked for {arrival:?} and holds {held:?}"
        );
    }
    let waiting: Vec<usize> = queue
        .iter()
        .copied()
        .filter(|index| !granted.iter().any(|&(granted, _)| granted == *index))
        .collect();
    for &index in &waiting {
        // Work-conserving: a request that could start waits only behind an
        // aged one that cannot.
        if could_start(&trace[index], after) {
            assert!(
                waiting.iter().any(|&ahead| order(ahead) < order(index)
                    && aged(ahead)
                    && !could_start(&trace[ahead], after)),
                "seed {seed} at {now} ms: request {index} waits while it could start"
            );
        }
        // Priority: no low request starts while a normal one that could
        // start on what was free waits.
        if trace[index].normal {
            for &(low, lease) in granted
                .iter()
                .filter(|&&(granted, _)| !trace[granted].normal)
            {
                assert!(
                    !could_start(&trace[index], scope_used(live[..lease].iter())),
                    "seed {seed} at {now} ms: low request {low} started while normal request {index} could"
                );
            }
        }
        // Aging: nothing ordered after a request that has waited the aging
        // bound starts before it.
        if aged(index) {
            for &(started, _) in granted {
                assert!(
                    order(started) < order(index),
                    "seed {seed} at {now} ms: request {started} started ahead of aged request {index}"
                );
            }
        }
    }
}

/// Replays `trace` through admission passes on a virtual clock: one pass at
/// every arrival, every lease end and every instant a waiter reaches the
/// aging bound, as a waiter's next poll runs one, checking the pool rule's
/// properties at each. A narrower grant runs the same work on fewer cores,
/// for proportionally longer. Returns when each request started and on how
/// many cores; a request that never starts fails the replay.
fn replay_trace(seed: u64, trace: &[Arrival]) -> Vec<(u64, u64)> {
    let records: Vec<Waiting> = (1..)
        .zip(trace)
        .map(|(ticket, arrival)| trace_record(ticket, arrival))
        .collect();
    let handoff = Handoff {
        budget: PASS_BUDGET,
        gate: None,
    };
    let mut started = vec![None; trace.len()];
    let mut live: Vec<(Lease, u64)> = Vec::new();
    let mut queue: Vec<usize> = Vec::new();
    let mut arrivals = 0;
    let mut now = 0;
    loop {
        live.retain(|&(_, end)| end > now);
        while arrivals < trace.len() && trace[arrivals].at <= now {
            queue.push(arrivals);
            arrivals += 1;
        }
        if let Some(&head) = queue.first() {
            let waiting: Vec<Waiting> = queue.iter().map(|&index| records[index].clone()).collect();
            let pass = admission_pass(
                live.iter().map(|(lease, _)| lease.clone()).collect(),
                &waiting,
                records[head].clone(),
                handoff,
                PassContext {
                    now_ms: now,
                    available_memory: None,
                    single: false,
                },
                false,
            );
            let granted: Vec<(usize, usize)> = pass
                .grants
                .iter()
                .map(|grant| match grant.grantee {
                    Grantee::Queued(position) => (queue[position], grant.live_before),
                    Grantee::Request => (head, grant.live_before),
                })
                .collect();
            check_pass(seed, now, trace, &queue, &pass.live, &granted);
            for &(index, lease) in &granted {
                let lease = pass.live[lease].clone();
                let cores = lease.resources().cpu;
                let end = now + trace[index].hold_ms * trace[index].want.cpu.max(1) / cores.max(1);
                started[index] = Some((now, cores));
                live.push((lease, end));
            }
            queue.retain(|index| !granted.iter().any(|&(granted, _)| granted == *index));
        }
        let next = live
            .iter()
            .map(|&(_, end)| end)
            .chain(trace.get(arrivals).map(|arrival| arrival.at))
            .chain(
                queue
                    .iter()
                    .map(|&index| trace[index].at + AGING_MS)
                    .filter(|&at| at > now),
            )
            .min();
        match next {
            Some(next) => now = next,
            None => break,
        }
    }
    started
        .into_iter()
        .enumerate()
        .map(|(index, start)| {
            start.unwrap_or_else(|| panic!("seed {seed}: request {index} never started"))
        })
        .collect()
}

/// POOL_RULE's properties over 96 random traces, each checked at every pass
/// by `check_pass`: the grants never hold more than the pool; a request that
/// could start waits only behind an aged one that cannot; no low request
/// starts while a normal one that could start waits; nothing ordered after a
/// request that has waited the aging bound starts before it; and every
/// request starts, so every request finishes.
#[test]
fn the_pool_rule_keeps_its_properties_on_random_traces() {
    let (mut aged, mut narrowed) = (0, 0);
    for seed in 0..96 {
        let trace = random_trace(seed);
        for (arrival, (start, cores)) in trace.iter().zip(replay_trace(seed, &trace)) {
            aged += usize::from(start - arrival.at >= AGING_MS);
            narrowed += usize::from(cores < arrival.want.cpu);
        }
    }
    // Neither property holds vacuously: requests did reach the aging bound,
    // and moldable ones did start on fewer cores than they asked for.
    assert!(aged > 0 && narrowed > 0, "{aged} aged, {narrowed} narrowed");
}

#[test]
fn a_reserve_in_a_container_keeps_the_budget_it_had() {
    // A 4-CPU, 8 GiB container on a 32-CPU host with two CPUs reserved. Before
    // the pool was sized from the machine, its builds had 4 - 2 CPUs and one
    // share of 85% of 8 GiB over those two.
    let dir = tempfile::tempdir().unwrap();
    let memory = 256 * GIB / 100 * 85;
    let mut pool = pool_at(dir.path(), 30, memory / 30);
    pool.set_local_budget(memory, true, 4 - 2, Some(8 * GIB));
    assert_eq!(pool.domain_capacity, 2);
    assert_eq!(pool.bytes_per_permit, (8 * GIB / 100 * 85) / 2);
    assert_eq!(local_cpus(0), default_capacity());
    assert_eq!(local_cpus(default_capacity() + 5), 1);
}

#[test]
fn a_reserve_comes_off_the_processs_own_cpus_as_well_as_the_pool() {
    // A configured host budget larger than this process's CPUs, with a
    // reserve that leaves the process one CPU of its own.
    let local = default_capacity();
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_test(dir.path());
    config.scheduler.enabled = true;
    config.scheduler.cpus = local + 10;
    config.scheduler.reserve_cpus = local - 1;
    let memory = crate::util::memory_total_bytes().unwrap_or(GIB).min(GIB) / 2;
    config.scheduler.memory_bytes = Some(memory);
    let pool = Pool::from_config(&config).unwrap();
    assert_eq!(pool.capacity, 11);
    assert_eq!(pool.domain_capacity, 1);
    assert_eq!(pool.bytes_per_permit, memory);
    let env = session_environment_with_jobs(&config, None);
    assert!(env.contains(&(SCHED_BUILD_SLOTS_ENV.into(), "1".into())));
    assert!(env.contains(&(SCHED_SLOT_BYTES_ENV.into(), memory.to_string())));
}

#[test]
fn nextest_reserves_only_what_its_container_can_use() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let memory = pool.domain_memory_capacity;
    for threads in [4, 64] {
        assert_eq!(
            pool.nextest_run_reservation("cold", threads),
            (4, Some(memory))
        );
    }
    pool.record_test_history("measured", "case", Some(2 * GIB), Some(2))
        .unwrap();
    assert_eq!(
        pool.nextest_run_reservation("measured", 4),
        (4, Some(memory))
    );

    let mut cpu_only = pool_at(dir.path(), 32, 0);
    cpu_only.domain_capacity = 4;
    assert_eq!(cpu_only.nextest_run_reservation("cold", 64), (4, None));
}

#[test]
fn a_reserved_slice_keeps_its_containers_limits() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let slice = pool.within_reservation(dir.path().join("run"), 32, Some(64 * GIB));
    assert_eq!(slice.domain_capacity, 4);
    assert_eq!(slice.memory_capacity, pool.domain_memory_capacity);
    assert_eq!(slice.domain_memory_capacity, pool.domain_memory_capacity);
    assert_eq!(slice.bytes_per_permit, pool.bytes_per_permit);
    let held = vector_attempt(&slice, 4, pool.domain_memory_capacity).unwrap();
    assert!(vector_attempt(&slice, 1, 0).is_none());
    assert!(vector_attempt(&slice, 0, 1).is_none());
    drop(held);
    assert!(vector_attempt(&slice, 1, 1).is_some());
}

fn reserve_permit(pool: &Pool, cpus: Option<u64>, memory_bytes: Option<u64>) -> Permit {
    pool.reserve(
        cpus,
        memory_bytes,
        None,
        None,
        Job::default(),
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap()
}

#[test]
fn a_charged_permit_gives_cores_back_and_takes_them_again() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let test = reserve_permit(&pool, Some(6), None);
    assert_eq!(test.granted_cpu(), Some(6));
    assert!(
        pool.try_admit(4, None).unwrap().is_none(),
        "6 of 8 are held"
    );

    test.charge_cpu(2).unwrap();
    let other = pool.try_admit(4, None).unwrap();
    assert!(other.is_some(), "the 4 cores given back are free");

    test.charge_cpu(100).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    let mut cores: Vec<_> = live.iter().map(|lease| lease.resources().cpu).collect();
    cores.sort_unstable();
    assert_eq!(cores, [4, 6], "never past the grant, and still held");

    test.charge_cpu(0).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert!(live.iter().any(|lease| lease.cpu == Some(1)));
}

#[test]
fn a_charged_permit_keeps_its_memory() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let test = reserve_permit(&pool, Some(4), Some(3 * 1024));
    test.charge_cpu(1).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].cpu, Some(1));
    assert_eq!(live[0].memory_bytes, Some(3 * 1024));
    assert_eq!(live[0].weight, 3, "the memory still costs three permits");
}

#[test]
fn a_waiters_record_cannot_be_charged() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let record = pool.lock_record(dir.path(), b"{}").unwrap();
    assert!(record.charge_cpu(1).is_err());
}

#[test]
fn holders_are_named_and_counted_busiest_first() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let _first = reserve_permit(&pool, Some(1), None);
    let _second = reserve_permit(&pool, Some(1), None);
    let _suite = pool.admit(&Demand::test("suite", Some(3))).unwrap();
    assert_eq!(
        pool.holders().unwrap(),
        [
            Holder {
                name: Some("suite [test, 3 threads]".into()),
                cpu: 3,
                leases: 1,
            },
            Holder {
                name: None,
                cpu: 2,
                leases: 2,
            },
        ]
    );
}

#[test]
fn a_runs_demand_counts_its_tests_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let slice = pool.within_reservation(dir.path().join("run"), 4, None);
    assert_eq!(slice.demand().unwrap(), 0, "no test has started");

    let _machine = reserve_permit(&pool, Some(5), None);
    let test = reserve_permit(&slice, Some(3), None);
    assert_eq!(slice.demand().unwrap(), 3);
    test.charge_cpu(1).unwrap();
    assert_eq!(slice.demand().unwrap(), 1);
}

/// The charge of `permit`'s lease, where `charge_cpu` keeps it.
fn charge_file(permit: &Permit) -> PathBuf {
    charge_paths(&permit.path).unwrap().0
}

/// What the one live lease in `dir` counts for: cores, memory and weight.
fn counted(dir: &Path) -> (Option<u64>, Option<u64>, u64) {
    let live = scan_leases(&dir.join(LEASES_DIR)).unwrap();
    assert_eq!(live.len(), 1);
    (live[0].cpu, live[0].memory_bytes, live[0].weight)
}

#[test]
fn a_charge_leaves_the_lease_record_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let permit = reserve_permit(&pool, Some(12), None);
    let before = std::fs::read(&permit.path).unwrap();
    permit.charge_cpu(1).unwrap();
    assert_eq!(std::fs::read(&permit.path).unwrap(), before);
    assert_eq!(counted(dir.path()).0, Some(1));
}

#[test]
fn a_charge_that_cannot_be_written_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = reserve_permit(&pool, Some(4), Some(3 * 1024));
    permit.charge_cpu(1).unwrap();
    assert_eq!(counted(dir.path()), (Some(1), Some(3 * 1024), 3));
    // The new charge cannot be staged, and the old one is taken away.
    std::fs::create_dir(charge_paths(&permit.path).unwrap().1).unwrap();
    assert!(permit.charge_cpu(2).is_err());
    assert_eq!(counted(dir.path()), (Some(4), Some(3 * 1024), 4));
}

#[test]
fn a_charge_that_can_be_neither_written_nor_removed_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = reserve_permit(&pool, Some(4), Some(3 * 1024));
    // Nothing can be renamed over a directory that holds a file, nor can it
    // be removed as one.
    let charge = charge_file(&permit);
    std::fs::create_dir_all(charge.join("in-the-way")).unwrap();
    assert!(permit.charge_cpu(1).is_err());
    assert!(charge.is_dir());
    assert_eq!(counted(dir.path()), (Some(4), Some(3 * 1024), 4));
}

#[test]
fn a_charge_that_cannot_be_read_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = reserve_permit(&pool, Some(4), Some(1024));
    permit.charge_cpu(1).unwrap();
    let charge = charge_file(&permit);
    for (written, cpu) in [("half a", 4), ("", 4), ("100", 4), ("0", 1), ("2\n", 2)] {
        std::fs::write(&charge, written).unwrap();
        assert_eq!(counted(dir.path()).0, Some(cpu), "{written:?}");
    }
}

/// Date the charge of `permit` `age` ago, as if its follower last wrote it
/// then.
fn age_charge(permit: &Permit, age: Duration) {
    std::fs::File::options()
        .write(true)
        .open(charge_file(permit))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

#[test]
fn a_charge_that_is_not_renewed_lapses_to_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = reserve_permit(&pool, Some(4), Some(1024));
    permit.charge_cpu(1).unwrap();
    age_charge(&permit, CHARGE_LAPSE - CHARGE_SKEW - Duration::from_secs(1));
    assert_eq!(counted(dir.path()).0, Some(1), "still renewed in time");
    age_charge(&permit, CHARGE_LAPSE - CHARGE_SKEW + Duration::from_secs(1));
    assert_eq!(counted(dir.path()), (Some(4), Some(1024), 4));
    // A charge dated ahead of the clock counts only within the skew, so it
    // cannot outlast the lapse either.
    let date_ahead = |ahead| {
        std::fs::File::options()
            .write(true)
            .open(charge_file(&permit))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + ahead)
            .unwrap();
    };
    date_ahead(CHARGE_SKEW / 2);
    assert_eq!(counted(dir.path()).0, Some(1));
    date_ahead(CHARGE_SKEW + Duration::from_secs(1));
    assert_eq!(counted(dir.path()).0, Some(4));
}

#[test]
fn a_charge_at_the_full_grant_leaves_no_charge_behind() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let permit = reserve_permit(&pool, Some(4), None);
    permit.charge_cpu(1).unwrap();
    permit.charge_cpu(4).unwrap();
    assert!(!charge_file(&permit).exists());
    assert_eq!(counted(dir.path()).0, Some(4));
}

/// A reduced charge that can be neither replaced nor removed stays readable
/// and counts until it lapses, and then the full grant does.
#[cfg(unix)]
#[test]
fn a_stranded_charge_lapses_to_the_full_grant() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: `geteuid` only reads the caller's identity.
    if unsafe { libc::geteuid() } == 0 {
        // Root writes into a directory whatever its permissions.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = reserve_permit(&pool, Some(4), Some(1024));
    permit.charge_cpu(1).unwrap();
    let charges = dir.path().join(CHARGES_DIR);
    std::fs::set_permissions(&charges, std::fs::Permissions::from_mode(0o555)).unwrap();
    let raised = permit.charge_cpu(3);
    let rewritten = std::fs::read_to_string(charge_file(&permit));
    age_charge(&permit, CHARGE_LAPSE + Duration::from_secs(2));
    let lapsed = counted(dir.path());
    std::fs::set_permissions(&charges, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(raised.is_err());
    assert_eq!(rewritten.unwrap(), "1", "the old charge is still there");
    assert_eq!(lapsed, (Some(4), Some(1024), 4));
}

#[test]
fn a_charge_goes_with_its_lease() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let permit = reserve_permit(&pool, Some(4), None);
    permit.charge_cpu(1).unwrap();
    let charge = charge_file(&permit);
    drop(permit);
    assert!(!charge.exists());

    // A dead holder's lease and the charge it left.
    let dead = dir.path().join(LEASES_DIR).join("dead");
    std::fs::write(&dead, b"{}").unwrap();
    let left = dir.path().join(CHARGES_DIR).join("dead");
    std::fs::write(&left, b"1").unwrap();
    assert!(
        scan_leases(&dir.path().join(LEASES_DIR))
            .unwrap()
            .is_empty()
    );
    assert!(!dead.exists());
    assert!(!left.exists());
}
