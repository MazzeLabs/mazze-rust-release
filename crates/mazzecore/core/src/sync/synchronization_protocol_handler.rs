// Copyright 2024 Mazze Foundation. All rights reserved.
// Mazze is free software and distributed under GNU General Public License.
// See http://www.gnu.org/licenses/

use super::{
    random, request_manager::RequestManager, Error, ErrorKind,
    SharedSynchronizationGraph, SynchronizationState,
};
use crate::{
    block_data_manager::BlockStatus,
    light_protocol::Provider as LightProvider,
    message::{decode_msg, Message, MsgId},
    sync::{
        message::{
            handle_rlp_message, msgid, Context, DynamicCapability,
            GetBlockHeadersResponse, Heartbeat, NewBlock, NewBlockHashes,
            NodeVersionInfo, StatusV3, TransactionDigests,
        },
        request_manager::{try_get_block_hashes, Request},
        state::SnapshotChunkSync,
        synchronization_phases::{SyncPhaseType, SynchronizationPhaseManager},
        synchronization_state::PeerFilter,
        StateSyncConfiguration,
        SYNCHRONIZATION_PROTOCOL_OLD_VERSIONS_TO_SUPPORT,
        SYNCHRONIZATION_PROTOCOL_VERSION, SYNC_PROTO_V1
    },
    ConsensusGraph, NodeType,
};
use io::TimerToken;
use malloc_size_of::{new_malloc_size_ops, MallocSizeOf};
use malloc_size_of_derive::MallocSizeOf as DeriveMallocSizeOf;
use mazze_internal_common::ChainIdParamsDeprecated;
use mazze_parameters::{block::MAX_BLOCK_SIZE_IN_BYTES, sync::*};
use mazze_types::H256;
use metrics::{
    register_meter_with_group, Counter, CounterUsize, Gauge, GaugeUsize, Meter,
    MeterTimer,
};
use network::{
    node_table::NodeId, service::ProtocolVersion,
    throttling::THROTTLING_SERVICE, Error as NetworkError, HandlerWorkType,
    NetworkContext, NetworkProtocolHandler, UpdateNodeOperation,
};
use parking_lot::{Mutex, RwLock};
use primitives::{Block, BlockHeader, EpochId, SignedTransaction};
use rand::{prelude::SliceRandom, Rng};
use rlp::Rlp;
use std::{
    cmp::{self, min},
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

lazy_static! {
    static ref TX_PROPAGATE_METER: Arc<dyn Meter> =
        register_meter_with_group("system_metrics", "tx_propagate_set_size");
    static ref TX_HASHES_PROPAGATE_METER: Arc<dyn Meter> =
        register_meter_with_group(
            "system_metrics",
            "tx_hashes_propagate_set_size"
        );
    static ref BLOCK_RECOVER_TIMER: Arc<dyn Meter> =
        register_meter_with_group("timer", "sync:recover_block");
    static ref PROPAGATE_TX_TIMER: Arc<dyn Meter> =
        register_meter_with_group("timer", "sync:propagate_tx_timer");
    /// Counter incremented every time backpressure is engaged (sync graph
    /// detected >= SYNC_CONSENSUS_BACKPRESSURE_BLOCK_GAP blocks ahead of
    /// consensus). Gauge exposes the current state (0/1) for dashboards.
    /// See docs/flow-audit.md G-CC-5.
    static ref BACKPRESSURE_ENGAGEMENTS: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "sync",
            "backpressure_engagements",
        );
    static ref BACKPRESSURE_ACTIVE: Arc<dyn Gauge<usize>> =
        GaugeUsize::register_with_group("sync", "backpressure_active");
    static ref SYNC_CONSENSUS_GAP: Arc<dyn Gauge<usize>> =
        GaugeUsize::register_with_group("sync", "consensus_lag_blocks");
    /// Transaction digest broadcast outcomes. Per-peer success/failure
    /// rate so SREs can detect "peer X is rejecting all our tx digests".
    /// See docs/flow-audit.md G-TX-2.
    static ref TX_PROPAGATE_BROADCAST_OK: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group("tx_propagate", "broadcast_ok");
    static ref TX_PROPAGATE_BROADCAST_FAILED: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "tx_propagate",
            "broadcast_failed",
        );
}

const TX_TIMER: TimerToken = 0;
const CHECK_REQUEST_TIMER: TimerToken = 1;
const BLOCK_CACHE_GC_TIMER: TimerToken = 2;
const CHECK_CATCH_UP_MODE_TIMER: TimerToken = 3;
const LOG_STATISTIC_TIMER: TimerToken = 4;
const TOTAL_WEIGHT_IN_PAST_TIMER: TimerToken = 5;
const CHECK_PEER_HEARTBEAT_TIMER: TimerToken = 6;
const CHECK_FUTURE_BLOCK_TIMER: TimerToken = 7;
const EXPIRE_BLOCK_GC_TIMER: TimerToken = 8;
const HEARTBEAT_TIMER: TimerToken = 9;
pub const CHECK_RPC_REQUEST_TIMER: TimerToken = 11;

const MAX_TXS_BYTES_TO_PROPAGATE: usize = 1024 * 1024; // 1MB

/// The maximum allowed gap between `best_epoch` and `latest_epoch_requested`.
const EPOCH_SYNC_MAX_GAP_START: u64 = 20000;
/// The max gap is increased if our best_epoch does not change after timeout.
const EPOCH_SYNC_MAX_GAP_INCREASE: u64 = 5000;
/// After 20 retries, the gap becomes 120000 epochs = 6 eras. This is usually
/// larger than the number of epochs after a checkpoint and gives a bound
/// of the memory usage to maintain downloaded blocks in Sync/Consensus Graph.
const EPOCH_SYNC_MAX_RETRY_COUNT: u64 = 20;
/// If not future epochs can be requested because of `EPOCH_SYNC_MAX_GAP`,
/// after waiting this timeout we'll request from `best_epoch` again.
const EPOCH_SYNC_RESTART_TIMEOUT_S: u64 = 60 * 10;
/// Epoch-hash window. An epoch leaves it when its hashes arrive, before its
/// headers are fetched and verified, so it bounds the discovery round trips
/// in flight, not memory (the seed horizon / max gap bound that). 300 epochs
/// in 30-epoch requests kept header catch-up at ~300 epochs per round trip
/// with the verification pool mostly idle.
const EPOCH_SYNC_MAX_INFLIGHT: u64 = 1200;
/// Epochs per GetBlockHashesByEpoch (servers answer up to
/// MAX_EPOCHS_TO_SEND = 128). The headers of one batch (~2.7 blocks per
/// epoch on the fleet) go out as one GetBlockHeaders and are verified as
/// one PoW batch, so larger batches also keep the worker pool busier.
const EPOCH_SYNC_BATCH_SIZE: u64 = 60;
// Bodies in flight. 400 capped a from-genesis archive at ~170 bodies/s with
// ~2.4 s round trips to its one archive peer (m2, 2026-10-22); 2000 bodies
// of the fleet's mostly small blocks still keep RAM bounded.
const BLOCK_SYNC_MAX_INFLIGHT: usize = 2000;
// Under backpressure, throttle body fetch so consensus can drain its queue --
// but bodies are precisely what lets consensus advance, so a 64-block cliff
// starves the pipe on an execution-bound node and deepens the body debt.
// Phase-0: raise to 256 (RAM stays bounded by the recover-queue byte cap and
// max_pending_execution_epochs). See docs/internal/throughput-plan-3000tps.md.
// Raised with BLOCK_SYNC_MAX_INFLIGHT: catch-up is backpressured most of
// the time, so 256 was the effective window.
const BLOCK_SYNC_MAX_INFLIGHT_BACKPRESSURE: usize = 1024;
// Engage backpressure when sync is 256 blocks (~64s) ahead of consensus.
const SYNC_CONSENSUS_BACKPRESSURE_BLOCK_GAP: usize = 256;
const ACTIVE_FRONTIER_RESCUE_BATCH_SIZE: usize = 128;
// §B5 (Phase-1 throughput): pause epoch/header discovery once the body-fill debt
// (blocks known-by-header but still awaiting bodies -- held in the sync-graph arena
// and NOT era-GC-able until filled) reaches this many blocks. Header/epoch intake
// otherwise races far ahead of body fetch and inflates the arena to
// SYNC_GRAPH_ARENA_HARD_CAP (200k), where orphan headers are dropped, desyncing DAG
// views and seeding the ~180k pivot fork. Set to 3/4 of that cap: discovery stops
// well before the drop threshold, the (parallel, §B3) body drain catches up, then
// discovery resumes -- pacing intake to body-fill capacity so the orphan-drop path
// stays pure DoS defense. Throttles only our own download schedule, not mining/peers.
const BODY_DEBT_EPOCH_THROTTLE: usize = 150_000;

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
pub enum SyncHandlerWorkType {
    RecoverPublic = 1,
    LocalMessage = 2,
    BlockHeaders = 3,
}

pub trait TaskSize {
    fn size(&self) -> usize {
        0
    }

    fn count(&self) -> usize {
        1
    }
}

/// FIFO queue to async execute tasks.
pub struct AsyncTaskQueue<T: TaskSize> {
    inner: RwLock<AsyncTaskQueueInner<T>>,
    work_type: HandlerWorkType,

    // The maximum number of elements in the queue.
    // Note we do not drop elements even when the queue is full to
    // keep the behavior of this queue consistent.
    max_capacity: usize,

    // Alpha for computing moving average.
    alpha: f64,
}

struct AsyncTaskQueueInner<T: TaskSize> {
    // Each task with the size it was counted at in `dispatch`: `pop`
    // subtracts that, not a fresh `task.size()`. A heap measurement that
    // came out smaller at pop than at dispatch left bytes in `size` for
    // good; the recover queue sat ~200 bytes under its 1 GB cap with
    // nothing in it and dropped every body response (full-fast sync from
    // genesis wedged at epoch 365529, 2026-11-12).
    tasks: VecDeque<(T, usize)>,
    size: usize,
    moving_average: f64,
}

impl<T: TaskSize> AsyncTaskQueue<T> {
    fn new(work_type: SyncHandlerWorkType, max_capacity: usize) -> Self {
        AsyncTaskQueue {
            inner: RwLock::new(AsyncTaskQueueInner {
                tasks: VecDeque::new(),
                size: 0,
                // Set to max value at start to avoid sending too many requests
                // at the start.
                moving_average: MAX_BLOCK_SIZE_IN_BYTES as f64,
            }),
            work_type: work_type as HandlerWorkType,
            max_capacity,
            // TODO: set a proper value.
            alpha: 0.001,
        }
    }

    pub fn dispatch(&self, io: &dyn NetworkContext, task: T) {
        let mut inner = self.inner.write();
        let incoming = task.size();

        // Enforce hard cap to avoid unbounded growth / OOM.
        if inner.size.saturating_add(incoming) > self.max_capacity {
            debug!(
                "AsyncTaskQueue full (size={} cap={}), dropping task (size={}, cnt={})",
                inner.size,
                self.max_capacity,
                incoming,
                task.count()
            );
            return;
        }

        // Each queued task is popped by exactly one dispatched work item, so
        // a task whose work item cannot be sent must not be queued: it would
        // sit in the queue forever and eat its capacity. Drop it like a
        // queue-full task; the request path fetches it again.
        if !io.dispatch_work(self.work_type) {
            debug!(
                "AsyncTaskQueue: event loop busy, dropping task (size={}, cnt={})",
                incoming,
                task.count()
            );
            return;
        }

        inner.size += incoming;
        // Compute moving average.
        if task.count() != 0 {
            inner.moving_average = self.alpha
                * (incoming / task.count()) as f64
                + (1.0 - self.alpha) * inner.moving_average;
        }
        inner.tasks.push_back((task, incoming));
        trace!(
            "AsyncTaskQueue dispatch: size={} average={}",
            inner.size,
            inner.moving_average,
        );
    }

    fn pop(&self) -> Option<T> {
        let mut inner = self.inner.write();
        let (task, size) = inner.tasks.pop_front()?;
        inner.size = inner.size.saturating_sub(size);
        trace!(
            "AsyncTaskQueue pop: size={} average={}",
            inner.size,
            inner.moving_average,
        );
        Some(task)
    }

    /// Bytes counted and tasks queued, for the periodic sync log.
    pub fn usage(&self) -> (usize, usize) {
        let inner = self.inner.read();
        (inner.size, inner.tasks.len())
    }

    fn size(&self) -> usize {
        self.inner.read().size
    }

    fn is_empty(&self) -> bool {
        self.inner.read().tasks.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.size() >= self.max_capacity
    }

    /// Return `true` if inflight insertion is successful.
    pub fn estimated_available_count(&self) -> usize {
        let inner = self.inner.read();
        if inner.size >= self.max_capacity {
            0
        } else if inner.moving_average != 0.0 {
            ((self.max_capacity - inner.size) as f64 / inner.moving_average)
                as usize
        } else {
            // This should never happen.
            self.max_capacity
        }
    }
}

#[derive(DeriveMallocSizeOf)]
pub struct RecoverPublicTask {
    blocks: Vec<Block>,
    requested: HashSet<H256>,
    delay: Option<Duration>,
    failed_peer: NodeId,
    compact: bool,
}

impl RecoverPublicTask {
    pub fn new(
        blocks: Vec<Block>, requested: HashSet<H256>, failed_peer: NodeId,
        compact: bool, delay: Option<Duration>,
    ) -> Self {
        RecoverPublicTask {
            blocks,
            requested,
            failed_peer,
            compact,
            delay,
        }
    }
}

impl TaskSize for RecoverPublicTask {
    fn size(&self) -> usize {
        let mut ops = new_malloc_size_ops();
        self.size_of(&mut ops) + std::mem::size_of::<Self>()
    }

    fn count(&self) -> usize {
        self.blocks.len()
    }
}

/// A peer's GetBlockHeadersResponse, verified and inserted on an IO worker
/// (`on_block_headers_task`) instead of the socket thread that received it:
/// header PoW keeps that thread busy for a whole batch, and every other
/// response from the same peer (epoch hashes, bodies) waited behind it --
/// in catch-up that stalled the request pipeline and timed requests out.
pub struct BlockHeadersTask {
    pub peer: NodeId,
    pub headers: Vec<BlockHeader>,
    pub requested: HashSet<H256>,
    pub chosen_peer: Option<NodeId>,
    pub delay: Option<Duration>,
}

