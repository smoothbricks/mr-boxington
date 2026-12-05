//! The eviction sweep bound to its proven model, `specs/cowshed/laws/mbx_store.bend` in smoothbricks
//! (03_caches.md, "mbx"). The model's laws are proven for every trace of its operations under every
//! setting of its three switches; this driver shows the code is the model where the code has a
//! seam. It feeds the emitted model, and `sort_for_eviction` with `evict_objects`, the same stores:
//! the model's enumerated corpus and its seeded draws. After every sweep it holds the two evicted
//! sets to one another, the order of eviction included, and evaluates the model's `budget` and `lru`
//! checks on the code's own partition of the store.
//!
//! The model's lease reaches the code through `Removal::Blocked`: a blob a producer holds answers it,
//! and `evict_objects` skips such a blob without crossing into rooted ones (lib.rs, "Evict sorted
//! objects"), which is what the model's held blobs get.
//!
//! The laws of the store as a whole run on the real store (`Live`): the model's traces drive `gc`,
//! `LocalCas` and `LocalActionCache`, the model steps beside them under the setting the code is
//! ([`code`]), and the two must agree after every operation. A law the code does not hold yet fails
//! with the trace that refutes it and is ignored until it does; run those with `--ignored`.

use super::*;
use mbx_cache_core::{BlobLease, LocalActionCache};
use std::cell::RefCell;
use std::rc::Rc;

mod model;

use model::{Blob, List, Op, Pol, St, Swept};

fn items<T: Clone>(list: &Rc<List<T>>) -> Vec<T> {
    let mut out = Vec::new();
    let mut at = list.clone();
    while let List::Con(head, tail) = &*at {
        out.push(head.clone());
        let next = tail.clone();
        at = next;
    }
    out
}

fn list<T>(items: Vec<T>) -> Rc<List<T>> {
    items
        .into_iter()
        .rev()
        .fold(Rc::new(List::Nil), |tail, head| {
            Rc::new(List::Con(head, tail))
        })
}

/// A blob of the model's store: id, bytes, tick created, tick last used, whether a live checkout
/// roots it.
type Stored = (u64, u64, u64, u64, bool);

fn stored(blob: &Blob) -> Stored {
    let Blob::Blob(id, bytes, created, used, rooted) = blob;
    (*id, *bytes, *created, *used, *rooted)
}

fn path_of(id: u64) -> PathBuf {
    PathBuf::from(format!("cas/v1/blake3/{:02x}/{id}", id % 256))
}

fn id_of(path: &Path) -> u64 {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse().ok())
        .expect("a path this driver named")
}

fn at(tick: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(tick)
}

/// What the code's sweep did to a store.
struct CodeSweep {
    evicted: Vec<u64>,
    remaining: u64,
}

/// The sweep over a store the model describes: the blobs in walk order, the ids a producer holds
/// (answered `Blocked`), whether eviction reads the access time (`touch`) or the creation time, and
/// the budget.
fn code_sweep(blobs: &[Stored], held: &HashSet<u64>, touch: bool, budget: u64) -> CodeSweep {
    let mut objects = blobs
        .iter()
        .map(|&(id, bytes, created, used, _)| Entry {
            path: path_of(id),
            size: bytes,
            used: at(if touch { used } else { created }),
        })
        .collect::<Vec<_>>();
    let rooted = blobs
        .iter()
        .filter(|blob| blob.4)
        .map(|blob| path_of(blob.0))
        .collect::<HashSet<_>>();
    sort_for_eviction(&mut objects, &rooted);
    let live = blobs.iter().map(|blob| blob.1).sum::<u64>();
    let mut evicted = Vec::new();
    let outcome = evict_objects(&objects, &rooted, &HashMap::new(), live, budget, |path| {
        let id = id_of(path);
        if held.contains(&id) {
            return Ok(Removal::Blocked);
        }
        evicted.push(id);
        Ok(Removal::Removed)
    })
    .expect("a sweep whose unlink cannot fail");
    CodeSweep {
        evicted,
        remaining: outcome.remaining_bytes,
    }
}

