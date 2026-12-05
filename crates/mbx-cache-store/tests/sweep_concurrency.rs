//! The sweep against a reader and a producer that use the store while it runs, through the agent a
//! build talks to (`CacheAgent`) and the collector's own entry point (`gc`). The laws are those of
//! store eviction invariants.md, "mbx"): `no_dangling`, no reader
//! finds a result naming a blob that is gone, and `publish_kept`, a producer that stored the blobs a
//! result names publishes it without refusal.

use mbx_cache_core::{
    AGENT_PROTOCOL_VERSION, AgentRequest, AgentResponse, CacheAgent, CacheDigest, CacheDirectory,
    CacheFileNode, RemoteActionResult,
};
use mbx_cache_store::gc;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const VERSION: &str = "sweep-concurrency";

/// One compilation's outputs where its producer staged them: the action descriptor, one output file
/// and the tree naming it, and the result naming all three.
struct Compilation {
    blobs: Vec<(CacheDigest, PathBuf)>,
    result: RemoteActionResult,
}

fn compilation(staging: &Path, name: &str) -> Compilation {
    let stage = |label: &str, bytes: &[u8]| {
        let path = staging.join(format!("{name}-{label}"));
        std::fs::write(&path, bytes).unwrap();
        (CacheDigest::blake3(bytes), path)
    };
    let action = stage("action", format!("action {name}").as_bytes());
    let output = stage("output", format!("output {name}").as_bytes());
    let tree = serde_json::to_vec(&CacheDirectory {
        directories: Vec::new(),
        files: vec![CacheFileNode {
            digest: output.0.clone(),
            executable: false,
            mode: 0o644,
            name: "out".into(),
        }],
        symlinks: Vec::new(),
        version: 1,
    })
    .unwrap();
    let tree = stage("tree", &tree);
    let result = RemoteActionResult {
        version: 1,
        action: action.0.clone(),
        metadata: None,
        output_root: Some(tree.0.clone()),
    };
    Compilation {
        blobs: vec![action, output, tree],
        result,
    }
}

impl Compilation {
    /// What a shim sends to publish it: each blob, then the result (rustc.rs `publish_result`).
    fn publish(&self) -> Vec<AgentRequest> {
        self.blobs
            .iter()
            .map(|(digest, source)| AgentRequest::StoreBlob {
                digest: digest.clone(),
                source: source.clone(),
                link: false,
            })
            .chain([AgentRequest::StoreActionResult {
                result: self.result.clone(),
            }])
            .collect()
    }

    fn digests(&self) -> Vec<CacheDigest> {
        self.blobs
            .iter()
            .map(|(digest, _)| digest.clone())
            .collect()
    }
}

/// A reader's look at one compilation, ordered so that what it sees is one instant of the store:
/// first which of its blobs are gone, then whether its result is still there. A blob never comes
/// back here (no producer runs), so a result found after one of its blobs was seen gone was in the
/// store together with that blob's absence.
async fn dangling(reader: &CacheAgent, compilation: &Compilation) -> Option<String> {
    let mut responses = reader
        .handle_requests([AgentRequest::FindBlobs {
            digests: compilation.digests(),
        }])
        .await;
    let Some(AgentResponse::Blobs { paths }) = responses.pop() else {
        panic!("FindBlobs answered {responses:?}");
    };
    let gone = compilation
        .digests()
        .into_iter()
        .zip(paths)
        .filter(|(_, path)| path.is_none())
        .map(|(digest, _)| digest.hash)
        .collect::<Vec<_>>();
    if gone.is_empty() {
        return None;
    }
    let mut responses = reader
        .handle_requests([AgentRequest::FindActionResult {
            action: compilation.result.action.clone(),
        }])
        .await;
    match responses.pop() {
        Some(AgentResponse::ActionResult { result: None }) => None,
        Some(AgentResponse::ActionResult { result: Some(_) }) => Some(format!(
            "result {} found after its blobs {gone:?} were gone",
            compilation.result.action.hash
        )),
        other => panic!("FindActionResult answered {other:?}"),
    }
}