impl TaskSize for BlockHeadersTask {
    fn size(&self) -> usize {
        // Headers are small and similar; a constant estimate keeps
        // `dispatch` cheap.
        self.headers.len() * 600 + std::mem::size_of::<Self>()
    }

    fn count(&self) -> usize {
        self.headers.len()
    }
}

pub struct LocalMessageTask {
    message: Vec<u8>,
}

impl TaskSize for LocalMessageTask {}

struct FutureBlockContainerInner {
    capacity: usize,
    size: usize,
    container: BTreeMap<u64, HashSet<H256>>,

    // The value is a tuple of the header corresponding to a hash and the peer
    // that we receive this header from. Since a header is only broadcast
    // after receiving its body, we should be able to receive the block body
    // from the peer successfully.
    hash_to_header_and_peer: HashMap<H256, (BlockHeader, NodeId)>,
}

impl FutureBlockContainerInner {
    pub fn new(capacity: usize) -> Self {
        FutureBlockContainerInner {
            capacity,
            size: 0,
            container: BTreeMap::new(),
            hash_to_header_and_peer: Default::default(),
        }
    }
}

pub struct FutureBlockContainer {
    inner: RwLock<FutureBlockContainerInner>,
}

impl FutureBlockContainer {
    pub fn new(capacity: usize) -> Self {
        FutureBlockContainer {
            inner: RwLock::new(FutureBlockContainerInner::new(capacity)),
        }
    }

    pub fn insert(&self, header: BlockHeader, peer: NodeId) {
        let inner = &mut *self.inner.write();
        let header_hash = header.hash();
        if inner.hash_to_header_and_peer.contains_key(&header_hash) {
            return;
        }
        let entry = inner
            .container
            .entry(header.timestamp())
            .or_insert(HashSet::new());
        if !entry.contains(&header_hash) {
            entry.insert(header_hash);
            inner
                .hash_to_header_and_peer
                .insert(header_hash, (header, peer));
            inner.size += 1;
        }

        if inner.size > inner.capacity {
            // Evict from the latest-timestamp slots down to a low-water mark
            // (~87.5% of capacity) so we don't pay eviction cost on every
            // subsequent insert when bursts arrive. Without this, the
            // original "remove exactly one" behaviour could fall behind a
            // sustained future-block burst at 4 bps and leak memory.
            let target = inner.capacity.saturating_sub(inner.capacity / 8);
            let mut empty_slots = Vec::new();
            let mut to_remove: Vec<H256> = Vec::new();
            for entry in inner.container.iter_mut().rev() {
                if inner.size.saturating_sub(to_remove.len()) <= target {
                    break;
                }
                if entry.1.is_empty() {
                    empty_slots.push(*entry.0);
                    continue;
                }
                // Drain this slot greedily; cheaper than re-walking the
                // BTreeMap for every single eviction.
                let drained: Vec<H256> = entry.1.iter().copied().collect();
                let still_needed =
                    inner.size.saturating_sub(to_remove.len()) - target;
                let take = drained.len().min(still_needed);
                for h in drained.into_iter().take(take) {
                    entry.1.remove(&h);
                    to_remove.push(h);
                }
                if entry.1.is_empty() {
                    empty_slots.push(*entry.0);
                }
            }

            for h in &to_remove {
                inner.hash_to_header_and_peer.remove(h);
            }
            inner.size = inner.size.saturating_sub(to_remove.len());

            for slot in empty_slots {
                inner.container.remove(&slot);
            }
        }
    }

    pub fn get_before(&self, timestamp: u64) -> Vec<(BlockHeader, NodeId)> {
        let mut inner = self.inner.write();
        let mut result = Vec::new();

        loop {
            let slot = if let Some(entry) = inner.container.iter().next() {
                Some(*entry.0)
            } else {
                None
            };

            if slot.is_none() || slot.unwrap() > timestamp {
                break;
            }

            let entry = inner.container.remove(&slot.unwrap()).unwrap();

            for header_hash in entry {
                result.push(inner.hash_to_header_and_peer.remove(&header_hash).expect(
                    "hash and header are inserted/removed together atomically",
                ));
            }
        }

        result
    }

    pub fn contains(&self, header_hash: &H256) -> bool {
        self.inner
            .read()
            .hash_to_header_and_peer
            .contains_key(header_hash)
    }
}

#[derive(DeriveMallocSizeOf)]
pub struct SynchronizationProtocolHandler {
    pub protocol_version: ProtocolVersion,

    pub protocol_config: ProtocolConfiguration,
    pub graph: SharedSynchronizationGraph,
    pub syn: Arc<SynchronizationState>,
    pub request_manager: Arc<RequestManager>,
    /// The latest `(requested_epoch_number, request_time, old_best_epoch,
    /// retry_count)`
    pub latest_epoch_requested: Mutex<(u64, Instant, u64, u64)>,
    #[ignore_malloc_size_of = "only stores reference to others"]
    pub phase_manager: SynchronizationPhaseManager,
    pub phase_manager_lock: Mutex<u32>,

    // Worker task queue for recover public
    #[ignore_malloc_size_of = "channels are not handled in MallocSizeOf"]
    pub recover_public_queue: Arc<AsyncTaskQueue<RecoverPublicTask>>,

    // Worker task queue for local message
    #[ignore_malloc_size_of = "channels are not handled in MallocSizeOf"]
    local_message: AsyncTaskQueue<LocalMessageTask>,

    // Worker task queue for received block headers (PoW verification)
    #[ignore_malloc_size_of = "channels are not handled in MallocSizeOf"]
    pub block_headers_queue: AsyncTaskQueue<BlockHeadersTask>,

    // state sync for any checkpoint
    #[ignore_malloc_size_of = "not used on archive nodes"]
    pub state_sync: Arc<SnapshotChunkSync>,

    /// The epoch id of the remotely synchronized state.
    /// This is always `None` for archive nodes.
    pub synced_epoch_id: Mutex<Option<EpochId>>,

    // provider for serving light protocol queries
    light_provider: Arc<LightProvider>,

    /// Dandelion++ routing of shielded transactions.
    #[ignore_malloc_size_of = "routing state only"]
    pub dandelion: crate::sync::dandelion::Dandelion,
    /// Fetching shielded history below this node's first executed epoch.
    #[ignore_malloc_size_of = "a cursor and a request only"]
    pub shielded_backfill: crate::sync::shielded_history::ShieldedBackfill,
}

#[derive(Clone, Default, DeriveMallocSizeOf)]
pub struct ProtocolConfiguration {
    pub is_consortium: bool,
    pub send_tx_period: Duration,
    pub check_request_period: Duration,
    pub check_phase_change_period: Duration,
    pub heartbeat_period_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub block_cache_gc_period: Duration,
    pub expire_block_gc_period: Duration,
    pub sync_expire_block_timeout: Duration,
    pub headers_request_timeout: Duration,
    pub blocks_request_timeout: Duration,
    pub transaction_request_timeout: Duration,
    pub snapshot_candidate_request_timeout: Duration,
    pub snapshot_manifest_request_timeout: Duration,
    pub snapshot_chunk_request_timeout: Duration,
    pub tx_maintained_for_peer_timeout: Duration,
    pub max_inflight_request_count: u64,
    pub received_tx_index_maintain_timeout: Duration,
    pub inflight_pending_tx_index_maintain_timeout: Duration,
    pub request_block_with_public: bool,
    pub max_trans_count_received_in_catch_up: u64,
    /// Hard cap on the cumulative number of transactions a single peer
    /// may submit during normal-phase operation. Past this, the
    /// connection is dropped (and the counter `txpool.rejected_per_peer_cap_total`
    /// increments). Coarse-grained — this is *cumulative*, not a
    /// rolling-window rate limit. A finer rate-limiter is tracked as
    /// M-2 in `docs/security-audit.md` deferred items.
    pub max_trans_count_per_peer_normal: u64,
    pub min_peers_tx_propagation: usize,
    pub max_peers_tx_propagation: usize,
    pub max_downloading_chunks: usize,
    pub max_downloading_chunk_attempts: usize,
    pub test_mode: bool,
    pub dev_mode: bool,
    pub throttling_config_file: Option<String>,
    pub chunk_size_byte: u64,
    pub timeout_observing_period_s: u64,
    pub max_allowed_timeout_in_observing_period: u64,
    pub demote_peer_for_timeout: bool,
    pub max_unprocessed_block_size: usize,
    pub max_pending_execution_epochs: usize,
    pub max_chunk_number_in_manifest: usize,
    pub allow_phase_change_without_peer: bool,
    pub min_phase_change_normal_peer_count: usize,
    pub check_status_genesis: bool,
}

impl SynchronizationProtocolHandler {
    pub fn new(
        node_type: NodeType, protocol_config: ProtocolConfiguration,
        state_sync_config: StateSyncConfiguration,
        initial_sync_phase: SyncPhaseType,
        sync_graph: SharedSynchronizationGraph,
        light_provider: Arc<LightProvider>, consensus: Arc<ConsensusGraph>,
    ) -> Self {
        let sync_state = Arc::new(SynchronizationState::new(
            protocol_config.is_consortium,
            node_type,
            protocol_config.allow_phase_change_without_peer,
            protocol_config.min_phase_change_normal_peer_count,
        ));
        let recover_public_queue = Arc::new(AsyncTaskQueue::new(
            SyncHandlerWorkType::RecoverPublic,
            protocol_config.max_unprocessed_block_size,
        ));
        let request_manager = Arc::new(RequestManager::new(
            &protocol_config,
            sync_state.clone(),
            recover_public_queue.clone(),
        ));

        let state_sync = Arc::new(SnapshotChunkSync::new(state_sync_config));

        Self {
            protocol_version: SYNCHRONIZATION_PROTOCOL_VERSION,
            protocol_config,
            graph: sync_graph.clone(),
            syn: sync_state.clone(),
            request_manager,
            latest_epoch_requested: Mutex::new((0, Instant::now(), 0, 0)),
            phase_manager: SynchronizationPhaseManager::new(
                initial_sync_phase,
                sync_state.clone(),
                sync_graph.clone(),
                state_sync.clone(),
                consensus,
            ),
            phase_manager_lock: Mutex::new(0),
            recover_public_queue,
            local_message: AsyncTaskQueue::new(
                SyncHandlerWorkType::LocalMessage,
                10000000000, // TODO: Set a better capacity.
            ),
            // ~400k headers. Never dropped in practice: the epoch window
            // bounds how many headers are requested at once.
            block_headers_queue: AsyncTaskQueue::new(
                SyncHandlerWorkType::BlockHeaders,
                256 * 1024 * 1024,
            ),
            state_sync,
            synced_epoch_id: Default::default(),
            light_provider,
            dandelion: Default::default(),
            shielded_backfill: Default::default(),
        }
    }

    /// Ids of the connected peers.
    pub fn peer_ids(&self) -> Vec<NodeId> {
        self.syn.peers.read().keys().copied().collect()
    }

    /// Ids of the connected peers this node dialed itself: the only stem
    /// successors (an attacker can open inbound connections at will).
    pub fn outbound_peer_ids(&self, io: &dyn NetworkContext) -> Vec<NodeId> {
        self.peer_ids()
            .into_iter()
            .filter(|id| io.get_peer_connection_origin(id) == Some(true))
            .collect()
    }

    /// Sends a pooled shielded transaction along `route`. Nothing is sent
    /// while the lane is inactive, so nodes that predate the message never
    /// receive it.
    pub fn relay_shielded(
        &self, io: &dyn NetworkContext, hash: H256,
        route: crate::sync::dandelion::Route, from: Option<&NodeId>,
    ) {
        use crate::sync::{dandelion::Route, message::ShieldedTransactions};
        let pool = self.graph.consensus.get_tx_pool();
        let tx = match pool.shielded.get(&hash) {
            Some(tx) => tx,
            None => return,
        };
        let msg = |stem: bool| ShieldedTransactions {
            stem,
            txs: vec![((*tx.body).clone(), (*tx.proof).clone())],
        };
        let result = match route {
            Route::Stem(peer) => msg(true).send(io, &peer),
            Route::Fluff => {
                let skip = from.copied().unwrap_or_default();
                if self.peer_ids().iter().all(|p| *p == skip) {
                    // Nobody to broadcast to: it is not public yet, so it is
                    // neither packed nor forgotten, and is retried later.
                    self.dandelion.retry_later(hash);
                    return;
                }
                // Fluffing: the transaction is public and may be packed.
                pool.shielded.mark_fluffed(&hash);
                self.broadcast_message(io, &skip, &msg(false))
            }
            // Already seen fluffing: public, and packable.
            Route::Drop => {
                pool.shielded.mark_fluffed(&hash);
                Ok(())
            }
            Route::Wait | Route::Ignore => Ok(()),
        };
        if let Err(e) = result {
            debug!("relaying shielded transaction {:?} failed: {:?}", hash, e);
        }
    }

    /// Starts stems for locally submitted shielded transactions and fluffs
    /// those whose embargo expired.
    fn propagate_shielded_transactions(&self, io: &dyn NetworkContext) {
        let pool = self.graph.consensus.get_tx_pool();
        if pool.machine().params().shielded.activation_height == u64::MAX {
            return;
        }
        let outbound = self.outbound_peer_ids(io);
        for hash in pool.shielded.take_originated() {
            match self.dandelion.route_originated(hash, &outbound) {
                // A single dev node has no peer: its own transactions are
                // packed locally. Anywhere else they wait for a successor,
                // since mining one's own transaction would reveal its origin.
                crate::sync::dandelion::Route::Wait if self.protocol_config.dev_mode => {
                    pool.shielded.mark_fluffed(&hash);
                }
                crate::sync::dandelion::Route::Wait => pool.shielded.mark_originated(hash),
                route => self.relay_shielded(io, hash, route, None),
            }
        }
        for hash in self.dandelion.expired_embargoes() {
            self.relay_shielded(io, hash, crate::sync::dandelion::Route::Fluff, None);
        }
    }

    pub fn node_type(&self) -> NodeType {
        if self.syn.is_full_node() {
            NodeType::Full
        } else {
            NodeType::Archive
        }
    }

    pub fn is_consortium(&self) -> bool {
        self.protocol_config.is_consortium
    }

    fn get_to_propagate_trans(&self) -> HashMap<H256, Arc<SignedTransaction>> {
        self.graph.get_to_propagate_trans()
    }

    fn set_to_propagate_trans(
        &self, transactions: HashMap<H256, Arc<SignedTransaction>>,
    ) {
        self.graph.set_to_propagate_trans(transactions);
    }