/// What the sweeps of a run did: how many blobs they evicted and how many a producer held against
/// them. A run that evicts and holds nothing would pass for any code, so the tests insist on both.
#[derive(Default)]
struct Seen {
    evicted: usize,
    held: usize,
}

impl Seen {
    fn add(&mut self, other: Seen) {
        self.evicted += other.evicted;
        self.held += other.held;
    }
}
/// One store fed to the model and to the sweep alike.
struct Pair {
    pol: Pol,
    model: St,
    inputs: Vec<String>,
}

impl Pair {
    fn new(pol: Pol) -> Self {
        Self {
            pol,
            model: model::empty(),
            inputs: Vec::new(),
        }
    }

    fn switches(&self) -> (bool, bool) {
        let Pol::Pol(touch, lease, _atomic) = &self.pol;
        (*touch, *lease)
    }

    /// Feed `op` to the model; a sweep is first run on the code's store as the model has it.
    fn input(&mut self, op: &Op) -> Result<Seen, String> {
        self.inputs.push(model::show_Op(op));
        let seen = match op {
            Op::SweepObjects(budget) => self.same_sweep(*budget)?,
            _ => Seen::default(),
        };
        self.model = model::step(self.pol.clone(), op.clone(), self.model.clone());
        Ok(seen)
    }

