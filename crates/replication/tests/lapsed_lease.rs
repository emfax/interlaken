//! A leader whose lease lapses while an accepted proposal is outstanding
//! (ADR-0037): it commits again in the same term, without reusing the
//! outstanding proposal's timestamp or missing a conflict with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use interlaken_replication::{
    MemoryNetwork, MemoryTransport, ReplicaConfig, ReplicaNode, Request, Response, Transport,
    TransportError,
};
use interlaken_storage::{Error, FjallStorage, Storage, StorageOptions, TxnOptions};

/// What the network withholds.
#[derive(Default)]
struct Faults {
    /// Everything.
    all: AtomicBool,
    /// Log entries; heartbeats pass.
    entries: AtomicBool,
}

/// A transport that withholds what its faults say.
struct Faulty {
    /// The network.
    inner: MemoryTransport,
    /// What it withholds.
    faults: Arc<Faults>,
}

impl Transport for Faulty {
    /// Deliver `request` unless it's withheld.
    async fn send(&self, target: u64, request: Request) -> Result<Response, TransportError> {
        let entries = matches!(&request, Request::Append(append) if !append.entries.is_empty());
        if self.faults.all.load(Ordering::SeqCst)
            || (entries && self.faults.entries.load(Ordering::SeqCst))
        {
            return Err(TransportError::NotDelivered("withheld".into()));
        }
        self.inner.send(target, request).await
    }
}

/// Begin a transaction writing `key` = `value`.
async fn write(storage: &FjallStorage, key: &str, value: &str) -> interlaken_storage::Txn {
    let txn = storage.begin(TxnOptions::default()).await.unwrap();
    txn.put(
        Bytes::copy_from_slice(key.as_bytes()),
        Bytes::copy_from_slice(value.as_bytes()),
    )
    .unwrap();
    txn
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert, with a proposal accepted before the lease lapsed still
/// outstanding after it's renewed, that a rejected commit gets a later
/// timestamp, and one that conflicts with the outstanding one is refused.
async fn outstanding_proposals_settle_first() {
    let faults = Arc::new(Faults::default());
    let network = MemoryNetwork::new();
    let ids = [1, 2, 3];
    let mut nodes = Vec::new();
    let mut dirs = Vec::new();
    for id in ids {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ReplicaConfig::new(id);
        config.heartbeat = Duration::from_millis(100);
        config.election_min = Duration::from_millis(2000);
        config.election_max = Duration::from_millis(2100);
        config.commit.timeout = Duration::from_secs(10);
        let transport = Faulty {
            inner: network.transport(id),
            faults: Arc::clone(&faults),
        };
        let node = ReplicaNode::open(
            dir.path().to_path_buf(),
            StorageOptions::default(),
            config,
            transport,
        )
        .await
        .unwrap();
        network.register(id, node.handler());
        nodes.push(node);
        dirs.push(dir);
    }
    nodes[0].initialize(&ids).await.unwrap();
    let mut leader = None;
    for _ in 0..400 {
        leader = nodes.iter().position(|n| n.status().role == "leader");
        if leader.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let leader = &nodes[leader.expect("a leader")];
    let storage = leader.storage();
    write(storage, "before", "1").await.commit().await.unwrap();
    let term = leader.status().term;

    // Begun first: beginning waits for a quorum.
    let accepted = write(storage, "a", "accepted").await;
    let rejected = write(storage, "r", "rejected").await;
    let conflicting = write(storage, "a", "conflicting").await;

    faults.entries.store(true, Ordering::SeqCst);
    let accepted = tokio::spawn(async move { accepted.commit().await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    faults.all.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(2400)).await;
    let rejected = tokio::spawn(async move { rejected.commit().await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Heartbeats renew the lease; the accepted entry stays outstanding.
    faults.all.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let conflicting = tokio::spawn(async move { conflicting.commit().await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    faults.entries.store(false, Ordering::SeqCst);

    let accepted = accepted
        .await
        .unwrap()
        .expect("accepted")
        .commit_ts
        .unwrap();
    let rejected = rejected.await.unwrap().expect("retried").commit_ts.unwrap();
    let conflict = conflicting
        .await
        .unwrap()
        .expect_err("the conflict is seen");
    assert_eq!(leader.status().term, term, "in the same term");
    assert!(rejected > accepted, "{rejected:?} after {accepted:?}");
    assert!(
        matches!(conflict, Error::SerializationFailure(_)),
        "{conflict}"
    );
    for node in &nodes {
        for _ in 0..400 {
            if node.storage().visible_ts() >= rejected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let txn = node
            .storage()
            .begin(TxnOptions::default().read_only())
            .await
            .unwrap();
        let keys = vec![Bytes::from_static(b"a"), Bytes::from_static(b"r")];
        let values = txn.get_many(keys).await.unwrap();
        assert_eq!(values[0].as_deref(), Some(&b"accepted"[..]));
        assert_eq!(values[1].as_deref(), Some(&b"rejected"[..]));
    }
}