    pub fn catch_up_mode(&self) -> bool {
        if self.protocol_config.dev_mode {
            return false;
        }
        self.phase_manager.get_current_phase().phase_type()
            != SyncPhaseType::Normal
    }

    fn sync_consensus_block_lag(&self) -> usize {
        let statistics = self.graph.statistics.inner.read();
        statistics
            .sync_graph
            .inserted_block_count
            .saturating_sub(statistics.consensus_graph.inserted_block_count)
    }

    /// Heights below this are deep history: full nodes keep blocks and epoch
    /// sets only from about their era checkpoint up, so anything more than
    /// DEEP_HISTORY_ERAS eras below the lowest full peer's tip is asked of
    /// archive peers. 0 when every peer is an archive.
    fn deep_history_floor(&self) -> u64 {
        const DEEP_HISTORY_ERAS: u64 = 3;
        let era = self.graph.consensus.get_config().inner_conf.era_epoch_count;
        self.syn
            .peers
            .read()
            .values()
            .filter_map(|p| {
                let p = p.read();
                (p.node_type != NodeType::Archive).then_some(p.best_epoch)
            })
            .min()
            .map(|best| best.saturating_sub(DEEP_HISTORY_ERAS * era))
            .unwrap_or(0)
    }

    fn should_backpressure_block_requests(&self) -> bool {
        let lag = self.sync_consensus_block_lag();
        SYNC_CONSENSUS_GAP.update(lag);
        let active = self.catch_up_mode()
            && lag >= SYNC_CONSENSUS_BACKPRESSURE_BLOCK_GAP;
        // Detect rising edge: count only the transition into the
        // backpressured state. A re-engagement after recovering counts as a
        // new event.
        let prev_active = BACKPRESSURE_ACTIVE.value() != 0;
        if active && !prev_active {
            BACKPRESSURE_ENGAGEMENTS.inc(1);
        }
        BACKPRESSURE_ACTIVE.update(if active { 1 } else { 0 });
        active
    }

    pub fn in_recover_from_db_phase(&self) -> bool {
        let current_phase = self.phase_manager.get_current_phase();
        current_phase.phase_type()
            == SyncPhaseType::CatchUpRecoverBlockHeaderFromDB
            || current_phase.phase_type()
                == SyncPhaseType::CatchUpFillBlockBodyPhase
    }

    pub fn need_requesting_blocks(&self) -> bool {
        let current_phase = self.phase_manager.get_current_phase();
        if current_phase.phase_type() == SyncPhaseType::Normal {
            return true;
        }

        current_phase.phase_type() == SyncPhaseType::CatchUpSyncBlock
            && !self.should_backpressure_block_requests()
    }

    pub fn need_block_from_archive_node(&self) -> bool {
        let current_phase = self.phase_manager.get_current_phase();
        current_phase.phase_type() == SyncPhaseType::CatchUpSyncBlock
            && !self.syn.is_full_node()
    }

    fn peer_debug_context(&self, peer: &NodeId) -> String {
        if let Some(state) = self.syn.peers.read().get(peer).cloned() {
            let state = state.read();
            return format!(
                "peer_known=true handshaking=false peer_version={:?} node_type={:?} best_epoch={} latest_hashes={} heartbeat_ms={}",
                state.protocol_version,
                state.node_type,
                state.best_epoch,
                state.latest_block_hashes.len(),
                state.heartbeat.elapsed().as_millis(),
            );
        }

        let handshaking = self
            .syn
            .handshaking_peers
            .read()
            .get(peer)
            .map(|(version, since)| {
                format!(
                    "handshaking=true peer_version={:?} handshake_age_ms={}",
                    version,
                    since.elapsed().as_millis()
                )
            })
            .unwrap_or_else(|| "handshaking=false".to_string());

        format!("peer_known=false {}", handshaking)
    }

    pub fn preferred_peer_node_type_for_get_block(&self) -> Option<NodeType> {
        // Layer-5 archive body-fetch wedge (docs/internal/
        // archive-bodyfetch-investigation.md §3b): biasing GetBlocks toward
        // Archive peers during catch-up confined every body request to the
        // OTHER archive peer. `PeerFilter::select_all` only falls back to
        // non-archive peers when ZERO archive peers exist, so two mutually
        // peered archives (m1<->m2) each kept asking the other — never the
        // full/full-fast miner that actually mined and holds the recent body —
        // and both wedged together while miners advanced. The preference's only
        // real purpose is deep-history sync (non-archive nodes prune block
        // bodies below the era boundary — configuration.rs sets
        // additional_maintained_block_body_epoch_count = Some(0) for them), but
        // it was applied to ALL body requests including recent/frontier bodies
        // that every node holds. Treat all peers equally for block-body
        // requests: whoever has the body answers. Deep-history fetches may cost
        // a few extra rounds hitting pruned full nodes, but that self-heals via
        // re-request and never wedges. Also neutralize the batcher's re-stamp
        // (see remove_expired_flying_request).
        None
    }

    pub fn get_synchronization_graph(&self) -> SharedSynchronizationGraph {
        self.graph.clone()
    }

    pub fn get_request_manager(&self) -> Arc<RequestManager> {
        self.request_manager.clone()
    }

    pub fn append_received_transactions(
        &self, transactions: Vec<Arc<SignedTransaction>>,
    ) {
        // TODO(G-TX-4 in docs/flow-audit.md): a per-peer rate limit would
        // sit here. Today the only protection against an abusive peer
        // flooding the mempool is the global queue capacity in
        // `recover_public_queue`. The right fix is a per-NodeId token
        // bucket fed by request_manager's tx-digest accounting; deferred
        // because the immediate operational answer is the network-level
        // throttling service (`THROTTLING_SERVICE`) and there is no
        // recorded incident attributable to a single peer.
        self.request_manager
            .append_received_transactions(transactions);
    }

    fn dispatch_message(
        &self, io: &dyn NetworkContext, peer: &NodeId, msg_id: MsgId, rlp: Rlp,
    ) -> Result<(), Error> {
        trace!("Dispatching message: peer={:?}, msg_id={:?}", peer, msg_id);
        if !io.is_peer_self(peer) {
            if !self.syn.contains_peer(peer) {
                debug!(
                    "dispatch_message: Peer does not exist: peer={} msg_id={}",
                    peer, msg_id
                );
                // We may only receive status message from a peer not in
                // `syn.peers`, and this peer should be in
                // `syn.handshaking_peers`
                if !self.syn.handshaking_peers.read().contains_key(peer)
                    || msg_id != msgid::STATUS_V3
                {
                    debug!("Message from unknown peer {:?}", msg_id);
                    return Ok(());
                }
            } else {
                self.syn.update_heartbeat(peer);
            }
        }

        let ctx = Context {
            node_id: *peer,
            io,
            manager: self,
        };

        if !handle_rlp_message(msg_id, &ctx, &rlp)? {
            warn!("Unknown message: peer={:?} msgid={:?}", peer, msg_id);
            let reason =
                format!("unknown sync protocol message id {:?}", msg_id);
            warn!(
                "Disconnecting peer for unknown sync message: peer={} msgid={:?} protocol={:?} {}",
                peer,
                msg_id,
                io.get_protocol(),
                self.peer_debug_context(peer),
            );
            io.disconnect_peer(
                peer,
                Some(UpdateNodeOperation::Failure),
                reason.as_str(),
            );
        }

        Ok(())
    }

    /// Error handling for dispatched messages.
    fn handle_error(
        &self, io: &dyn NetworkContext, peer: &NodeId, msg_id: MsgId, e: Error,
    ) {
        let mut disconnect = true;
        let mut warn = true;
        let reason = format!("{}", e.0);
        let error_reason = format!("{:?}", e);
        let mut op = None;

        // NOTE, DO NOT USE WILDCARD IN THE FOLLOWING MATCH STATEMENT!
        // COMPILER WILL HELP TO FIND UNHANDLED ERROR CASES.
        match e.0 {
            ErrorKind::InvalidBlock => op = Some(UpdateNodeOperation::Failure),
            ErrorKind::InvalidGetBlockTxn(_) => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::InvalidStatus(_) => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::InvalidMessageFormat => {
                // Do not turn a possible version-skew or transient parse issue
                // into a long-lived blacklist entry.
                op = Some(UpdateNodeOperation::Failure)
            }
            ErrorKind::UnknownPeer => {
                warn = false;
                op = Some(UpdateNodeOperation::Failure)
            }
            // TODO handle the unexpected response case (timeout or real invalid
            // message type)
            ErrorKind::UnexpectedResponse => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::RequestNotFound => {
                disconnect = false;
                warn = false;
            }
            ErrorKind::InCatchUpMode(_) => {
                disconnect = false;
                warn = false;
            }
            ErrorKind::TooManyTrans => {}
            ErrorKind::InvalidTimestamp => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::InvalidSnapshotManifest(_) => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::InvalidSnapshotChunk(_) => {
                op = Some(UpdateNodeOperation::Demotion)
            }
            ErrorKind::EmptySnapshotChunk => disconnect = false,
            ErrorKind::AlreadyThrottled(_) => {
                op = Some(UpdateNodeOperation::Remove)
            }
            ErrorKind::Throttled(_, msg) => {
                disconnect = false;

                if let Err(e) = msg.send(io, peer) {
                    error!("failed to send throttled packet: {:?}", e);
                    disconnect = true;
                }
            }
            ErrorKind::Decoder(_) => op = Some(UpdateNodeOperation::Failure),
            ErrorKind::Io(_) => disconnect = false,
            ErrorKind::Network(kind) => match kind {
                network::ErrorKind::SendUnsupportedMessage { .. } => {
                    unreachable!(
                        "This is a bug in protocol version maintenance. {:?}",
                        kind
                    );
                }

                network::ErrorKind::MessageDeprecated { .. } => {
                    op = Some(UpdateNodeOperation::Failure);
                    error!(
                        "Peer sent us a deprecated message {:?}. Either it's a bug \
                        in protocol version maintenance or the peer is malicious.",
                        kind
                    );
                }

                network::ErrorKind::AddressParse => disconnect = false,
                network::ErrorKind::AddressResolve(_) => disconnect = false,
                network::ErrorKind::Auth => disconnect = false,
                network::ErrorKind::BadProtocol => {
                    op = Some(UpdateNodeOperation::Remove)
                }
                network::ErrorKind::BadAddr => disconnect = false,
                network::ErrorKind::Decoder(_) => {
                    op = Some(UpdateNodeOperation::Remove)
                }
                network::ErrorKind::Expired => disconnect = false,
                network::ErrorKind::Disconnect(_) => disconnect = false,
                network::ErrorKind::InvalidNodeId => disconnect = false,
                network::ErrorKind::OversizedPacket => disconnect = false,
                // It asks for data and does not read it.
                network::ErrorKind::SendQueueFull => {
                    op = Some(UpdateNodeOperation::Demotion)
                }
                network::ErrorKind::Io(_) => disconnect = false,
                network::ErrorKind::Throttling(_) => disconnect = false,
                network::ErrorKind::SocketIo(_) => {
                    op = Some(UpdateNodeOperation::Failure)
                }
                network::ErrorKind::Msg(_) => {
                    op = Some(UpdateNodeOperation::Failure)
                }
                network::ErrorKind::__Nonexhaustive {} => {
                    op = Some(UpdateNodeOperation::Failure)
                }
            },
            ErrorKind::Storage(_) => disconnect = false,
            ErrorKind::Msg(_) => op = Some(UpdateNodeOperation::Failure),
            ErrorKind::__Nonexhaustive {} => {
                op = Some(UpdateNodeOperation::Failure)
            }
            ErrorKind::InternalError(_) => {}
            ErrorKind::RpcCancelledByDisconnection => {}
            ErrorKind::RpcTimeout => {}
            ErrorKind::UnexpectedMessage(_) => {
                op = Some(UpdateNodeOperation::Failure)
            }
            ErrorKind::NotSupported(_) => disconnect = false,
        }

        if warn {
            warn!(
                "Error while handling message, peer={}, msgid={:?}, error={}",
                peer, msg_id, error_reason
            );
        } else {
            debug!(
                "Minor error while handling message, peer={}, msgid={:?}, error={}",
                peer, msg_id, error_reason
            );
        }

        if matches!(op, Some(UpdateNodeOperation::Remove)) {
            error!(
                "Sync peer removal decision: peer={} msgid={:?} protocol={:?} display_reason={} debug_reason={} {}",
                peer,
                msg_id,
                io.get_protocol(),
                reason,
                error_reason,
                self.peer_debug_context(peer),
            );
        }

        if disconnect {
            io.disconnect_peer(peer, op, reason.as_str());
        }
    }

    /// `request_epochs` in the catch-up phases that discover epochs (the
    /// same phases `start_sync` drives), from the request timer.
    fn continue_epoch_discovery(&self, io: &dyn NetworkContext) {
        let phase = self.phase_manager.get_current_phase().phase_type();
        if matches!(
            phase,
            SyncPhaseType::CatchUpSyncBlockHeader
                | SyncPhaseType::CatchUpSyncBlock
        ) && !self.graph.consensus.fast_sync_bootstrap_pending()
        {
            self.request_epochs(io);
        }
    }

    pub fn start_sync(&self, io: &dyn NetworkContext) {
        let current_phase_type =
            self.phase_manager.get_current_phase().phase_type();
        if current_phase_type == SyncPhaseType::CatchUpRecoverBlockHeaderFromDB
            || current_phase_type == SyncPhaseType::CatchUpFillBlockBodyPhase
        {
            return;
        }
        // A fresh fast-sync node roots its chain at a trusted checkpoint
        // before syncing anything (§5.19); headers from the true genesis
        // would only be thrown away (and their processing starves the
        // phase-change timer of the phase lock).
        if self.graph.consensus.fast_sync_bootstrap_pending() {
            return;
        }

        if current_phase_type != SyncPhaseType::Normal {
            self.request_epochs(io);
            let best_peer_epoch = self.syn.best_peer_epoch().unwrap_or(0);
            let my_best_epoch = self.graph.consensus.best_epoch_number();
            if my_best_epoch + REQUEST_TERMINAL_EPOCH_LAG_THRESHOLD
                >= best_peer_epoch
            {
                self.request_missing_terminals(io);
            }
        } else {
            self.request_missing_terminals(io);
        }
    }