    /// Sweep the store as it stands to `budget` in the model and in the code, and hold the two to
    /// the same evictions, the same bytes left and the model's checks on the code's partition.
    fn same_sweep(&self, budget: u64) -> Result<Seen, String> {
        let (touch, lease) = self.switches();
        let blobs = items(&model::bs_of(self.model.clone()));
        let held = if lease {
            items(&model::fl_of(self.model.clone()))
                .into_iter()
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        let want = items(&model::ev_after(
            self.pol.clone(),
            budget,
            self.model.clone(),
        ));
        let rows = blobs.iter().map(stored).collect::<Vec<_>>();
        let code = code_sweep(&rows, &held, touch, budget);
        if code.evicted != want {
            return Err(self.refused(&format!(
                "a sweep to {budget} evicts {want:?} in the model and {:?} in the code",
                code.evicted
            )));
        }
        let (holding, partition) = self.partition(&code.evicted, &held);
        let seen = Seen {
            evicted: code.evicted.len(),
            held: holding.len(),
        };
        let Swept::Swept(kept, _) = &partition;
        let left = items(kept)
            .iter()
            .chain(&holding)
            .map(|blob| stored(blob).1)
            .sum::<u64>();
        if left != code.remaining {
            return Err(self.refused(&format!(
                "a sweep to {budget} leaves {left} bytes by the model's count and {} by the code's",
                code.remaining
            )));
        }
        if !model::done_sw(list(holding), partition.clone(), touch, budget) {
            return Err(self.refused(&format!(
                "budget fails on the code's sweep to {budget}: it evicted {:?}",
                code.evicted
            )));
        }
        if touch && !model::lru_sw(partition) {
            return Err(self.refused(&format!(
                "lru fails on the code's sweep to {budget}: it evicted {:?}",
                code.evicted
            )));
        }
        Ok(seen)
    }

    /// The store split as the model's checks read it: the blobs a producer holds, and what the
    /// sweep left and took of the rest.
    fn partition(&self, evicted: &[u64], held: &HashSet<u64>) -> (Vec<Blob>, Swept) {
        let blobs = items(&model::bs_of(self.model.clone()));
        let (mut holding, mut kept, mut taken) = (Vec::new(), Vec::new(), Vec::new());
        for blob in &blobs {
            if held.contains(&stored(blob).0) {
                holding.push(blob.clone());
            } else if !evicted.contains(&stored(blob).0) {
                kept.push(blob.clone());
            }
        }
        for id in evicted {
            taken.extend(blobs.iter().find(|blob| stored(blob).0 == *id).cloned());
        }
        (holding, Swept::Swept(list(kept), list(taken)))
    }

    fn refused(&self, what: &str) -> String {
        format!(
            "{what}, after the inputs [{}] under {}",
            self.inputs.join(", "),
            self.switches_shown()
        )
    }

    fn switches_shown(&self) -> String {
        let Pol::Pol(touch, lease, atomic) = &self.pol;
        format!("touch {touch}, lease {lease}, atomic {atomic}")
    }

    /// The inputs, then a last sweep to `budget`.
    fn run(pol: &Pol, ops: &Rc<List<Op>>, budget: u64) -> Result<Seen, String> {
        let mut pair = Self::new(pol.clone());
        let mut seen = Seen::default();
        for op in items(ops) {
            seen.add(pair.input(&op)?);
        }
        seen.add(pair.same_sweep(budget)?);
        Ok(seen)
    }
}

/// Every enumerated input sequence of the model's corpus under every setting, and the model's own
/// law checks on it.
#[test]
fn the_sweep_is_the_model_on_its_corpus() {
    let mut seen = Seen::default();
    for (pol, budget, ops) in model::corpus_budget() {
        seen.add(Pair::run(&pol, &ops, budget).unwrap());
        let (holds, value) = model::law_budget(pol, budget, ops.clone());
        assert!(
            holds,
            "the emitted model breaks budget on {}: {value}",
            model::show_ListOp(&ops)
        );
    }
}

/// The model's seeded draws: longer sequences, the same stream every target draws.
#[test]
fn the_sweep_is_the_model_on_seeded_inputs() {
    let mut rng = model::Rng(model::SEED_BUDGET);
    let mut seen = Seen::default();
    let mut evicting = HashSet::new();
    for _ in 0..model::PROPS_BUDGET {
        let pol = model::gen_Pol(&mut rng, model::PROP_LEN_BUDGET);
        let budget = model::gen_Nat(&mut rng, model::PROP_LEN_BUDGET);
        let ops = model::gen_ListOp(&mut rng, model::PROP_LEN_BUDGET);
        let run = Pair::run(&pol, &ops, budget).unwrap();
        if run.evicted > 0 {
            let Pol::Pol(touch, lease, atomic) = pol;
            evicting.insert((touch, lease, atomic));
        }
        seen.add(run);
    }
    assert_eq!(
        evicting.len(),
        8,
        "a setting of the model never evicted: {evicting:?}"
    );
    assert!(seen.held > 0, "no sweep met a blob a producer held");
}

/// Every trace of up to three operations over a small alphabet, under every setting and every final
/// budget. The emitted corpus draws each number from {0}, so it never fills a store; the alphabet
/// here has two blob sizes, results that name one blob and two, uses, rooting, a producer that
/// gives up, and sweeps to budgets 0 to 2.
#[test]
fn the_sweep_is_the_model_on_every_short_trace() {
    let alphabet = [
        Op::StoreBlob(0, 1),
        Op::StoreBlob(0, 2),
        Op::StoreBlob(1, 1),
        Op::StoreBlob(1, 2),
        Op::Publish(10, list(vec![0])),
        Op::Publish(11, list(vec![0, 1])),
        Op::Use(10),
        Op::Use(11),
        Op::Root(0, true),
        Op::Root(0, false),
        Op::Abandon(0),
        Op::SweepObjects(0),
        Op::SweepObjects(1),
        Op::SweepObjects(2),
    ];
    let mut traces = vec![Vec::new()];
    let mut layer = vec![Vec::new()];
    for _ in 0..3 {
        layer = layer
            .iter()
            .flat_map(|trace: &Vec<Op>| {
                alphabet.iter().map(move |op| {
                    let mut longer = trace.clone();
                    longer.push(op.clone());
                    longer
                })
            })
            .collect();
        traces.extend(layer.clone());
    }
    let mut seen = Seen::default();
    for (touch, lease, atomic) in (0..8).map(|n| (n & 1 == 1, n & 2 == 2, n & 4 == 4)) {
        let pol = Pol::Pol(touch, lease, atomic);
        for trace in &traces {
            for budget in 0..3 {
                seen.add(Pair::run(&pol, &list(trace.clone()), budget).unwrap());
            }
        }
    }
    assert!(seen.evicted > 1000, "the short traces evict too little");
    assert!(seen.held > 1000, "the short traces hold too little");
}
/// The model's `t_lru`: blob 1 is stored first and used last (a hit on the result that names it),
/// blob 2 is stored after it and never used, and a sweep with a budget of 1 evicts one of them.
/// A build without `record_use` (upstream 8add551) on the noatime volume ranks by creation, so the
/// code evicts blob 1, the blob the hit just used: the model's `lru` fails on the code's own sweep.
/// With the access time written on a use, as cowshed's pin (8cd8f6b) does, the code evicts blob 2
/// and `lru` holds. `record_use` guards this regression.
#[test]
fn a_build_without_record_use_evicts_the_blob_a_hit_just_used() {
    let trace = [
        Op::StoreBlob(1, 1),
        Op::StoreBlob(2, 1),
        Op::Publish(10, list(vec![1])),
        Op::Use(10),
    ];
    let sweep = |pol: Pol| {
        let mut pair = Pair::new(pol);
        for op in &trace {
            pair.input(op).unwrap();
        }
        let (touch, _) = pair.switches();
        let rows = items(&model::bs_of(pair.model.clone()))
            .iter()
            .map(stored)
            .collect::<Vec<_>>();
        let code = code_sweep(&rows, &HashSet::new(), touch, 1);
        let (_, partition) = pair.partition(&code.evicted, &HashSet::new());
        (code.evicted, model::lru_sw(partition))
    };
    let (evicted, lru) = sweep(model::pin());
    assert_eq!(
        evicted,
        [1],
        "without record_use eviction ranks by creation"
    );
    assert!(!lru, "lru is refuted without record_use");
    let (evicted, lru) = sweep(model::head());
    assert_eq!(evicted, [2], "with record_use eviction ranks by use");
    assert!(lru, "lru holds with record_use");
}

/// The setting of the model the code is: the agent writes the access time of each use
/// (`record_use`, touch), a producer leases each blob it stores until it publishes or goes away and
/// the sweep leaves a leased blob (`BlobLease`, `evict_object`, lease), and a sweep drops every
/// result naming an object before it unlinks the object (`evict_object`, atomic).
fn code() -> Pol {
    Pol::Pol(true, true, true)
}

/// The real store driven by the model's operations, the model stepped beside it under [`code`]:
/// after every operation the two must hold the same blobs and results and have counted the same
/// refused publishes (`redo`) and dangling lookups (`dang`).
///
/// Blob `id` holds the bytes `blob {id}`, and its producer leases it when it stores it, as the
/// agent does (agent.rs `store_blob`); a publish gives up one lease on each blob it names and an
/// abandon one on its blob, as the model's `release` and `Abandon` do. A result names one or two
/// blobs: the first is its action descriptor, so the record is keyed by it, and the second its
/// metadata, the two names the store checks when it publishes. A sweep runs `gc` to a budget of 0,
/// the only budget whose real bytes match the model's, and a reader looks every published result
/// up after each object the sweep unlinks: each look is a `Use` the model's sweep, a single step,
/// leaves no room for.
struct Live {
    store: tempfile::TempDir,
    model: St,
    inputs: Vec<String>,
    /// Every blob id an input stored, whether or not the store still has it.
    blobs: BTreeSet<u64>,
    /// The leases producers hold, by blob id, one per store not yet published or abandoned.
    leases: Vec<(u64, BlobLease)>,
    results: BTreeMap<u64, RemoteActionResult>,
    dang: Rc<RefCell<u64>>,
    redo: u64,
}

impl Live {
    fn new() -> Self {
        Self {
            store: tempfile::tempdir().unwrap(),
            model: model::empty(),
            inputs: Vec::new(),
            blobs: BTreeSet::new(),
            leases: Vec::new(),
            results: BTreeMap::new(),
            dang: Rc::new(RefCell::new(0)),
            redo: 0,
        }
    }