/// `no_dangling` (the model's `t_window`, run concurrently): a sweep to a budget of 0 takes every
/// blob of every result while a reader keeps looking them up. Each time the reader finds a blob gone,
/// the result naming it must already be gone: otherwise a build looking the result up at that
/// moment restores it and fails with `cached action is missing blob` (materialize.rs), a miss and a
/// compile.
#[test]
fn a_reader_during_a_sweep_never_finds_a_result_whose_blob_is_gone() {
    const ROUNDS: usize = 8;
    const RESULTS: usize = 64;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut violations = Vec::new();
    let mut concurrent = 0usize;
    for round in 0..ROUNDS {
        let store = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let compilations = (0..RESULTS)
            .map(|n| compilation(staging.path(), &format!("{round}-{n}")))
            .collect::<Vec<_>>();
        let producer = CacheAgent::new(store.path(), VERSION);
        for compilation in &compilations {
            for response in runtime.block_on(producer.handle_requests(compilation.publish())) {
                assert!(
                    matches!(
                        response,
                        AgentResponse::Stored { .. } | AgentResponse::ActionStored { .. }
                    ),
                    "publish answered {response:?}"
                );
            }
        }
        drop(producer);
        let reader = CacheAgent::new(store.path(), VERSION);
        let started = Barrier::new(2);
        let swept = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| {
                started.wait();
                let outcome = gc(store.path(), 0);
                swept.store(true, Ordering::SeqCst);
                outcome
            });
            started.wait();
            while !swept.load(Ordering::SeqCst) {
                for compilation in &compilations {
                    concurrent += 1;
                    violations.extend(runtime.block_on(dangling(&reader, compilation)));
                }
            }
            let outcome = sweeper.join().unwrap().unwrap();
            assert_eq!(outcome.removed_objects, 3 * RESULTS as u64);
            assert_eq!(outcome.removed_action_results, RESULTS as u64);
        });
    }
    assert!(concurrent > 0, "the reader never ran during a sweep");
    assert!(
        violations.is_empty(),
        "[StoreBlob, Publish, SweepObjects 0, Use] (t_window) with the Use during the sweep: \
         {} of {concurrent} lookups found a result naming a blob already gone, first: {}",
        violations.len(),
        violations[0]
    );
}

/// One connection to the agent, as a shim holds it for one compilation.
struct Connection {
    stream: BufReader<DuplexStream>,
}

impl Connection {
    async fn open(stream: DuplexStream) -> Self {
        let mut connection = Self {
            stream: BufReader::new(stream),
        };
        let hello = connection
            .request(AgentRequest::Hello {
                protocol: AGENT_PROTOCOL_VERSION,
                client_version: VERSION.into(),
            })
            .await;
        assert!(
            matches!(hello, AgentResponse::Hello { .. }),
            "hello answered {hello:?}"
        );
        connection
    }

    async fn request(&mut self, request: AgentRequest) -> AgentResponse {
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        self.stream.get_mut().write_all(&line).await.unwrap();
        let mut response = String::new();
        self.stream.read_line(&mut response).await.unwrap();
        serde_json::from_str(&response).unwrap()
    }
}

/// `publish_kept` and `in_flight_kept` (the model's `t_inflight`): a producer stores the blobs a
/// result names, a sweep to a budget of 0 runs, and the producer publishes. The sweep must leave the
/// producer's blobs, so the publish lands; before the producer held them, `store` refused it
/// (local.rs, "cannot publish an action result with a missing blob") and the wrapper compiled the
/// crate a second time (rustc.rs `publish_result`, session.rs).
#[tokio::test]
async fn a_publish_after_a_sweep_between_its_stores_and_it_lands() {
    let store = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let compilation = compilation(staging.path(), "producer");
    let agent = CacheAgent::new(store.path(), VERSION);
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serving = tokio::spawn(async move { agent.handle_connection(server).await });
    let mut connection = Connection::open(client).await;
    let mut requests = compilation.publish();
    let publish = requests.pop().unwrap();
    for request in requests {
        let response = connection.request(request).await;
        assert!(
            matches!(response, AgentResponse::Stored { .. }),
            "StoreBlob answered {response:?}"
        );
    }

    let swept = gc(store.path(), 0).unwrap();

    let published = connection.request(publish).await;
    assert!(
        matches!(published, AgentResponse::ActionStored { .. }),
        "[StoreBlob action, StoreBlob output, StoreBlob tree, SweepObjects 0, Publish] \
         (t_inflight): the sweep took {} of the producer's blobs and the publish answered \
         {published:?}",
        swept.removed_objects
    );
    assert_eq!(swept.removed_objects, 0);
    drop(connection);
    serving.await.unwrap().unwrap();

    // Published, the blobs are the result's: the next sweep takes them with it.
    let swept = gc(store.path(), 0).unwrap();
    assert_eq!(swept.removed_objects, 3);
    assert_eq!(swept.removed_action_results, 1);
}

/// A producer that goes away before it publishes holds nothing: its connection closes, the agent
/// drops its leases with it, and a crashed process's descriptors close with it, so the next sweep
/// may take what it stored (the model's `Abandon`).
#[tokio::test]
async fn a_producer_that_goes_away_leaves_its_blobs_to_the_sweep() {
    let store = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let compilation = compilation(staging.path(), "abandoned");
    let agent = CacheAgent::new(store.path(), VERSION);
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serving = tokio::spawn(async move { agent.handle_connection(server).await });
    let mut connection = Connection::open(client).await;
    let mut requests = compilation.publish();
    requests.pop();
    for request in requests {
        let response = connection.request(request).await;
        assert!(
            matches!(response, AgentResponse::Stored { .. }),
            "StoreBlob answered {response:?}"
        );
    }
    drop(connection);
    serving.await.unwrap().unwrap();

    let swept = gc(store.path(), 0).unwrap();
    assert_eq!(swept.removed_objects, 3);
}