    pub fn request_missing_terminals(&self, io: &dyn NetworkContext) {
        let peers: Vec<NodeId> =
            self.syn.peers.read().keys().cloned().collect();

        let mut requested = HashSet::new();

        let (_, era_genesis_height) =
            self.graph.get_genesis_hash_and_height_in_current_era();
        for peer in peers {
            if let Ok(info) = self.syn.get_peer_info(&peer) {
                if info.read().best_epoch < era_genesis_height {
                    // This peer is probably in catch-up mode, so we do not need
                    // to request these old terminal blocks.
                    continue;
                }
                let terminals = info.read().latest_block_hashes.clone();

                let to_request = terminals
                    .difference(&requested)
                    // We cannot filter out block headers with `data_man` here,
                    // otherwise if we crash before inserting a terminal into
                    // consensus, we will never process it
                    // after restarting in the tests where
                    // no new blocks are generated.
                    .filter(|h| !self.graph.contains_block_header(&h))
                    .cloned()
                    .collect::<Vec<H256>>();

                if terminals.len() > 0 {
                    debug!("Requesting terminals {:?}", to_request);
                }

                self.request_block_headers(
                    io,
                    Some(peer),
                    to_request.clone(),
                    true, /* ignore_db */
                );

                requested.extend(to_request);
            }
        }

        if requested.len() > 0 {
            debug!("{:?} missing terminal block(s) requested", requested.len());
        }
    }

    fn rescue_missing_frontier_dependencies(&self, io: &dyn NetworkContext) {
        let missing = self.graph.collect_missing_frontier_dependencies(
            ACTIVE_FRONTIER_RESCUE_BATCH_SIZE,
        );
        if missing.is_empty() {
            return;
        }
        // Keys leaked into the header in-flight set would strip these
        // hashes from the request below, every time.
        let cleared = self.request_manager.reconcile_inflight_header_orphans();
        if cleared > 0 {
            warn!(
                "frontier rescue: reconciled {} orphaned in-flight header \
                 request(s)",
                cleared
            );
        }

        debug!(
            "Active frontier rescue requesting {} missing dependency header(s): {:?}",
            missing.len(),
            missing
        );
        self.request_block_headers(
            io, None, missing, false, /* ignore_db */
        );
    }

    /// Request missing block bodies from random peers in batches.
    pub fn request_block_bodies(&self, io: &dyn NetworkContext) {
        // §5.23 frontier-stuck body recovery. Observed live on m1
        // archive: block 0x60b35d... at height 4242 pinned at
        // status=BLOCK_HEADER_GRAPH_READY with block_ready=false for
        // hours. Its hash was NEVER seen in any GetBlocks request even
        // though peers had the body — meaning the request manager's
        // in-flight set thought it was already flying (net_inflight_blocks
        // entry never cleared) AND/OR the block was missing from
        // block_to_fill_set. Both cases wedge the same way: the block
        // is skipped by the `.difference(&in_flight_blocks)` filter
        // below, or absent from the set entirely, so no request goes
        // out and the frontier never promotes.
        //
        // Defensive fix: on every tick, look at not_ready_blocks_frontier
        // for body-missing entries and (a) force-clear them from the
        // request manager's in-flight set so the filter doesn't skip
        // them, (b) re-insert them into block_to_fill_set idempotently.
        // The regular fetch pipeline immediately below then picks them
        // up. Idempotent under a fast path — collect_stuck returns
        // Vec::new() when the frontier is clean or catchup-locked.
        let mut stuck = self.graph.collect_stuck_frontier_bodies();
        // A frontier body that came without its pruned shielded proofs waits
        // here too (`witness_wait`). This fan-out asks every peer on every
        // tick and every body response, so it re-requested such a block ~37
        // times a second and kept an IO worker at 100% (2026-11-12).
        self.graph.retain_witness_due(&mut stuck);
        if !stuck.is_empty() {
            self.request_manager
                .remove_net_inflight_blocks(stuck.iter());
            // §5.26: §5.23 cleared only NET_INFLIGHT_BLOCKS, but the gate
            // that actually suppresses re-requests is the regular
            // GET_BLOCKS in-flight set read by `in_flight_blocks()` below
            // and retained-against by `GetBlocks::with_inflight`. A hash
            // orphaned there (request dropped/emptied without `on_removed`
            // firing) is filtered out of `to_request_blocks` forever, so no
            // GetBlocks ever goes out and the frontier never promotes.
            // Force-clear it here too so the `.difference` below includes
            // the stuck block. Observed live on m6: 3 body-missing frontier
            // blocks, 0 outgoing GetBlocks, missing_bodies frozen at 35398,
            // chain wedged at epoch 13017 while the fleet reached 52k+.
            self.request_manager.remove_inflight_blocks(stuck.iter());
            self.graph.reinsert_to_fill_set(&stuck);

            // §C: request the stuck FRONTIER bodies FIRST, with priority.
            // §5.23/§5.26 only ensured these hashes are in `block_to_fill_set`
            // and cleared from the in-flight set — but the general drain below
            // requests just `to_request_blocks[0..n]`, the first n of an
            // UNORDERED HashSet difference. During deep catch-up
            // `block_to_fill_set` holds 100k+ hashes while n is capped at
            // `max_inflight` (<=400), so a handful of frontier hashes sit far
            // beyond the cutoff and are never reached — the node fetches other
            // bodies (missing_bodies slowly falls) while the FRONTIER stays
            // frozen and the node wedges forever in CatchUpSyncBlock (observed
            // live: m5, 7 not-ready frontier blocks, missing_bodies 115642,
            // latest epoch pinned at 80383 for hours). These blocks are what
            // gates promotion, so request them directly and unconditionally.
            // `request_blocks_without_check` re-registers them in-flight, so
            // the `.difference()` drain below won't double-request them.
            // §Item0 robust recovery: fan the stuck FRONTIER bodies out to
            // EVERY connected peer, not just one round-robin pick via the
            // waiting queue. Under a fork the body can exist on ONLY one peer
            // (the node that raced ahead under spam and mined it); a
            // single-peer request keeps missing that holder and the frontier
            // wedges (observed live: 4-node subset frozen, the missing body
            // present only on the forked peer). Clear both in-flight sets
            // before each peer send so `with_inflight` / the net-inflight gate
            // don't strip the hash after the first request. The stuck set is
            // the frontier (tiny), so fanning out to all peers is cheap; the
            // last send leaves the hashes in-flight, so the `.difference()`
            // drain below still won't double-request them.
            // Free the window of leaked entries first; the frontier requests
            // below do not depend on it, the drain after them does.
            let cleared =
                self.request_manager.reconcile_inflight_block_orphans();
            if cleared > 0 {
                warn!(
                    "request_block_bodies: reconciled {} orphaned in-flight \
                     block request(s) behind {} stuck frontier block(s)",
                    cleared,
                    stuck.len()
                );
            }
            let all_peers: Vec<NodeId> =
                self.syn.peers.read().keys().cloned().collect();
            for chunk in stuck.chunks(MAX_BLOCKS_TO_SEND as usize) {
                if all_peers.is_empty() {
                    self.request_blocks_without_check(io, None, chunk.to_vec());
                } else {
                    for peer in &all_peers {
                        self.request_manager
                            .remove_net_inflight_blocks(chunk.iter());
                        self.request_manager
                            .remove_inflight_blocks(chunk.iter());
                        // Outside the net in-flight window: a full window
                        // turned every one of these into a waiting request
                        // with no peer, so the frontier was never asked for.
                        self.request_manager.request_frontier_blocks(
                            io,
                            *peer,
                            chunk.to_vec(),
                            self.request_block_need_public(),
                            self.preferred_peer_node_type_for_get_block(),
                        );
                    }
                }
            }
        }

        let max_inflight = if self.should_backpressure_block_requests() {
            BLOCK_SYNC_MAX_INFLIGHT_BACKPRESSURE
        } else {
            BLOCK_SYNC_MAX_INFLIGHT
        };
        // If the in-flight window is already full while bodies still need
        // fetching, orphaned in-flight keys (leaked in without `on_removed`,
        // never timed out) may be permanently starving the drain — the classic
        // archive body-fetch wedge (node idle, `missing_bodies` frozen while
        // peers hold the bodies, 0 outgoing GetBlocks). Reconcile them away so
        // the drain resumes. Only removes hashes with no live request behind
        // them, so genuinely in-flight requests are untouched.
        if self.request_manager.in_flight_blocks().len() >= max_inflight {
            let cleared =
                self.request_manager.reconcile_inflight_block_orphans();
            if cleared > 0 {
                warn!(
                    "request_block_bodies: reconciled {} orphaned in-flight \
                     block request(s) that were starving the body drain",
                    cleared
                );
            }
        }
        let mut in_flight_blocks = self.request_manager.in_flight_blocks();
        let mut to_request_blocks: Vec<_> = self
            .graph
            .inner
            .read()
            .block_to_fill_set
            .difference(&in_flight_blocks)
            .copied()
            .collect();
        // The window-full check above misses the tail of a body fill: when
        // the last few hashes are all orphaned in flight (their peers were
        // disconnected on request timeouts without `on_removed`), the window
        // is nearly empty, nothing is left to request, and the stuck-frontier
        // rescue is off while the graph is locked for catch-up. m6 sat in
        // CatchUpFillBlockBody with missing_bodies = 10 and 0 requests for
        // 30+ min (2026-10-17). Reconcile here too.
        if to_request_blocks.is_empty()
            && !self.graph.inner.read().block_to_fill_set.is_empty()
        {
            // Name the last few missing bodies (once a minute) so a fill that
            // never completes can be traced to the blocks no peer serves.
            {
                use std::sync::atomic::{AtomicU64, Ordering};
                static LAST_TAIL_LOG: AtomicU64 = AtomicU64::new(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let last = LAST_TAIL_LOG.load(Ordering::Relaxed);
                let fill = &self.graph.inner.read().block_to_fill_set;
                if fill.len() <= 10
                    && now >= last + 60
                    && LAST_TAIL_LOG
                        .compare_exchange(
                            last,
                            now,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    warn!(
                        "request_block_bodies: last missing bodies still \
                         unfilled: {:?}",
                        fill
                    );
                }
            }
            let cleared =
                self.request_manager.reconcile_inflight_block_orphans();
            if cleared > 0 {
                warn!(
                    "request_block_bodies: reconciled {} orphaned in-flight \
                     block request(s) holding the last missing bodies",
                    cleared
                );
                in_flight_blocks = self.request_manager.in_flight_blocks();
                to_request_blocks = self
                    .graph
                    .inner
                    .read()
                    .block_to_fill_set
                    .difference(&in_flight_blocks)
                    .copied()
                    .collect();
            }
        }
        // Bodies already on disk are inserted from the local DB instead of
        // being requested. §5.19 queues every header that becomes
        // HEADER_GRAPH_READY without an in-memory body, so after a restart
        // an archive re-requested its whole history from peers (m2,
        // 2026-10-19: 1.6M "missing" bodies it already had, fetched at
        // ~26/s). Bounded per tick so one call never holds up the IO worker.
        const LOCAL_BODY_LOOKUPS_PER_TICK: usize = 4096;
        // Before the local DB lookup as well: a body read back from the DB
        // has no witness either.
        self.graph.retain_witness_due(&mut to_request_blocks);
        let mut local_hits = HashSet::new();
        // Headers of blocks still waiting for a body. Taken from the graph:
        // `block_from_db` would decode the header again and recompute its
        // RandomX hash, and with the fill set in random height order every
        // lookup built a new light RandomX context (m2: ~3 bodies/s, IO
        // workers stalled on the seed cache).
        let mut pending = Vec::new();
        {
            // Scan under the read lock (body responses and header inserts
            // keep going); take the write lock only to drop filled entries.
            let inner = self.graph.inner.read();
            for hash in to_request_blocks.iter() {
                match inner.hash_to_arena_indices.get(hash).copied() {
                    Some(i) if !inner.arena[i].block_ready => {
                        let header = &inner.arena[i].block_header;
                        pending.push((header.height(), *hash, header.clone()));
                    }
                    // Body already present, or the block left the graph:
                    // nothing to fill.
                    _ => {
                        local_hits.insert(*hash);
                    }
                }
            }
        }
        if !local_hits.is_empty() {
            let inner = &mut *self.graph.inner.write();
            for hash in &local_hits {
                inner.block_to_fill_set.remove(hash);
            }
        }
        // Lowest heights first. The fill set is a HashSet, so the drain used
        // to fetch bodies in random height order: the graph-ready frontier
        // (and with it consensus and execution) only advanced once nearly
        // all of a catch-up's bodies had arrived. In height order a body is
        // usable as soon as it lands, so fetching pipelines with execution.
        let wanted = cmp::max(LOCAL_BODY_LOOKUPS_PER_TICK, max_inflight);
        if pending.len() > wanted {
            pending.select_nth_unstable_by_key(wanted, |p| p.0);
            pending.truncate(wanted);
        }
        pending.sort_unstable_by_key(|p| p.0);
        to_request_blocks = pending.iter().map(|p| p.1).collect();
        // Local DB lookups run at most every 500 ms (the body tick): this is
        // also called on every body response, and on a fresh node every
        // lookup misses.
        let scan_db = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST_DB_SCAN_MS: AtomicU64 = AtomicU64::new(0);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let last = LAST_DB_SCAN_MS.load(Ordering::Relaxed);
            now_ms >= last + 450
                && LAST_DB_SCAN_MS
                    .compare_exchange(
                        last,
                        now_ms,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
        };
        let db_candidates: Vec<_> = if scan_db {
            pending
                .into_iter()
                .take(LOCAL_BODY_LOOKUPS_PER_TICK)
                .map(|p| p.2)
                .collect()
        } else {
            Vec::new()
        };
        for header in db_candidates {
            let hash = header.hash();
            if let Some((transactions, shielded)) =
                self.graph.data_man.db_manager.block_body_from_db(&hash)
            {
                // Not `recover_from_db`: that skips caching the body, and
                // graph-status propagation would then reload the whole block
                // from the DB (recomputing the header's RandomX hash).
                // With its shielded section, as `block_from_db` rebuilds it
                // (re-read from the DB, so its proofs are not checked again).
                let witness = if shielded.is_empty() {
                    Vec::new()
                } else {
                    self.graph
                        .data_man
                        .db_manager
                        .block_witness_from_db(header.height(), &hash)
                        .unwrap_or_default()
                };
                self.graph.insert_block(
                    Block::new((*header).clone(), transactions)
                        .with_shielded(shielded)
                        .with_witness(witness),
                    true,  /* need_to_verify */
                    false, /* persistent: already on disk */
                    false, /* recover_from_db */
                );
                local_hits.insert(hash);
            }
        }
        if !local_hits.is_empty() {
            debug!(
                "request_block_bodies: filled {} bodies from the local DB",
                local_hits.len()
            );
            to_request_blocks.retain(|h| !local_hits.contains(h));
        }
        let n_blocks_to_request = min(
            max_inflight.saturating_sub(in_flight_blocks.len()),
            to_request_blocks.len(),
        );
        if n_blocks_to_request == 0 {
            return;
        }

        // §B3 (Phase-1 throughput): partition the body-fetch batch across ALL
        // connected peers and send DIRECTLY (`Some(peer)`) instead of deferring
        // every batch to the waiting queue (>=1s delay + linear backoff) to be sent
        // to ONE random peer. During deep catch-up `block_to_fill_set` holds 100k+
        // hashes, so a single-random-peer drain fetches far slower than the tip
        // advances and a lagging node never catches up (observed live: m5/m6 stuck
        // ~200k epochs behind for 16h with zero progress). Round-robin across peers
        // parallelizes the pipe; a peer lacking a requested body silently omits it
        // and those hashes are simply re-requested next drain cycle (now bounded by
        // the 5s, not 15s, timeout). `MAX_BLOCKS_TO_SEND` batch size lets each peer
        // return all blocks in the batch.
        let body_peers: Vec<NodeId> =
            self.syn.peers.read().keys().cloned().collect();
        // Rotate the first peer across calls. With one chunk left (the tail
        // of a fill) `i` is always 0, so every retry went to the same peer;
        // when that peer had pruned the body (a mining node), the archive
        // that has it was never asked (m6 stuck on 3 bodies for hours,
        // 2026-10-19).
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        static BODY_PEER_ROTATION: AtomicUsize = AtomicUsize::new(0);
        let rotation = BODY_PEER_ROTATION.fetch_add(1, AtomicOrdering::Relaxed);
        // Route deep-history bodies to archive peers. Full nodes keep bodies
        // only from about their era checkpoint up, so a body more than
        // DEEP_HISTORY_ERAS eras below a full peer's tip is one it no longer
        // has; asking it costs a round trip and a retry. With one archive
        // among four peers, a from-genesis archive fetched ~50 bodies/s and
        // its header sync sat behind the fill debt (m2, 2026-10-22). Recent
        // bodies still go to every peer (the §3b wedge between two archives
        // that only asked each other), and with no archive peer every body
        // goes to every peer as before.
        let deep_below = self.deep_history_floor();
        let archive_peers: Vec<NodeId> = self
            .syn
            .peers
            .read()
            .iter()
            .filter(|(_, p)| p.read().node_type == NodeType::Archive)
            .map(|(id, _)| *id)
            .collect();
        let (deep, recent): (Vec<H256>, Vec<H256>) = {
            let inner = self.graph.inner.read();
            to_request_blocks[0..n_blocks_to_request].iter().partition(|h| {
                !archive_peers.is_empty()
                    && inner
                        .hash_to_arena_indices
                        .get(*h)
                        .map(|i| inner.arena[*i].block_header.height() < deep_below)
                        .unwrap_or(false)
            })
        };
        for (blocks, peers) in [(deep, &archive_peers), (recent, &body_peers)] {
            for (i, block_chunk) in
                blocks.chunks(MAX_BLOCKS_TO_SEND as usize).enumerate()
            {
                let peer = if peers.is_empty() {
                    None
                } else {
                    Some(peers[(rotation + i) % peers.len()])
                };
                self.request_blocks_without_check(
                    io,
                    peer,
                    block_chunk.to_vec(),
                );
            }
        }
    }

    /// Rate-limited (10 s) trace of why `request_epochs` stopped. Diagnoses
    /// the restart-from-DB catch-up wedge (m1, 2026-10-10: stuck at its old
    /// tip with peers ~17k epochs ahead, never sending epoch requests).
    fn log_request_epochs_exit(&self, reason: &str, detail: String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10
            && LAST
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            info!("request_epochs exit: {} {}", reason, detail);
        }
    }