    fn digest(id: u64) -> CacheDigest {
        CacheDigest::blake3(format!("blob {id}").as_bytes())
    }

    fn record(id: u64, names: &[u64]) -> RemoteActionResult {
        let (action, metadata) = match names {
            [action] => (*action, None),
            [action, metadata] => (*action, Some(Self::digest(*metadata))),
            _ => panic!("result {id} names {names:?}: this driver maps one or two names"),
        };
        RemoteActionResult {
            version: 1,
            action: Self::digest(action),
            metadata,
            output_root: None,
        }
    }

    /// Give up one lease on blob `id`, if a producer holds one.
    fn release(&mut self, id: u64) {
        if let Some(at) = self.leases.iter().position(|(held, _)| *held == id) {
            self.leases.remove(at);
        }
    }

    /// Whether a lookup of `result` now finds it naming a blob that is gone. The blobs are looked at
    /// first and the record after, so a record found is one the store held together with that
    /// absence: no blob comes back during a sweep.
    fn dangles(store: &Path, result: &RemoteActionResult) -> bool {
        let cas = LocalCas::new(store);
        let gone = [Some(&result.action), result.metadata.as_ref()]
            .into_iter()
            .flatten()
            .any(|digest| matches!(cas.find(digest), Ok(None)));
        gone && matches!(
            LocalActionCache::new(store).find(&result.action),
            Ok(Some(_))
        )
    }