    pub fn request_epochs(&self, io: &dyn NetworkContext) {
        // Download↔execution backpressure. The consensus executor's epoch
        // queue is unbounded and each entry pins a reward-window of
        // Arc<Block>s; during catch-up a fast downloader (esp. the
        // full-fast profile) feeds it far faster than the single execution
        // thread drains it, ballooning memory to OOM. If execution is
        // already this far behind, stop pulling more of the chain into
        // memory and let it drain first. `0` disables the throttle.
        let exec_cap = self.protocol_config.max_pending_execution_epochs;
        if exec_cap != 0 {
            let backlog = self.graph.consensus.pending_execution_count();
            if backlog >= exec_cap {
                debug!(
                    "request_epochs throttled: execution backlog {} >= cap {}",
                    backlog, exec_cap
                );
                self.log_request_epochs_exit(
                    "exec_backlog",
                    format!("backlog={} cap={}", backlog, exec_cap),
                );
                return;
            }
        }

        // §B5: body-debt backpressure. Stop pulling more of the chain into the
        // arena once we already owe more bodies than the (§B3) drain can fill
        // before the arena would hit its hard cap and start dropping orphan
        // headers -- the trigger for the ~180k pivot fork. Let the fill set drain
        // first; discovery resumes automatically once it falls back below the
        // threshold.
        let fill_debt = self.graph.inner.read().block_to_fill_set.len();
        if fill_debt >= BODY_DEBT_EPOCH_THROTTLE {
            debug!(
                "request_epochs throttled: body-fill debt {} >= {} (arena-cap guard)",
                fill_debt, BODY_DEBT_EPOCH_THROTTLE
            );
            self.log_request_epochs_exit(
                "fill_debt",
                format!("fill_debt={}", fill_debt),
            );
            return;
        }

        // make sure only one thread can request new epochs at a time
        let mut latest_requested = self.latest_epoch_requested.lock();

        // We advance epoch discovery conservatively against the median normal
        // peer so a single outlier cannot drag catch-up arbitrarily far.
        // See https://github.com/s94130586/mazze-rust/issues/1466.
        let median_peer_epoch =
            self.syn.median_epoch_from_normal_peers().unwrap_or(0);
        let my_best_epoch = self.graph.consensus.best_epoch_number();
        let (
            mut latest_requested_epoch,
            latest_request_time,
            old_best_epoch,
            mut retry_count,
        ) = *latest_requested;
        // We have switched to the correct main chain, so we can reset epoch
        // sync.
        if old_best_epoch != my_best_epoch {
            retry_count = 0;
        }

        // It's possible that there is a malicious heavy subtree that is heavier
        // than the main chain within the next EPOCH_SYNC_MAX_GAP_START epochs.
        // In this case, if we do not try to download more epochs, our
        // best_epoch will the tip of the malicious subtree and will remain
        // unchanged, meaning the syncing process will be blocked forever.
        // Increase the syncing gap if our main chain remain unchanged.
        let mut sync_max_gap = EPOCH_SYNC_MAX_GAP_START
            + EPOCH_SYNC_MAX_GAP_INCREASE * retry_count;
        // Seed horizon: a header at height h can only be verified once the
        // RandomX seed of its epoch -- the main-chain block at
        // (h / L - 1) * L, persisted by consensus EPOCH_SET_PERSISTENCE_DELAY
        // epochs behind its best -- is known. Headers fetched beyond that are
        // only deferred and fetched again later, and a window spanning many
        // seeds makes the RandomX cache juggle their contexts. So keep the
        // first-try window within the current and the next RandomX epoch;
        // the retry widening (a stuck best epoch) still applies on top.
        if retry_count == 0 {
            let l = mazze_parameters::pow::randomx_epoch_length();
            let ordered = my_best_epoch.saturating_sub(
                mazze_parameters::consensus::EPOCH_SET_PERSISTENCE_DELAY,
            );
            let horizon = (ordered / l + 2) * l;
            sync_max_gap = cmp::min(
                sync_max_gap,
                cmp::max(horizon.saturating_sub(my_best_epoch), EPOCH_SYNC_BATCH_SIZE),
            );
        }
        // If the gap is too large, it means that the next epoch of
        // `my_best_epoch` is missing, either because received
        // epoch_set is wrong or we have too many epochs with
        // blocks not received.
        if latest_requested_epoch >= my_best_epoch + sync_max_gap {
            if latest_request_time.elapsed()
                < Duration::from_secs(EPOCH_SYNC_RESTART_TIMEOUT_S)
            {
                self.log_request_epochs_exit(
                    "max_gap_wait",
                    format!(
                        "latest_requested={} my_best={} gap={} since_last={:?} retry={}",
                        latest_requested_epoch, my_best_epoch, sync_max_gap,
                        latest_request_time.elapsed(), retry_count
                    ),
                );
                return;
            } else {
                // Restart from `my_best_epoch` to fix possible problems.
                latest_requested_epoch = my_best_epoch;
                if retry_count < EPOCH_SYNC_MAX_RETRY_COUNT {
                    retry_count += 1;
                }
            }
        }

        if self.request_manager.num_epochs_in_flight()
            >= EPOCH_SYNC_MAX_INFLIGHT
        {
            let cleared =
                self.request_manager.reconcile_inflight_epoch_orphans();
            if cleared > 0 {
                warn!(
                    "request_epochs: reconciled {} orphaned in-flight epoch \
                     request(s) holding the epoch window",
                    cleared
                );
                // Freed epochs below `latest_requested_epoch` are requested
                // again from `my_best_epoch` up.
                latest_requested_epoch =
                    min(latest_requested_epoch, my_best_epoch);
            }
        }
        while self.request_manager.num_epochs_in_flight()
            < EPOCH_SYNC_MAX_INFLIGHT
            && latest_requested_epoch < my_best_epoch + sync_max_gap
            && (latest_requested_epoch < median_peer_epoch
                || median_peer_epoch == 0)
        {
            let from = cmp::max(my_best_epoch, latest_requested_epoch) + 1;
            // Check epochs from db
            if let Some(epoch_hashes) =
                self.graph.data_man.all_epoch_set_hashes_from_db(from)
            {
                debug!("Recovered epoch {} from db", from);
                if self.need_requesting_blocks() {
                    self.request_blocks(io, None, epoch_hashes);
                } else {
                    self.request_block_headers(
                        io,
                        None,
                        epoch_hashes,
                        true, /* ignore_db */
                    );
                }
                latest_requested_epoch = from;
                continue;
            } else if median_peer_epoch == 0 {
                // We have recovered all epochs from db, and there is no peer to
                // request new epochs, so we should enter `Latest` phase
                break;
            }

            // Epoch hashes are not in db, so should be requested from another
            // peer
            // Deep-history epochs go to archive peers when there are any:
            // full nodes answer them with an empty list, and m2 then never
            // got those epochs and stalled with a full request window
            // (2026-10-22).
            let mut filter = PeerFilter::new(msgid::GET_BLOCK_HASHES_BY_EPOCH)
                .with_min_best_epoch(from);
            if from < self.deep_history_floor() {
                filter = filter.with_preferred_node_type(NodeType::Archive);
            }
            let peer = filter.select(&self.syn);

            // no peer has the epoch we need; try later
            if peer.is_none() {
                self.log_request_epochs_exit(
                    "no_peer",
                    format!("from={} median={}", from, median_peer_epoch),
                );
                break;
            }

            let until = {
                let max_to_send = EPOCH_SYNC_MAX_INFLIGHT.saturating_sub(
                    self.request_manager.num_epochs_in_flight(),
                );
                let maybe_peer_info = self.syn.get_peer_info(&peer.unwrap());
                if maybe_peer_info.is_err() {
                    // The peer is disconnected after we chose it.
                    // `latest_requested` is not updated, so we just continue to
                    // try another peer.
                    continue;
                }

                let best_of_this_peer =
                    maybe_peer_info.unwrap().read().best_epoch;

                let until = from + cmp::min(EPOCH_SYNC_BATCH_SIZE, max_to_send);
                cmp::min(until, best_of_this_peer + 1)
            };

            let epochs = (from..until).collect::<Vec<u64>>();

            debug!(
                "requesting epochs [{}..{}]/{:?} from peer {:?}",
                from,
                until - 1,
                median_peer_epoch,
                peer
            );

            self.request_manager
                .request_epoch_hashes(io, peer, epochs, None);
            latest_requested_epoch = until - 1;
        }
        self.log_request_epochs_exit(
            "loop_done",
            format!(
                "latest_requested={} my_best={} median={} gap={} inflight={} retry={}",
                latest_requested_epoch,
                my_best_epoch,
                median_peer_epoch,
                sync_max_gap,
                self.request_manager.num_epochs_in_flight(),
                retry_count
            ),
        );
        *latest_requested = (
            latest_requested_epoch,
            Instant::now(),
            my_best_epoch,
            retry_count,
        );
    }

    /// Fast-sync helper. Bypasses the `request_epochs` discovery loop
    /// (which advances against `my_best_epoch` and is unsuited to
    /// pre-anchor prefix prefetch) and asks one peer directly for the
    /// hashes at a given set of epoch numbers. Used only by the
    /// trusted-checkpoint fast-sync path in
    /// `CatchUpCheckpointPhase::prefetch_chain_prefix`.
    pub fn request_epoch_hashes_for_prefetch(
        &self, io: &dyn NetworkContext, epochs: Vec<u64>,
    ) {
        if epochs.is_empty() {
            return;
        }
        self.request_manager
            .request_epoch_hashes(io, None, epochs, None);
    }

    pub fn request_block_headers(
        &self, io: &dyn NetworkContext, peer: Option<NodeId>,
        mut header_hashes: Vec<H256>, ignore_db: bool,
    ) {
        let mut recovered_headers = Vec::new();
        if !ignore_db {
            header_hashes.retain(|hash| {
                !self.try_request_header_from_db(hash, &mut recovered_headers)
            });
        }
        if !recovered_headers.is_empty() {
            let ctx = Context {
                node_id: io.self_node_id(),
                io,
                manager: self,
            };
            if let Err(err) = GetBlockHeadersResponse::handle_local_headers(
                &ctx,
                recovered_headers,
            ) {
                warn!(
                    "Failed to process block headers recovered from db: {:?}",
                    err
                );
            }
        }
        // Headers may have been inserted into sync graph before as dependent
        // blocks
        header_hashes.retain(|h| !self.graph.contains_block_header(h));
        self.request_manager.request_block_headers(
            io,
            peer,
            header_hashes,
            None,
        );
    }