    fn input(&mut self, op: &Op) {
        self.inputs.push(model::show_Op(op));
        match op {
            Op::StoreBlob(id, _) => {
                let digest = Self::digest(*id);
                let cas = LocalCas::new(self.store.path());
                cas.store_bytes(&digest, format!("blob {id}").as_bytes())
                    .unwrap();
                let lease = cas.lease(&digest).unwrap().expect("a blob just stored");
                self.leases.push((*id, lease));
                self.blobs.insert(*id);
            }
            Op::Publish(id, names) => {
                let names = items(names);
                let record = Self::record(*id, &names);
                match LocalActionCache::new(self.store.path()).store(&record) {
                    Ok(_) => {
                        self.results.insert(*id, record);
                    }
                    Err(_) => self.redo += 1,
                }
                for name in names {
                    self.release(name);
                }
            }
            Op::Abandon(id) => self.release(*id),
            Op::Use(id) => {
                if let Some(record) = self.results.get(id)
                    && Self::dangles(self.store.path(), record)
                {
                    *self.dang.borrow_mut() += 1;
                }
            }
            Op::SweepObjects(0) => {
                let reader = {
                    let store = self.store.path().to_path_buf();
                    let results = self.results.values().cloned().collect::<Vec<_>>();
                    let dang = self.dang.clone();
                    move |_: &Path| {
                        for record in &results {
                            if Self::dangles(&store, record) {
                                *dang.borrow_mut() += 1;
                            }
                        }
                    }
                };
                AFTER_OBJECT_EVICTION.with(|hook| *hook.borrow_mut() = Some(Box::new(reader)));
                let swept = gc(self.store.path(), 0);
                AFTER_OBJECT_EVICTION.with(|hook| *hook.borrow_mut() = None);
                swept.unwrap();
            }
            other => panic!("this driver does not map {}", model::show_Op(other)),
        }
        self.model = model::step(code(), op.clone(), self.model.clone());
        self.agree();
    }