    /// Try to get the block header from db. Return `true` if the block header
    /// exists in db or is inserted before. Handle the block header if its
    /// seq_num is less than that of the current era genesis.
    fn try_request_header_from_db(
        &self, hash: &H256, recovered_headers: &mut Vec<BlockHeader>,
    ) -> bool {
        if self.graph.contains_block_header(hash) {
            return true;
        }

        let local_info = self.graph.data_man.local_block_info_by_hash(hash);
        if let Some(info) = local_info {
            if info.get_status() == BlockStatus::Invalid {
                // this block was invalid before
                return true;
            }
            if info.get_seq_num()
                < self.graph.consensus.current_era_genesis_seq_num()
            {
                debug!("Ignore header in old era hash={:?}, seq={}, cur_era_seq={}", hash, info.get_seq_num(), self.graph.consensus.current_era_genesis_seq_num());
                // The block is ordered before current era genesis, so we do
                // not need to process it
                return true;
            }

            if info.get_instance_id() == self.graph.data_man.get_instance_id() {
                // This block header has already entered consensus
                // graph in this run.
                return true;
            }
        }

        if let Some(header) = self.graph.data_man.block_header_by_hash(hash) {
            if local_info.is_some() {
                debug!("Recovered header {:?} from db", hash);
            } else {
                debug!(
                    "Recovered header {:?} from db without local block info; it will be re-verified before reuse",
                    hash
                );
            }
            recovered_headers.push((*header).clone());
            return true;
        } else {
            return false;
        }
    }

    fn on_blocks_inner(
        &self, io: &dyn NetworkContext, task: RecoverPublicTask,
    ) -> Result<(), Error> {
        let mut need_to_relay = Vec::new();
        let mut received_blocks = HashSet::new();
        let mut dependent_hashes = HashSet::new();
        for mut block in task.blocks {
            let hash = block.hash();
            if self.graph.contains_block(&hash) {
                // A block might be loaded from db and sent to the local queue
                // multiple times, but we should only process it and request its
                // dependence once.
                received_blocks.insert(hash);
                continue;
            }
            if !task.requested.contains(&hash) {
                warn!("Response has not requested block {:?}", hash);
                continue;
            }
            if let Err(e) = self.graph.data_man.recover_block(&mut block) {
                warn!("Recover block {:?} with error {:?}", hash, e);
                continue;
            }

            match self.graph.block_header_by_hash(&hash) {
                Some(header) => block.block_header = header,
                None => {
                    // Blocks may be synced directly without inserting headers
                    // before. We can only enter this case if we are catching
                    // up. We do not need to relay headers
                    // during catch-up.
                    let (insert_result, _) = self.graph.insert_block_header(
                        &mut block.block_header,
                        true,  // need_to_verify
                        false, // bench_mode
                        false, // insert_into_consensus
                        true,  // persistent
                    );
                    if !insert_result.should_process_body() {
                        // If the header is invalid or the block has been
                        // processed in consensus, we do not need to request the
                        // block, so just mark it
                        // received.
                        received_blocks.insert(hash);
                        continue;
                    }

                    // Request missing dependent blocks. This is needed because
                    // they may not be in any epoch_set because of out of stable
                    // era, so they will not be retrieved by
                    // request_epochs.
                    let parent = block.block_header.parent_hash();
                    if !self.graph.contains_block(parent) {
                        dependent_hashes.insert(*parent);
                    }
                    for referee in block.block_header.referee_hashes() {
                        if !self.graph.contains_block(referee) {
                            dependent_hashes.insert(*referee);
                        }
                    }
                }
            }
            let insert_result = self.graph.insert_block(
                block, true,  /* need_to_verify */
                true,  /* persistent */
                false, /* recover_from_db */
            );
            if self.graph.take_shielded_offence(&hash) {
                io.disconnect_peer(
                    &task.failed_peer,
                    Some(UpdateNodeOperation::Failure),
                    "sent a block whose shielded proofs do not verify",
                );
            }
            if insert_result.is_valid() || insert_result.awaiting_witness() {
                // The requested block is correctly received, or it came
                // without its pruned proofs and waits (`witness_wait`)
                // rather than being asked for again at once.
                received_blocks.insert(hash);
            }
            if insert_result.should_relay() {
                need_to_relay.push(hash);
            }
        }
        let mut filter =
            PeerFilter::new(msgid::GET_BLOCKS).exclude(task.failed_peer);
        if let Some(preferred_note_type) =
            self.preferred_peer_node_type_for_get_block()
        {
            filter = filter.with_preferred_node_type(preferred_note_type);
        }
        let chosen_peer = filter.select(&self.syn);
        self.blocks_received(
            io,
            task.requested,
            received_blocks.clone(),
            !task.compact,
            chosen_peer.clone(),
            task.delay,
            self.preferred_peer_node_type_for_get_block(),
        );
        if self.graph.inner.read().locked_for_catchup {
            if self.request_manager.in_flight_blocks().len()
                < BLOCK_SYNC_MAX_INFLIGHT / 2
            {
                self.request_block_bodies(io);
            }
            Ok(())
        } else {
            // Keep the body pipe full in every phase (header catch-up drains
            // `block_to_fill_set` concurrently, §5.20): refill the in-flight
            // window as responses land instead of only on the 500 ms tick,
            // which capped body sync at one window per tick.
            if !self.graph.inner.read().block_to_fill_set.is_empty()
                && self.request_manager.in_flight_blocks().len()
                    < BLOCK_SYNC_MAX_INFLIGHT / 2
            {
                self.request_block_bodies(io);
            }
            let missing_dependencies = dependent_hashes
                .difference(&received_blocks)
                .map(Clone::clone)
                .collect();
            self.request_blocks(io, chosen_peer, missing_dependencies);
            self.relay_blocks(io, need_to_relay)
        }
    }

    fn on_blocks_inner_task(
        &self, io: &dyn NetworkContext,
    ) -> Result<(), Error> {
        let task = self.recover_public_queue.pop().unwrap();
        let received_blocks: Vec<H256> =
            task.blocks.iter().map(|block| block.hash()).collect();
        self.request_manager
            .remove_net_inflight_blocks(received_blocks.iter());
        self.request_manager
            .remove_net_inflight_blocks(task.requested.iter());
        self.on_blocks_inner(io, task)
    }

    /// Drains `block_headers_queue` on at most `MAX_HEADER_TASK_WORKERS` IO
    /// workers at a time: each batch already uses the whole PoW pool, and
    /// the IO workers are shared with body processing (RecoverPublic), which
    /// starved when every worker sat in header verification.
    fn on_block_headers_task(&self, io: &dyn NetworkContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const MAX_HEADER_TASK_WORKERS: usize = 2;
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        loop {
            if ACTIVE.fetch_add(1, Ordering::AcqRel) >= MAX_HEADER_TASK_WORKERS
            {
                // Enough drainers already; they will pick this task up.
                ACTIVE.fetch_sub(1, Ordering::AcqRel);
                return;
            }
            while let Some(task) = self.block_headers_queue.pop() {
                self.process_block_headers_task(io, task);
            }
            ACTIVE.fetch_sub(1, Ordering::AcqRel);
            // A task queued after our last pop, while the other drainer slots
            // were taken, would otherwise wait for the next dispatch.
            if self.block_headers_queue.is_empty() {
                return;
            }
        }
    }

    fn process_block_headers_task(
        &self, io: &dyn NetworkContext, task: BlockHeadersTask,
    ) {
        let peer = task.peer;
        let ctx = Context {
            node_id: peer,
            io,
            manager: self,
        };
        if let Err(e) = GetBlockHeadersResponse::handle_block_headers_task(
            &ctx,
            task.headers,
            task.requested,
            task.chosen_peer,
            task.delay,
        ) {
            self.handle_error(
                io,
                &peer,
                msgid::GET_BLOCK_HEADERS_RESPONSE,
                e,
            );
        }
    }

    fn on_local_message_task(&self, io: &dyn NetworkContext) {
        let task = self.local_message.pop().unwrap();
        self.on_message(io, &io.self_node_id(), task.message.as_slice());
    }

    /// Returns `true` if the mined block was inserted (and should be
    /// broadcast to peers), `false` if a guardrail dropped it.
    pub fn on_mined_block(&self, mut block: Block) -> bool {
        let hash = block.block_header.hash();

        // Mining guardrails — a miner must never fork the fleet or race the
        // executor. Dropping the block just re-mines the same tip once
        // conditions clear; the bounded wasted PoW is far cheaper than the
        // chain-wide halt these prevent.
        //
        // A) Not caught up: if this node is not in Normal phase it is behind
        //    the canonical tip. Mining now extends its own STALE branch (a
        //    fork) instead of syncing forward — the primary divergence driver
        //    in a multi-miner fleet (observed live: miners stuck in
        //    CatchUpSyncBlock kept mining at ~81k while the leader ran to
        //    ~129k, fragmenting the fleet). Drop until caught up (Normal).
        if self.catch_up_mode() {
            warn!(
                "Dropping mined block {:?} — node not in Normal phase \
                 (catching up); mining now would fork a stale branch.",
                hash
            );
            return false;
        }
        // B) Executor too far behind: even in Normal, mining extends the
        //    header chain independently of state execution, and the existing
        //    `max_pending_execution_epochs` throttle only gates DOWNLOADING
        //    from peers — not locally-mined blocks. Keyed on the REAL lag
        //    `best_epoch - best_executed_state_epoch` (NOT the pending-queue
        //    depth, which drains to ~0 when execution is *stuck* rather than
        //    slow — why the queue-based check never fired). Keeping the tip
        //    within the cap lets the stable checkpoint (which needs executed
        //    state) advance, so the sync-graph arena keeps getting GC'd
        //    instead of hitting its hard cap. Observed live: header tip
        //    163712 vs executed 44874 with a near-empty queue. Missing bodies
        //    are fed continuously by the 500ms body-sync timer (§5.20) +
        //    §5.26, so the pause lets execution catch up, not dig deeper.
        let exec_cap = self.protocol_config.max_pending_execution_epochs;
        if exec_cap != 0 {
            let best = self.graph.consensus.best_epoch_number();
            let executed =
                self.graph.consensus.best_executed_state_epoch_number();
            let lag = best.saturating_sub(executed) as usize;
            if lag >= exec_cap {
                warn!(
                    "Dropping mined block {:?} — execution lag {} (best {} - \
                     executed {}) >= cap {}; pausing mining until the executor \
                     catches up.",
                    hash, lag, best, executed, exec_cap
                );
                return false;
            }
        }
        // NOTE: a former guardrail C (added 9631e12, removed 848a5f6)
        // throttled mining when this node's tip ran far ahead of the MEDIAN
        // PEER epoch. It was removed: coupling local block production to
        // peer-reported STATE violates node independence and is a
        // liveness/DoS hazard — a wedged or malicious minority drags the
        // median down and can throttle honest miners to a HALT (observed
        // live: two body-wedged archive nodes pinned the median so far below
        // the leaders that guardrail C dropped 100k+ mined blocks and
        // stalled the whole fleet's production). The median-based check is
        // NOT reinstated for the same reason.
        //
        // C') Isolation guard (reinstated 2026-07-21, fleet incident report
        //     rec #3). This is DIFFERENT from the removed median-based C —
        //     it keys on whether we have ANYONE to gossip to, not on their
        //     reported state. A miner with zero peers CANNOT possibly
        //     participate in consensus: its blocks reach no one and it will
        //     drift onto a solo fork whose validity is judged by the network
        //     later (observed 2026-07-21: m6 kept mining while its peers
        //     were stuck in body-fetch stall, extended a solo chain 160k
        //     epochs deep). Zero-peer is a LOCAL condition on this node's
        //     own connectivity — cannot be manipulated by a slow/malicious
        //     minority because it doesn't consult ANY peer's state. Safe.
        //
        //     Threshold of "< 2" (not "== 0") because a single peer could
        //     itself be the one wedged half of the split we are about to
        //     cause; with two or more peers we are meaningfully connected
        //     to the pack.
        //     Dev mode is a single node by design: there is no network to
        //     fork from, so the guard does not apply.
        if !self.protocol_config.dev_mode {
            let peer_count = self.syn.peers.read().len();
            if peer_count < 2 {
                warn!(
                    "Dropping mined block {:?} — only {} handshaked peer(s); \
                     pausing mining until the mesh is healthy so this node \
                     does not solo-fork.",
                    hash, peer_count
                );
                return false;
            }
        }

        // NOTE: The former Guard D (arena-size mining backpressure) was REMOVED.
        // It paused mining once the sync-graph arena reached 3/4 of the hard cap,
        // waiting for old-era GC to drain the arena. But GC only drains below the
        // stable checkpoint, and the real defect was that the checkpoint could not
        // form at all (force-confirm trail = 3.65x era, see parameters/src/lib.rs).
        // With the arena unable to drain, Guard D paused mining forever and froze
        // the whole fleet (observed: all miners at arena=150k dropping every mined
        // block, chain halted at epoch 126131). The proper fix is the timer-chain
        // parameter change that keeps the arena bounded and forms checkpoints
        // promptly; with that in place this backpressure is unnecessary and its
        // failure mode (self-inflicted halt) is unacceptable.

        info!("Mined block {:?} header={:?}", hash, block.block_header);
        let parent_hash = *block.block_header.parent_hash();

        assert!(self.graph.contains_block_header(&parent_hash));
        if self.graph.contains_block_header(&hash) {
            warn!("Mined an duplicate block, the mining power is wasted!");
            return false;
        }
        self.graph.insert_block_header(
            &mut block.block_header,
            false,
            false,
            false,
            true,
        );
        // Do not need to look at the result since this new block will be
        // broadcast to peers.
        self.graph.insert_block(
            block, false, /* need_to_verify */
            true,  /* persistent */
            false, /* recover_from_db */
        );
        true
    }

    /// Broadcast a full block body (`NewBlock`) to peers. Used for locally
    /// MINED blocks: this node is the sole source of a freshly-mined block's
    /// body, so relaying only its hash (`NewBlockHashes`, see `relay_blocks`)
    /// risks the body being lost if this node shuts down before a peer lazily
    /// fetches it via `GetBlocks` — an uncle referenced by the consensus DAG
    /// would then wedge every node that needs it. Sending the body up front
    /// guarantees availability; the cost is bounded (only our own mined blocks,
    /// not relayed traffic).
    pub fn broadcast_new_block(
        &self, io: &dyn NetworkContext, block: &Block,
    ) {
        let msg: Box<dyn Message> = Box::new(NewBlock {
            block: block.clone(),
        });
        self.broadcast_message(io, &Default::default(), msg.as_ref())
            .unwrap_or_else(|e| {
                warn!("Error broadcasting NewBlock, err={:?}", e);
            });
    }