    /// Hold the store to the model's state: the same blobs and results, the same counts.
    fn agree(&self) {
        let St::St(_, blobs, results, held, dang, redo) = &self.model;
        let ids = items(blobs)
            .iter()
            .map(|blob| stored(blob).0)
            .collect::<BTreeSet<_>>();
        let cas = LocalCas::new(self.store.path());
        let present = self
            .blobs
            .iter()
            .copied()
            .filter(|id| matches!(cas.find(&Self::digest(*id)), Ok(Some(_))))
            .collect::<BTreeSet<_>>();
        let after = || {
            format!(
                "after [{}] under {}",
                self.inputs.join(", "),
                model::show_Pol(&code())
            )
        };
        assert_eq!(
            present,
            ids,
            "the store's blobs are not the model's {}",
            after()
        );
        let listed = items(results)
            .iter()
            .map(|model::Res::Res(id, _)| *id)
            .collect::<BTreeSet<_>>();
        let actions = LocalActionCache::new(self.store.path());
        let found = self
            .results
            .iter()
            .filter(|(_, record)| matches!(actions.find(&record.action), Ok(Some(_))))
            .map(|(id, _)| *id)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            found,
            listed,
            "the store's results are not the model's {}",
            after()
        );
        let mut leased = self.leases.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        leased.sort_unstable();
        let mut holds = items(held);
        holds.sort_unstable();
        assert_eq!(leased, holds, "the leases are not the model's {}", after());
        assert_eq!(*self.dang.borrow(), *dang, "dang differs {}", after());
        assert_eq!(self.redo, *redo, "redo differs {}", after());
    }

    fn run(trace: &[Op]) -> Self {
        let mut live = Self::new();
        for op in trace {
            live.input(op);
        }
        live
    }
}

/// Law `in_flight_kept` and `publish_kept`, the model's `t_inflight`: a producer stored the blob a
/// result names, a sweep with a budget of 0 ran, and the producer publishes. Without the lease the
/// sweep unlinked the blob, so `store` refused the result (local.rs, "cannot publish an action
/// result with a missing blob"), `publish_result` returned that error (rustc.rs:990) and the
/// wrapper compiled the crate again (session.rs:1882). Queue: MBX-INFLIGHT-EVICT.
#[test]
fn a_blob_stored_and_not_yet_published_survives_a_sweep() {
    let trace = [
        Op::StoreBlob(1, 1),
        Op::SweepObjects(0),
        Op::Publish(10, list(vec![1])),
    ];
    let live = Live::run(&trace);
    assert_eq!(
        live.redo, 0,
        "[StoreBlob 1, SweepObjects 0, Publish 10 [1]] (t_inflight): the sweep evicted what the \
         producer had stored, so the publish was refused"
    );
}

/// The lease ends with its producer: a blob abandoned before its result was published, or whose
/// result was published, is the sweep's again.
#[test]
fn a_blob_its_producer_gave_up_goes_with_the_next_sweep() {
    for trace in [
        [Op::StoreBlob(1, 1), Op::Abandon(1), Op::SweepObjects(0)],
        [
            Op::StoreBlob(1, 1),
            Op::Publish(10, list(vec![1])),
            Op::SweepObjects(0),
        ],
    ] {
        let live = Live::run(&trace);
        assert!(
            matches!(
                LocalCas::new(live.store.path()).find(&Live::digest(1)),
                Ok(None)
            ),
            "{}: the sweep left the blob",
            live.inputs.join(", ")
        );
    }
}

/// Law `no_dangling`, the model's `t_window`: a result is published, a sweep with a budget of 0
/// evicts the blob it names, and a reader looks the result up. A sweep that unlinked the blob first
/// and dropped the result in a later pass left a window in which the reader found the result
/// (`LocalActionCache::find` reads the record and checks no blob, agent.rs `find_action_result`)
/// and then `cached action is missing blob` from `FindBlobs` (materialize.rs:82): a miss and a
/// compile. The reader here looks after every object the sweep unlinks. Queue:
/// MBX-SWEEP-RESULTS-FIRST.
#[test]
fn a_reader_never_finds_a_result_naming_an_absent_blob() {
    let trace = [
        Op::StoreBlob(1, 1),
        Op::Publish(10, list(vec![1])),
        Op::SweepObjects(0),
        Op::Use(10),
    ];
    let live = Live::run(&trace);
    assert_eq!(
        *live.dang.borrow(),
        0,
        "[StoreBlob 1, Publish 10 [1], SweepObjects 0, Use 10] (t_window): a reader during the \
         sweep found a result naming a blob already gone"
    );
}