    fn broadcast_message(
        &self, io: &dyn NetworkContext, skip_id: &NodeId, msg: &dyn Message,
    ) -> Result<(), NetworkError> {
        let mut peer_ids: Vec<NodeId> = self
            .syn
            .peers
            .read()
            .keys()
            .filter(|&id| *id != *skip_id)
            .map(|x| *x)
            .collect();

        let throttle_ratio = THROTTLING_SERVICE.read().get_throttling_ratio();
        let num_total = peer_ids.len();
        let mut num_allowed = (num_total as f64 * throttle_ratio) as usize;
        if num_total > 0 && throttle_ratio > 0.0 && num_allowed == 0 {
            num_allowed = 1;
        }

        if num_total > num_allowed {
            debug!("apply throttling for broadcast_message, total: {}, allowed: {}", num_total, num_allowed);
            peer_ids.shuffle(&mut random::new());
            peer_ids.truncate(num_allowed);
        }

        // We only broadcast message which version matches the peer.
        // When there two version of the same message to broadcast,
        // and their valid versions are disjoint, each peer will receive
        // at most one of the message.
        let msg_version_introduced = msg.version_introduced();
        let mut msg_version_valid_till = msg.version_valid_till();
        if msg_version_valid_till == self.protocol_version {
            msg_version_valid_till = ProtocolVersion(std::u8::MAX);
        }
        for id in peer_ids {
            let peer_version = self.syn.get_peer_version(&id)?;
            if peer_version >= msg_version_introduced
                && peer_version <= msg_version_valid_till
            {
                msg.send(io, &id)?;
            }
        }

        Ok(())
    }

    fn produce_status_message_v3(&self) -> StatusV3 {
        let best_info = self.graph.consensus.best_info();
        let chain_id = ChainIdParamsDeprecated {
            chain_id: best_info.best_chain_id().in_native_space(),
        };
        let terminal_hashes = best_info.bounded_terminal_block_hashes.clone();

        StatusV3 {
            chain_id,
            node_type: self.node_type(),
            genesis_hash: self.graph.data_man.true_genesis.hash(),
            best_epoch: best_info.best_epoch_number,
            terminal_block_hashes: terminal_hashes,
            version: NodeVersionInfo::local(),
        }
    }

    fn produce_heartbeat_message(&self) -> Heartbeat {
        let best_info = self.graph.consensus.best_info();
        let terminal_hashes = best_info.bounded_terminal_block_hashes.clone();

        Heartbeat {
            best_epoch: best_info.best_epoch_number,
            terminal_block_hashes: terminal_hashes,
        }
    }

    fn send_status(
        &self, io: &dyn NetworkContext, peer: &NodeId,
        _peer_protocol_version: ProtocolVersion,
    ) -> Result<(), NetworkError> {
        // Single-version protocol — always send V3.
        let status_message = self.produce_status_message_v3();
        debug!("Sending status message to {}: {:?}", peer, status_message);
        status_message.send(io, peer)
    }

    fn broadcast_heartbeat(&self, io: &dyn NetworkContext) {
        let status_message = self.produce_status_message_v3();
        let heartbeat_message = self.produce_heartbeat_message();
        debug!("Broadcasting heartbeat message: {:?}", heartbeat_message);

        if self
            .broadcast_message(io, &Default::default(), &heartbeat_message)
            .is_err()
        {
            warn!("Error broadcasting heartbeat message");
        }
        if self
            .broadcast_message(io, &Default::default(), &status_message)
            .is_err()
        {
            warn!("Error broadcasting status message");
        }
    }

    pub fn relay_blocks(
        &self, io: &dyn NetworkContext, need_to_relay: Vec<H256>,
    ) -> Result<(), Error> {
        // DESIGN NOTE (G-MN-6 in docs/flow-audit.md):
        // We only broadcast `NewBlockHashes` (digests), never the full
        // `NewBlock` body. Peers fetch the body on demand via the
        // GetBlocks request flow. This is intentional bandwidth saving
        // at the cost of one extra round-trip latency for block
        // propagation. If propagation latency becomes a complaint at
        // higher block rates, revisit by adding an opt-in `NewBlock`
        // path for low-latency peers (e.g. peers in the same datacentre).
        if !need_to_relay.is_empty() && !self.catch_up_mode() {
            let new_block_hash_msg: Box<dyn Message> =
                Box::new(NewBlockHashes {
                    block_hashes: need_to_relay.clone(),
                });
            self.broadcast_message(
                io,
                &Default::default(),
                new_block_hash_msg.as_ref(),
            )
            .unwrap_or_else(|e| {
                warn!("Error broadcasting blocks, err={:?}", e);
            });

            self.light_provider
                .relay_hashes(need_to_relay)
                .unwrap_or_else(|e| {
                    warn!("Error relaying blocks to light provider: {:?}", e);
                });
        }

        Ok(())
    }

    fn select_peers_for_transactions(&self) -> Vec<NodeId> {
        let num_peers = self.syn.peers.read().len() as f64;
        let throttle_ratio = THROTTLING_SERVICE.read().get_throttling_ratio();

        // min(sqrt(x)/x, throttle_ratio)
        let chosen_size = (num_peers.powf(-0.5).min(throttle_ratio) * num_peers)
            .round() as usize;

        let num_peers = chosen_size
            .max(self.protocol_config.min_peers_tx_propagation)
            .min(self.protocol_config.max_peers_tx_propagation);

        PeerFilter::new(msgid::TRANSACTION_DIGESTS)
            .with_cap(DynamicCapability::NormalPhase(true))
            .select_n(num_peers, &self.syn)
    }

    fn propagate_transactions_to_peers(
        &self, io: &dyn NetworkContext, lucky_peers: Vec<NodeId>,
    ) {
        let _timer = MeterTimer::time_func(PROPAGATE_TX_TIMER.as_ref());
        if lucky_peers.is_empty() {
            return;
        }

        // 29 since the remaining bytes is 29.
        let mut nonces: Vec<(u64, u64)> = (0..lucky_peers.len())
            .map(|_| (rand::thread_rng().gen(), rand::thread_rng().gen()))
            .collect();

        let mut short_ids_part: Vec<Vec<u8>> = vec![vec![]; lucky_peers.len()];
        let mut tx_hashes_part: Vec<H256> = vec![];
        let (short_ids_transactions, tx_hashes_transactions) = {
            let mut transactions = self.get_to_propagate_trans();
            if transactions.is_empty() {
                return;
            }

            let mut total_tx_bytes = 0;
            let mut short_ids_transactions: Vec<Arc<SignedTransaction>> =
                Vec::new();
            let mut tx_hashes_transactions: Vec<Arc<SignedTransaction>> =
                Vec::new();

            let received_pool =
                self.request_manager.received_transactions.read();
            for (_, tx) in transactions.iter() {
                total_tx_bytes += tx.rlp_size();
                if total_tx_bytes >= MAX_TXS_BYTES_TO_PROPAGATE {
                    break;
                }
                if received_pool.group_overflow_from_tx_hash(&tx.hash()) {
                    tx_hashes_transactions.push(tx.clone());
                } else {
                    short_ids_transactions.push(tx.clone());
                }
            }

            if short_ids_transactions.len() + tx_hashes_transactions.len()
                != transactions.len()
            {
                for tx in short_ids_transactions.iter() {
                    transactions.remove(&tx.hash);
                }
                for tx in tx_hashes_transactions.iter() {
                    transactions.remove(&tx.hash);
                }
                self.set_to_propagate_trans(transactions);
            }

            (short_ids_transactions, tx_hashes_transactions)
        };
        debug!(
            "Send short ids:{}, Send tx hashes:{}",
            short_ids_transactions.len(),
            tx_hashes_transactions.len()
        );
        for tx in &short_ids_transactions {
            for i in 0..lucky_peers.len() {
                //consist of [one random position byte, and last three
                // bytes]
                TransactionDigests::append_short_id(
                    &mut short_ids_part[i],
                    nonces[i].0,
                    nonces[i].1,
                    &tx.hash(),
                );
            }
        }
        let mut sent_transactions = short_ids_transactions.clone();
        if !tx_hashes_transactions.is_empty() {
            TX_HASHES_PROPAGATE_METER.mark(tx_hashes_transactions.len());
            for tx in &tx_hashes_transactions {
                TransactionDigests::append_tx_hash(
                    &mut tx_hashes_part,
                    tx.hash(),
                );
            }
            sent_transactions.extend(tx_hashes_transactions.clone());
        }

        TX_PROPAGATE_METER.mark(sent_transactions.len());

        if sent_transactions.len() == 0 {
            return;
        }

        debug!(
            "Sent {} transaction ids to {} peers.",
            sent_transactions.len(),
            lucky_peers.len()
        );

        let window_index = self
            .request_manager
            .append_sent_transactions(sent_transactions);

        let mut resend_flag = false;
        for i in 0..lucky_peers.len() {
            let peer_id = lucky_peers[i];
            let (key1, key2) = nonces.pop().unwrap();
            let tx_msg = TransactionDigests::new(
                window_index,
                key1,
                key2,
                short_ids_part.pop().unwrap(),
                tx_hashes_part.clone(),
            );
            match tx_msg.send(io, &peer_id) {
                Ok(_) => {
                    TX_PROPAGATE_BROADCAST_OK.inc(1);
                    trace!(
                        "{:02} <- Transactions ({} entries)",
                        peer_id,
                        tx_msg.len()
                    );
                }
                Err(e) => {
                    TX_PROPAGATE_BROADCAST_FAILED.inc(1);
                    warn!(
                        "failed to propagate transaction ids to peer, id: {}, err: {}",
                        peer_id, e
                    );
                    resend_flag = true;
                }
            }
        }

        if resend_flag {
            let mut resend_transactions: HashMap<H256, Arc<SignedTransaction>> =
                HashMap::new();
            for tx in short_ids_transactions {
                resend_transactions.insert(tx.hash, tx.clone());
            }
            for tx in tx_hashes_transactions {
                resend_transactions.insert(tx.hash, tx.clone());
            }
            self.set_to_propagate_trans(resend_transactions);
        }
    }

    pub fn check_future_blocks(&self, io: &dyn NetworkContext) {
        let now_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut missed_body_block_hashes = HashMap::new();
        let mut need_to_relay = HashSet::new();
        let headers = self.graph.future_blocks.get_before(now_timestamp);

        if headers.is_empty() {
            return;
        }

        for (mut header, peer) in headers {
            let hash = header.hash();
            let (insert_result, to_relay) = self.graph.insert_block_header(
                &mut header,
                true,
                false,
                self.insert_header_to_consensus(),
                true,
            );
            if insert_result.is_new_valid() {
                need_to_relay.extend(to_relay);

                // check block body
                if !self.graph.contains_block(&hash) {
                    // There are no duplicate headers in `future_blocks`, so
                    // using Vec for each peer is enough.
                    missed_body_block_hashes
                        .entry(peer)
                        .or_insert(Vec::new())
                        .push(hash);
                }
            }
        }

        for (peer, missing_hashes) in missed_body_block_hashes {
            // request missing blocks from the peer where we receive their
            // headers.
            self.request_missing_blocks(io, Some(peer), missing_hashes);
        }

        // relay if necessary
        self.relay_blocks(io, need_to_relay.into_iter().collect())
            .ok();
    }

    /// If we are in `SyncHeaders` or `CatchUpCheckpoint` phase, we should
    /// insert graph-ready block headers to sync graph directly.
    /// For `CatchUpCheckpoint`, this is needed to move the target checkpoint,
    /// and avoid being blocked on a stale checkpoint that no peers can serve.
    pub fn insert_header_to_consensus(&self) -> bool {
        let current_phase = self.phase_manager.get_current_phase();
        matches!(
            current_phase.phase_type(),
            SyncPhaseType::CatchUpSyncBlockHeader
                | SyncPhaseType::CatchUpCheckpoint
        )
    }

    pub fn propagate_new_transactions(&self, io: &dyn NetworkContext) {
        if self.syn.peers.read().is_empty() || self.catch_up_mode() {
            if self.protocol_config.dev_mode {
                // In single-node dev mode, just clear to_propagate_trans.
                self.get_to_propagate_trans();
            }
            return;
        }

        let peers = self.select_peers_for_transactions();
        self.propagate_transactions_to_peers(io, peers);
    }

    pub fn remove_expired_flying_request(&self, io: &dyn NetworkContext) {
        self.request_manager.resend_timeout_requests(io);
        let cancelled_requests = self.request_manager.resend_waiting_requests(
            io,
            !self.catch_up_mode(),
            // Layer-5 fix: do NOT bias re-batched GetBlocks toward Archive
            // peers. `RequestBatcher::insert` discards the per-request
            // preferred_node_type and `get_batched_requests` re-stamps it from
            // this flag, so leaving it true would reinstate the archive
            // confinement that `preferred_peer_node_type_for_get_block` now
            // avoids. Treat all peers equally for body fetch. See §3b in
            // docs/internal/archive-bodyfetch-investigation.md.
            false,
        );
        self.handle_cancelled_requests(cancelled_requests);
    }

    /// Remove the blocks in `cancelled_requests` and their future set from sync
    /// graph, so if they are needed in the future, they will be requested
    /// again.
    fn handle_cancelled_requests(
        &self, cancelled_requests: Vec<Box<dyn Request>>,
    ) {
        let mut to_remove_blocks = HashSet::new();
        for request in cancelled_requests {
            // We do not need to handle `GetBlockHeaders` because if a header is
            // not received, the block will not exist in our sync
            // graph.
            if let Some(block_hashes) = try_get_block_hashes(&request) {
                for hash in block_hashes {
                    to_remove_blocks.insert(*hash);
                }
            }
        }
        self.graph.remove_blocks_and_future(&to_remove_blocks);
    }

    pub fn send_heartbeat(&self, io: &dyn NetworkContext) {
        self.broadcast_heartbeat(io);
    }

    fn gc(&self) {
        self.graph.data_man.cache_gc();
        self.graph
            .data_man
            .database_gc(self.graph.consensus.best_epoch_number())
    }

    fn log_statistics(&self) {
        self.graph.log_statistics();
    }

    fn update_total_weight_delta_heartbeat(&self) {
        self.graph.update_total_weight_delta_heartbeat();
    }

    pub fn update_sync_phase(&self, io: &dyn NetworkContext) {
        match self.phase_manager_lock.try_lock() {
            Some(_pm_lock) => {
                self.phase_manager.try_initialize(io, self);
                loop {
                    let current_phase = self.phase_manager.get_current_phase();
                    debug!("Current phase: {:?}", current_phase.phase_type());
                    let next_phase_type = current_phase.next(io, self);
                    debug!("Next phase: {:?}", next_phase_type);
                    if current_phase.phase_type() != next_phase_type {
                        info!("Transitioning to phase: {:?}", next_phase_type);
                        self.phase_manager.change_phase_to(
                            next_phase_type,
                            io,
                            self,
                        );
                    } else {
                        break;
                    }
                }
            }
            None => {
                debug!("update_sync_phase: phase_manager locked by another IO Worker");
                return;
            }
        }

        let catch_up_mode = self.catch_up_mode();
        // Propagate catch_up_mode to verification config so verify_pow can be relaxed in catch-up
        self.graph
            .verification_config
            .set_catch_up_mode(catch_up_mode);
        let mut need_notify = Vec::new();
        for (peer, state) in self.syn.peers.read().iter() {
            let mut state = state.write();
            if !state
                .notified_capabilities
                .contains(DynamicCapability::NormalPhase(!catch_up_mode))
            {
                state.received_transaction_count = 0;
                state
                    .notified_capabilities
                    .insert(DynamicCapability::NormalPhase(!catch_up_mode));
                need_notify.push(*peer);
            }
        }
        // Once every 30 s, or when catch-up mode flips: this runs every
        // second and was a third of a node's log (testnet, 2026-11-09).
        {
            use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
            static LAST: AtomicU64 = AtomicU64::new(0);
            static LAST_MODE: AtomicBool = AtomicBool::new(false);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let flipped =
                LAST_MODE.swap(catch_up_mode, Ordering::Relaxed) != catch_up_mode;
            if flipped || now >= LAST.load(Ordering::Relaxed) + 30 {
                LAST.store(now, Ordering::Relaxed);
                let (queued_bytes, queued_tasks) =
                    self.recover_public_queue.usage();
                info!(
                    "Catch-up mode: {}, latest epoch: {} missing_bodies: {} \
                     body_queue: {} MB in {} task(s)",
                    catch_up_mode,
                    self.graph.consensus.best_epoch_number(),
                    self.graph.inner.read().block_to_fill_set.len(),
                    queued_bytes / (1024 * 1024),
                    queued_tasks
                );
            }
        }

        DynamicCapability::NormalPhase(!catch_up_mode)
            .broadcast_with_peers(io, need_notify);
    }

    pub fn request_missing_blocks(
        &self, io: &dyn NetworkContext, peer_id: Option<NodeId>,
        hashes: Vec<H256>,
    ) {
        let catch_up_mode = self.catch_up_mode();
        if catch_up_mode {
            self.request_blocks(io, peer_id, hashes);
        } else {
            self.request_manager
                .request_compact_blocks(io, peer_id, hashes, None);
        }
    }

    pub fn request_blocks(
        &self, io: &dyn NetworkContext, peer_id: Option<NodeId>,
        mut hashes: Vec<H256>,
    ) {
        hashes.retain(|hash| !self.already_processed(hash));
        self.request_blocks_without_check(io, peer_id, hashes)
    }

    pub fn request_blocks_without_check(
        &self, io: &dyn NetworkContext, peer_id: Option<NodeId>,
        hashes: Vec<H256>,
    ) {
        let preferred_node_type = self.preferred_peer_node_type_for_get_block();
        self.request_manager.request_blocks(
            io,
            peer_id,
            hashes,
            self.request_block_need_public(),
            None,
            preferred_node_type,
        );
    }

    /// Try to get the block from db. Return `true` if the block exists in db or
    /// is inserted before. Handle the block if its seq_num is less
    /// than that of the current era genesis.
    fn already_processed(&self, hash: &H256) -> bool {
        if self.graph.contains_block(hash) {
            return true;
        }

        if let Some(info) = self.graph.data_man.local_block_info_by_hash(hash) {
            if info.get_status() == BlockStatus::Invalid {
                // this block is invalid before
                return true;
            }
            if info.get_seq_num()
                < self.graph.consensus.current_era_genesis_seq_num()
            {
                debug!(
                    "Ignore block in old era hash={:?}, seq={}, cur_era_seq={}",
                    hash,
                    info.get_seq_num(),
                    self.graph.consensus.current_era_genesis_seq_num()
                );
                // The block is ordered before current era genesis, so we do
                // not need to process it
                return true;
            }

            if info.get_instance_id() == self.graph.data_man.get_instance_id() {
                // This block has already entered consensus graph
                // in this run.
                return true;
            }
        }
        return false;
    }

    pub fn blocks_received(
        &self, io: &dyn NetworkContext, requested_hashes: HashSet<H256>,
        returned_blocks: HashSet<H256>, ask_full_block: bool,
        peer: Option<NodeId>, delay: Option<Duration>,
        preferred_node_type_for_block_request: Option<NodeType>,
    ) {
        self.request_manager.blocks_received(
            io,
            requested_hashes,
            returned_blocks,
            ask_full_block,
            peer,
            self.request_block_need_public(),
            delay,
            preferred_node_type_for_block_request,
        )
    }

    fn request_block_need_public(&self) -> bool {
        self.catch_up_mode() && self.protocol_config.request_block_with_public
    }

    pub fn expire_block_gc(
        &self, _io: &dyn NetworkContext, timeout: u64,
    ) -> Result<(), Error> {
        if self.in_recover_from_db_phase() {
            // In recover_from_db phase, this will be done at the end of
            // recovery.
            return Ok(());
        }
        self.graph.remove_expire_blocks(timeout);
        Ok(())
    }

    pub fn is_block_queue_full(&self) -> bool {
        self.recover_public_queue.is_full()
    }
}

impl NetworkProtocolHandler for SynchronizationProtocolHandler {
    fn minimum_supported_version(&self) -> ProtocolVersion {
        let my_version = self.protocol_version.0;
        if my_version > SYNCHRONIZATION_PROTOCOL_OLD_VERSIONS_TO_SUPPORT {
            ProtocolVersion(
                my_version - SYNCHRONIZATION_PROTOCOL_OLD_VERSIONS_TO_SUPPORT,
            )
        } else {
            SYNC_PROTO_V1
        }
    }

    fn initialize(&self, io: &dyn NetworkContext) {
        io.register_timer(TX_TIMER, self.protocol_config.send_tx_period)
            .expect("Error registering transactions timer");
        io.register_timer(
            CHECK_REQUEST_TIMER,
            self.protocol_config.check_request_period,
        )
        .expect("Error registering check request timer");
        io.register_timer(
            HEARTBEAT_TIMER,
            self.protocol_config.heartbeat_period_interval,
        )
        .expect("Error registering heartbeat timer");
        io.register_timer(
            BLOCK_CACHE_GC_TIMER,
            self.protocol_config.block_cache_gc_period,
        )
        .expect("Error registering block_cache_gc timer");
        io.register_timer(
            CHECK_CATCH_UP_MODE_TIMER,
            self.protocol_config.check_phase_change_period,
        )
        .expect("Error registering check_catch_up_mode timer");
        io.register_timer(LOG_STATISTIC_TIMER, Duration::from_millis(5000))
            .expect("Error registering log_statistics timer");
        io.register_timer(
            TOTAL_WEIGHT_IN_PAST_TIMER,
            Duration::from_secs(BLOCK_PROPAGATION_DELAY * 2),
        )
        .expect("Error registering total_weight_in_past timer");
        io.register_timer(CHECK_PEER_HEARTBEAT_TIMER, Duration::from_secs(60))
            .expect("Error registering CHECK_PEER_HEARTBEAT_TIMER");
        io.register_timer(
            CHECK_FUTURE_BLOCK_TIMER,
            Duration::from_millis(1000),
        )
        .expect("Error registering CHECK_FUTURE_BLOCK_TIMER");
        io.register_timer(
            EXPIRE_BLOCK_GC_TIMER,
            self.protocol_config.expire_block_gc_period,
        )
        .expect("Error registering EXPIRE_BLOCK_GC_TIMER");
    }

    fn send_local_message(&self, io: &dyn NetworkContext, message: Vec<u8>) {
        self.local_message
            .dispatch(io, LocalMessageTask { message });
    }

    fn on_message(&self, io: &dyn NetworkContext, peer: &NodeId, raw: &[u8]) {
        let (msg_id, rlp) = match decode_msg(raw) {
            Some(msg) => msg,
            None => {
                let raw_prefix: Vec<u8> =
                    raw.iter().copied().take(12).collect();
                warn!(
                    "Invalid sync payload received: peer={} protocol={:?} raw_len={} raw_prefix={:?} {}",
                    peer,
                    io.get_protocol(),
                    raw.len(),
                    raw_prefix,
                    self.peer_debug_context(peer),
                );
                return self.handle_error(
                    io,
                    peer,
                    msgid::INVALID,
                    ErrorKind::InvalidMessageFormat.into(),
                );
            }
        };

        // Never pair a peer with a shielded transaction in the logs: a
        // seized node's logs would name its stem predecessor.
        if msg_id == msgid::SHIELDED_TRANSACTIONS {
            debug!("on_message: msgid={:?}", msg_id);
        } else {
            debug!("on_message: peer={}, msgid={:?}", peer, msg_id);
        }

        self.dispatch_message(io, peer, msg_id.into(), rlp)
            .unwrap_or_else(|e| self.handle_error(io, peer, msg_id.into(), e));

        // TODO: Only call when the message is a Response. But maybe not worth
        // doing since the check for available request_id is cheap.
        self.request_manager.send_pending_requests(io, peer);
    }

    fn on_work_dispatch(
        &self, io: &dyn NetworkContext, work_type: HandlerWorkType,
    ) {
        if work_type == SyncHandlerWorkType::RecoverPublic as HandlerWorkType {
            if let Err(e) = self.on_blocks_inner_task(io) {
                warn!("Error processing RecoverPublic task: {:?}", e);
            }
        } else if work_type
            == SyncHandlerWorkType::LocalMessage as HandlerWorkType
        {
            self.on_local_message_task(io);
        } else if work_type
            == SyncHandlerWorkType::BlockHeaders as HandlerWorkType
        {
            self.on_block_headers_task(io);
        } else {
            warn!("Unknown SyncHandlerWorkType");
        }
    }

    fn on_peer_connected(
        &self, io: &dyn NetworkContext, node_id: &NodeId,
        peer_protocol_version: ProtocolVersion,
    ) {
        debug!(
            "Peer connected: peer={:?}, version={}",
            node_id, peer_protocol_version
        );
        if let Err(e) = self.send_status(io, node_id, peer_protocol_version) {
            debug!("Error sending status message: {:?}", e);
            io.disconnect_peer(
                node_id,
                Some(UpdateNodeOperation::Failure),
                "send status failed", /* reason */
            );
        } else {
            self.syn
                .handshaking_peers
                .write()
                .insert(*node_id, (peer_protocol_version, Instant::now()));
        }
    }

    fn on_peer_disconnected(&self, io: &dyn NetworkContext, peer: &NodeId) {
        debug!("Peer disconnected: peer={}", peer);
        self.syn.peers.write().remove(peer);
        self.syn.handshaking_peers.write().remove(peer);
        self.request_manager.on_peer_disconnected(io, peer);
        self.state_sync.on_peer_disconnected(&peer);
    }

    fn on_timeout(&self, io: &dyn NetworkContext, timer: TimerToken) {
        trace!("Timeout: timer={:?}", timer);
        match timer {
            TX_TIMER => {
                self.propagate_new_transactions(io);
                self.propagate_shielded_transactions(io);
                self.shielded_backfill.tick(self, io);
            }
            CHECK_FUTURE_BLOCK_TIMER => {
                self.check_future_blocks(io);
                self.graph.check_not_ready_frontier(
                    self.insert_header_to_consensus(),
                );
            }
            CHECK_REQUEST_TIMER => {
                self.remove_expired_flying_request(io);
                self.rescue_missing_frontier_dependencies(io);
                let seed_ready = self.graph.take_seed_ready_headers();
                if !seed_ready.is_empty() {
                    debug!(
                        "re-requesting {} header(s) whose RandomX seed is \
                         known now",
                        seed_ready.len()
                    );
                    self.request_block_headers(
                        io, None, seed_ready, true, /* ignore_db */
                    );
                }
                // Body-sync unification (§5.20): drain `block_to_fill_set`
                // regardless of phase. In CatchUpSyncBlock with backpressure
                // engaged (sync_consensus_block_lag >= 256), no other path
                // was requesting bodies — request_epochs took the
                // headers-only branch (need_requesting_blocks=false) and
                // rescue_missing_frontier_dependencies also fetches only
                // headers. block_to_fill_set (populated by the §5.19 fix)
                // grew unbounded and consensus wedged because it couldn't
                // execute without bodies. This tick (500ms) keeps bodies
                // flowing at all times; `request_block_bodies` is a no-op
                // when the set is empty (n_blocks_to_request == 0 → early
                // return) so this is safe in Normal too.
                self.request_block_bodies(io);
                // Epoch discovery is otherwise driven only by epoch-hash
                // responses and peer heartbeats (30 s). Once the window hits
                // the seed horizon / max gap no response is outstanding, so
                // after consensus moved on discovery idled until the next
                // heartbeat -- or forever on a chain that stopped growing.
                self.continue_epoch_discovery(io);
            }
            HEARTBEAT_TIMER => {
                self.send_heartbeat(io);
            }
            BLOCK_CACHE_GC_TIMER => {
                self.gc();
            }
            CHECK_CATCH_UP_MODE_TIMER => {
                self.update_sync_phase(io);
            }
            LOG_STATISTIC_TIMER => {
                self.log_statistics();
            }
            TOTAL_WEIGHT_IN_PAST_TIMER => {
                self.update_total_weight_delta_heartbeat();
            }
            CHECK_PEER_HEARTBEAT_TIMER => {
                let timeout_peers = self.syn.get_heartbeat_timeout_peers(
                    self.protocol_config.heartbeat_timeout,
                );
                for peer in timeout_peers {
                    io.disconnect_peer(
                        &peer,
                        Some(UpdateNodeOperation::Failure),
                        "sync heartbeat timeout", /* reason */
                    );
                }
            }
            EXPIRE_BLOCK_GC_TIMER => {
                // remove expire blocks every `expire_block_gc_period`
                // TODO Parameterize this timeout.
                // Set to twice expire period to ensure that stale blocks will
                // exist in the frontier across two consecutive GC.
                self.expire_block_gc(
                    io,
                    self.protocol_config.sync_expire_block_timeout.as_secs(),
                )
                .ok();
            }
            _ => warn!("Unknown timer {} triggered.", timer),
        }
    }
}
