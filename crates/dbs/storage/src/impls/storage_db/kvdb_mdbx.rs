// Copyright 2024 Mazze Foundation. All rights reserved.
// Mazze is free software and distributed under GNU General Public License.
// See http://www.gnu.org/licenses/

//! Memory-mapped MDBX backend for Mazze's *hot tier* state DB.
//!
//! See [`docs/storage-architecture.md`](../../../../../docs/storage-architecture.md)
//! for the two-tier MDBX (hot) + ParityDB (cold) design.
//!
//! ## Trait surface
//!
//! `KvdbMdbx` mirrors [`KvdbParitydb`](super::kvdb_paritydb::KvdbParitydb)
//! one-for-one — same `KeyValueDb*` trait family, same multi-column
//! contract — so consumers swap backends without code changes.
//!
//! ## Concurrency
//!
//! MDBX is single-writer / many-reader. Reads use `begin_ro_txn`
//! (concurrent, MVCC snapshots — no blocking). Writes go through
//! `begin_rw_txn` which serializes globally; this is fine for the
//! hot-tier write rate (per-tx state diffs) and revm's read-heavy
//! mix benefits from the unblocked read path.
//!
//! ## Columns
//!
//! Multi-column support is implemented via MDBX *named tables*. Each
//! column `u32` maps to a sub-table named `col-<id>` which is created
//! on first write. Consumers select a column at `KvdbMdbx`
//! construction time.

use super::super::{
    super::storage_db::{
        delta_db_manager::DeltaDbTrait,
        key_value_db::*,
    },
    errors::*,
};
use error_chain::bail;
use lazy_static::lazy_static;
use libmdbx::{
    Database, DatabaseFlags, Mode, NoWriteMap, SyncMode, TableFlags,
    WriteFlags,
};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use metrics::{
    register_meter_with_group, Counter, CounterUsize, Meter, MeterTimer,
};
use std::{
    any::Any,
    path::Path,
    sync::{Arc, Mutex},
};

// ---- Metrics ---------------------------------------------------------
//
// Six exported gauges/counters for the MDBX hot-tier backend. All under
// the `storage` group so operators see them alongside snapshot / delta
// MPT metrics. Post Phase 1 → Phase 2 wiring, these are the numbers
// that tell us whether the executor is actually pushing writes through
// the batched path (`batch_commit_timer` should dominate,
// `put_calls_total` should stay near zero on a healthy hot loop).
lazy_static! {
    /// Latency histogram of a single `write_batch` commit. Records
    /// per-call wall time so we can spot pathological rw_txn stalls
    /// (MDBX serializes rw_txns globally — long tail here means
    /// contention with another writer or a fsync backup).
    static ref MDBX_BATCH_COMMIT_TIMER: Arc<dyn Meter> =
        register_meter_with_group(
            "timer",
            "storage::mdbx::batch_commit",
        );
    /// Number of ops (put + delete) submitted to `write_batch` — sum
    /// gives total mutations routed through the batched path.
    static ref MDBX_BATCH_OPS_TOTAL: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "storage",
            "mdbx::batch_ops_total",
        );
    /// Latency of an `iter_range_owned` call (open txn + open table +
    /// cursor walk + materialize). Tail here tells us when a caller is
    /// materializing an over-large range and should be pushed toward
    /// the streaming variant when it lands in Phase 2.
    static ref MDBX_RANGE_SCAN_TIMER: Arc<dyn Meter> =
        register_meter_with_group(
            "timer",
            "storage::mdbx::range_scan",
        );
    /// Number of rows returned by `iter_range_owned` cumulatively.
    /// Combined with the timer this gives us rows/sec throughput.
    static ref MDBX_RANGE_SCAN_ROWS: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "storage",
            "mdbx::range_scan_rows",
        );
    /// Individual `put` calls — the unbatched slow path. On a healthy
    /// steady-state executor this should stay near zero; a rising
    /// counter is the signal that some code path is going through the
    /// per-op txn instead of `write_batch`.
    static ref MDBX_PUT_CALLS: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "storage",
            "mdbx::put_calls_total",
        );
    /// Individual `get` calls. Read-path activity is the dominant
    /// signal for MDBX — the hot tier's win is fast, lock-free reads.
    static ref MDBX_GET_CALLS: Arc<dyn Counter<usize>> =
        CounterUsize::register_with_group(
            "storage",
            "mdbx::get_calls_total",
        );
}

/// Process-wide accounting of MDBX read-write transactions (profiling only;
/// no effect on what is written). Every rw txn this module opens is
/// recorded by kind with its wall time from `begin_rw_txn` to `commit`,
/// so the executor can report how many commits (and how much time in
/// them) one epoch costs. `snapshot` adds libmdbx's own page-operation
/// counters (explicit write ops / msync / fsync) summed over every env
/// this process opened.
pub mod rw_stats {
    use lazy_static::lazy_static;
    use std::sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, Weak,
    };

    pub const PUT: usize = 0;
    pub const DELETE: usize = 1;
    pub const BATCH: usize = 2;
    pub const TXN: usize = 3;
    pub const CREATE_TABLE: usize = 4;
    pub const RANGE: usize = 5;
    pub const CHUNK: usize = 6;
    pub const NUM_KINDS: usize = 7;
    pub const KIND_NAMES: [&str; NUM_KINDS] =
        ["put", "del", "batch", "txn", "mktable", "range", "chunk"];

    static COUNT: [AtomicU64; NUM_KINDS] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    static NANOS: [AtomicU64; NUM_KINDS] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];

    pub(super) fn record(kind: usize, started: std::time::Instant) {
        COUNT[kind].fetch_add(1, Relaxed);
        NANOS[kind].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    }

    /// Time spent in `begin_rw_txn` waiting for the writer slot (part of
    /// the per-kind times above).
    static WAIT_NANOS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn record_wait(started: std::time::Instant) {
        WAIT_NANOS.fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct Snapshot {
        pub count: [u64; NUM_KINDS],
        pub nanos: [u64; NUM_KINDS],
        /// libmdbx explicit write operations, msyncs and fsyncs summed
        /// over every open env.
        pub wops: u64,
        pub msync: u64,
        pub fsync: u64,
        /// Of `nanos`, the time spent waiting for the writer slot.
        pub wait_nanos: u64,
    }

    impl Snapshot {
        pub fn total_count(&self) -> u64 { self.count.iter().sum() }

        pub fn total_nanos(&self) -> u64 { self.nanos.iter().sum() }

        pub fn delta(&self, earlier: &Snapshot) -> Snapshot {
            let mut d = Snapshot::default();
            for i in 0..NUM_KINDS {
                d.count[i] = self.count[i].saturating_sub(earlier.count[i]);
                d.nanos[i] = self.nanos[i].saturating_sub(earlier.nanos[i]);
            }
            d.wops = self.wops.saturating_sub(earlier.wops);
            d.msync = self.msync.saturating_sub(earlier.msync);
            d.fsync = self.fsync.saturating_sub(earlier.fsync);
            d.wait_nanos = self.wait_nanos.saturating_sub(earlier.wait_nanos);
            d
        }

        /// "put=3/1.2ms del=1/0.3ms ..." over the kinds that occurred.
        pub fn describe(&self) -> String {
            let mut out = String::new();
            for i in 0..NUM_KINDS {
                if self.count[i] == 0 {
                    continue;
                }
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&format!(
                    "{}={}/{:.1}ms",
                    KIND_NAMES[i],
                    self.count[i],
                    self.nanos[i] as f64 / 1e6
                ));
            }
            if self.wait_nanos > 0 {
                out.push_str(&format!(
                    " (writer-wait {:.1}ms)",
                    self.wait_nanos as f64 / 1e6
                ));
            }
            out
        }
    }

    lazy_static! {
        static ref ENVS: Mutex<Vec<Weak<super::MdbxEnv>>> =
            Mutex::new(Vec::new());
    }

    pub(super) fn register_env(env: &Arc<super::MdbxEnv>) {
        if let Ok(mut envs) = ENVS.lock() {
            envs.retain(|w| w.strong_count() > 0);
            envs.push(Arc::downgrade(env));
        }
    }

    pub fn snapshot() -> Snapshot {
        let mut s = Snapshot::default();
        for i in 0..NUM_KINDS {
            s.count[i] = COUNT[i].load(Relaxed);
            s.nanos[i] = NANOS[i].load(Relaxed);
        }
        s.wait_nanos = WAIT_NANOS.load(Relaxed);
        let envs: Vec<Arc<super::MdbxEnv>> = match ENVS.lock() {
            Ok(envs) => envs.iter().filter_map(|w| w.upgrade()).collect(),
            Err(_) => Vec::new(),
        };
        for env in envs {
            if let Some((wops, msync, fsync)) = env.pgop_stat() {
                s.wops += wops;
                s.msync += msync;
                s.fsync += fsync;
            }
        }
        s
    }
}

/// Map size used when the caller does not specify one. Derived from
/// [`crate::impls::defaults::DEFAULT_MDBX_MAP_SIZE_MB`] (64 GB by default).
const DEFAULT_MAP_SIZE_BYTES: usize =
    (crate::impls::defaults::DEFAULT_MDBX_MAP_SIZE_MB as usize)
        * 1024
        * 1024;

/// Max number of named tables (columns) per environment. Mazze's
/// ledger DB tops out at `NUM_COLUMNS = 7`; we leave headroom for
/// MDBX-only sub-tables (`accounts`, `storage`, `code`,
/// `recent_topology`) plus future expansion.
const DEFAULT_MAX_TABLES: usize = 64;

/// One MDBX environment, shared via `Arc` across all column handles.
pub struct MdbxEnv {
    db: Database<NoWriteMap>,
}

impl MdbxEnv {
    /// Open (or create) an MDBX environment at the given path.
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        Self::open_with_map_size(path, DEFAULT_MAP_SIZE_BYTES)
    }

    pub fn open_with_map_size(
        path: &Path, map_size_bytes: usize,
    ) -> Result<Arc<Self>> {
        Self::open_with_map_size_and_sync(
            path,
            map_size_bytes,
            SyncMode::Durable,
        )
    }

    /// Same as [`Self::open_with_map_size`] but with an explicit
    /// libmdbx `SyncMode`. Wired for Phase-5 hardening per fleet
    /// incident report §5 recommendation #6 — testnet nodes can
    /// pick `SafeNoSync` for ~10x commit throughput at the cost
    /// of losing the last few seconds of state on crash (which
    /// is re-syncable from peers).
    pub fn open_with_map_size_and_sync(
        path: &Path, map_size_bytes: usize, sync_mode: SyncMode,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(path).map_err(|e| {
            Error::from(ErrorKind::Msg(format!(
                "kvdb_mdbx: failed to create dir {}: {}",
                path.display(),
                e
            )))
        })?;

        let mut builder = Database::<NoWriteMap>::new();
        builder.set_max_tables(DEFAULT_MAX_TABLES);
        builder.set_geometry(libmdbx::Geometry {
            // `Some(low..high)` means "current map size starts at `low`,
            // can grow to `high` on demand". Setting both to the same
            // value pins the size up front.
            size: Some(map_size_bytes..map_size_bytes),
            ..Default::default()
        });
        builder.set_flags(DatabaseFlags {
            mode: Mode::ReadWrite { sync_mode },
            ..Default::default()
        });
        let db = builder.open(path).map_err(map_mdbx_error)?;
        let env = Arc::new(Self { db });
        rw_stats::register_env(&env);
        Ok(env)
    }

    /// Open (or create) an MDBX env with an explicit **growth-enabled**
    /// geometry — the map starts at `initial_bytes` and can grow to
    /// `max_bytes` in steps of `growth_step_bytes` on demand. This is
    /// the constructor snapshot / cold-tier callers use to avoid the
    /// pre-existing hot env's pinned-64GB behaviour (see
    /// `docs/internal/storage-phase-5-cde-migration.md` §2.3.0/§2.3.1).
    ///
    /// **Sizing rules of thumb**:
    /// - `initial`: 1–2 GB. Small enough that a fresh node doesn't over-
    ///   commit disk; MDBX allocates on-demand within the range.
    /// - `growth_step`: 1–4 GB. Larger steps mean fewer file-growth
    ///   syscalls at write bursts, at the cost of more slack between
    ///   grows.
    /// - `max`: sized for peak retention. See §2.3.1 formula:
    ///   `(2–3× peak state) × (max retained snapshots) × safety`.
    ///
    /// Returns an error if `initial > max` or `growth_step == 0`.
    pub fn open_with_geometry(
        path: &Path, initial_bytes: usize, max_bytes: usize,
        growth_step_bytes: usize,
    ) -> Result<Arc<Self>> {
        Self::open_with_geometry_and_sync(
            path,
            initial_bytes,
            max_bytes,
            growth_step_bytes,
            SyncMode::Durable,
        )
    }

    /// Growth-enabled geometry with explicit sync mode. Same
    /// hardening rationale as
    /// [`Self::open_with_map_size_and_sync`].
    pub fn open_with_geometry_and_sync(
        path: &Path, initial_bytes: usize, max_bytes: usize,
        growth_step_bytes: usize, sync_mode: SyncMode,
    ) -> Result<Arc<Self>> {
        if initial_bytes > max_bytes {
            return Err(Error::from(ErrorKind::Msg(format!(
                "kvdb_mdbx: initial ({} B) > max ({} B)",
                initial_bytes, max_bytes
            ))));
        }
        if growth_step_bytes == 0 {
            return Err(Error::from(ErrorKind::Msg(
                "kvdb_mdbx: growth_step must be > 0 for a growth-\
                 enabled geometry (use `open_with_map_size` for \
                 pinned geometry)".to_string(),
            )));
        }
        std::fs::create_dir_all(path).map_err(|e| {
            Error::from(ErrorKind::Msg(format!(
                "kvdb_mdbx: failed to create dir {}: {}",
                path.display(),
                e
            )))
        })?;

        let open = || {
            let mut builder = Database::<NoWriteMap>::new();
            builder.set_max_tables(DEFAULT_MAX_TABLES);
            builder.set_geometry(libmdbx::Geometry {
                size: Some(initial_bytes..max_bytes),
                growth_step: Some(growth_step_bytes as isize),
                ..Default::default()
            });
            builder.set_flags(DatabaseFlags {
                mode: Mode::ReadWrite { sync_mode },
                ..Default::default()
            });
            builder.open(path).map_err(map_mdbx_error)
        };
        let applied_map = |db: &Database<NoWriteMap>| {
            db.info().map(|i| i.map_size()).unwrap_or(0)
        };
        // libmdbx may align the ceiling; only a clearly smaller map means
        // the requested geometry was not applied.
        let wanted = max_bytes - max_bytes / 16;
        let mut db = open()?;
        // libmdbx keeps the geometry stored in the file when it has to
        // recover a non-steady meta (a crash under `safenosync`): the env
        // opens with the old pinned map and the next write past it fails
        // with MDBX_MAP_FULL (m1 and m5, 2026-11-27). Closing the env
        // writes a steady meta, and the next open applies the geometry.
        if applied_map(&db) < wanted {
            let before = applied_map(&db);
            drop(db);
            db = open()?;
            let after = applied_map(&db);
            if after < wanted {
                warn!(
                    "kvdb_mdbx: {} kept a {} MB map although {} MB was \
                     requested; writes past it will fail with MDBX_MAP_FULL",
                    path.display(),
                    after / (1024 * 1024),
                    max_bytes / (1024 * 1024)
                );
            } else {
                info!(
                    "kvdb_mdbx: {} reopened to apply its geometry \
                     (map {} MB -> {} MB)",
                    path.display(),
                    before / (1024 * 1024),
                    after / (1024 * 1024)
                );
            }
        }
        let env = Arc::new(Self { db });
        rw_stats::register_env(&env);
        Ok(env)
    }

    /// Set libmdbx's auto-sync thresholds (`MDBX_opt_sync_bytes`,
    /// `MDBX_opt_sync_period`; 0 disables one). Only meaningful in the
    /// `SafeNoSync` mode, where it bounds how far the last steady point
    /// may lag. Crash (process kill) safety is unaffected: every commit is
    /// written to the file before `commit` returns.
    pub fn set_autosync(&self, bytes: u64, period_ms: u64) -> Result<()> {
        // The period is in 1/65536 s.
        let period = period_ms.saturating_mul(65536) / 1000;
        for (opt, value) in [
            (mdbx_sys::MDBX_opt_sync_bytes, bytes),
            (mdbx_sys::MDBX_opt_sync_period, period),
        ] {
            let rc = unsafe {
                mdbx_sys::mdbx_env_set_option(self.db.ptr(), opt, value)
            };
            if rc != 0 {
                bail!("mdbx_env_set_option({:?}, {}) failed: {}", opt, value, rc);
            }
        }
        Ok(())
    }

    /// Begin a rw txn, accounting the time spent waiting for the env's
    /// single writer slot.
    fn begin_rw(
        &self,
    ) -> Result<libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>> {
        let t0 = std::time::Instant::now();
        let txn = self.db.begin_rw_txn().map_err(map_mdbx_error)?;
        rw_stats::record_wait(t0);
        Ok(txn)
    }

    /// libmdbx page-operation counters `(write ops, msyncs, fsyncs)` of
    /// this env since it was opened, or `None` if unavailable.
    pub fn pgop_stat(&self) -> Option<(u64, u64, u64)> {
        let mut info: mdbx_sys::MDBX_envinfo = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            mdbx_sys::mdbx_env_info_ex(
                self.db.ptr(),
                std::ptr::null(),
                &mut info,
                std::mem::size_of::<mdbx_sys::MDBX_envinfo>(),
            )
        };
        if rc != 0 {
            return None;
        }
        Some((
            info.mi_pgop_stat.wops,
            info.mi_pgop_stat.msync,
            info.mi_pgop_stat.fsync,
        ))
    }
}

/// Bridge a `libmdbx::Error` to the storage-crate `Error`.
fn map_mdbx_error(e: libmdbx::Error) -> Error {
    Error::from(ErrorKind::Msg(format!("mdbx: {}", e)))
}

/// Snapshot of storage occupancy for one MDBX column. All fields are
/// numeric so they can be pushed straight into a Prometheus gauge or
/// a status-endpoint response. Returned by [`KvdbMdbx::stats`].
///
/// The three page classes (branch / leaf / overflow) sum to the total
/// stored bytes at `page_size` granularity. `overflow_pages` growing
/// disproportionately is the early sign that value sizes are pushing
/// past what fits in a single leaf page — useful signal for revisiting
/// the encoding (see storage-design §3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvdbMdbxStats {
    /// Fixed page size (usually 4 KiB); the same for every column.
    pub page_size_bytes: u32,
    /// B-tree height. Small integer; grows logarithmically with
    /// `entries`.
    pub btree_depth: u32,
    /// Internal (non-leaf) pages.
    pub branch_pages: usize,
    /// Leaf pages — where the actual key/value data lives.
    pub leaf_pages: usize,
    /// Overflow pages, used for values that don't fit in a single leaf.
    pub overflow_pages: usize,
    /// Number of stored key/value entries in this column.
    pub entries: usize,
    /// Bytes actually occupied on disk by this column (all page
    /// classes combined).
    pub bytes_used: u64,
}

/// Table name for a numeric column ID.
fn col_table_name(col: u32) -> String { format!("col-{}", col) }

/// One handle into one MDBX column. Cheap to `Clone` — shares the
/// underlying `Arc<MdbxEnv>`.
pub struct KvdbMdbx {
    pub env: Arc<MdbxEnv>,
    pub col: u32,
}

impl Clone for KvdbMdbx {
    fn clone(&self) -> Self {
        Self { env: Arc::clone(&self.env), col: self.col }
    }
}

impl MallocSizeOf for KvdbMdbx {
    fn size_of(&self, _ops: &mut MallocSizeOfOps) -> usize { 0 }
}

impl KvdbMdbx {
    /// Convenience: open an env and return a column-0 handle.
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self { env: MdbxEnv::open(path)?, col: 0 })
    }

    /// Construct a column handle against an already-opened env.
    pub fn with_column(env: Arc<MdbxEnv>, col: u32) -> Self {
        Self { env, col }
    }

    /// `delete_range` inside an active chunked write scope.
    fn delete_range_in_scope(
        &self, lower_bound_incl: &[u8], upper_bound_excl: Option<&[u8]>,
    ) -> Option<Result<usize>> {
        let keys = match in_write_scope(&self.env, 0, |txn| {
            range_in(txn, self.col, lower_bound_incl, upper_bound_excl, None)
        })? {
            Ok(kvs) => kvs.into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
            Err(e) => return Some(Err(e)),
        };
        let n = keys.len();
        in_write_scope(&self.env, n, |txn| {
            delete_keys_in(txn, self.col, &keys)
        })
        .map(|r| r.map(|_| n))
    }

    /// Ensure the named sub-table exists. Called lazily on first write.
    fn create_table(&self) -> Result<()> {
        if let Some(r) = in_write_scope(&self.env, 0, |txn| {
            txn.create_table(
                Some(&col_table_name(self.col)),
                TableFlags::default(),
            )
            .map_err(map_mdbx_error)?;
            Ok(())
        }) {
            return r;
        }
        // Tables are never dropped: once present, skip the rw txn (a
        // `start_transaction` per delta-MPT commit used to pay one).
        {
            let txn = self.env.db.begin_ro_txn().map_err(map_mdbx_error)?;
            match txn.open_table(Some(&col_table_name(self.col))) {
                Ok(_) => return Ok(()),
                Err(libmdbx::Error::NotFound) => {}
                Err(e) => return Err(map_mdbx_error(e)),
            }
        }
        let rw_t0 = std::time::Instant::now();
        let txn = self.env.begin_rw()?;
        txn.create_table(Some(&col_table_name(self.col)), TableFlags::default())
            .map_err(map_mdbx_error)?;
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::CREATE_TABLE, rw_t0);
        Ok(())
    }
}

// ------------------------ chunked write scope ------------------------
//
// `MdbxEnv::with_chunked_writes` runs a closure with every MDBX access
// this thread makes to that env routed through one long-lived rw txn
// that is committed every `chunk_ops` writes (and at the end), instead
// of one rw txn per `put`. Reads inside the scope go through the same
// txn, so they see the scope's own uncommitted writes.
//
// Only for writers whose partial output is harmless if the process dies
// between two chunks (e.g. a snapshot merge, whose output is unreachable
// until its marker is deleted). Other threads keep working: their reads
// see the last committed chunk, their writes wait for at most one chunk.
// The closure must not wait for another thread that writes to the same
// env (it would wait for the scope's writer lock).

struct ActiveWrite {
    // Declared before `env`: dropped (aborted) before the env it borrows.
    txn: Option<libmdbx::Transaction<'static, libmdbx::RW, NoWriteMap>>,
    txn_started: Option<std::time::Instant>,
    env: Arc<MdbxEnv>,
    ops: usize,
    chunk_ops: usize,
}

impl ActiveWrite {
    fn txn(
        &mut self,
    ) -> Result<&libmdbx::Transaction<'static, libmdbx::RW, NoWriteMap>> {
        if self.txn.is_none() {
            self.txn_started = Some(std::time::Instant::now());
            let txn = self.env.begin_rw()?;
            // SAFETY: the txn borrows `self.env.db`; `self.env` keeps the
            // env alive and the txn field is dropped/committed first.
            let txn: libmdbx::Transaction<'static, libmdbx::RW, NoWriteMap> =
                unsafe { std::mem::transmute(txn) };
            self.txn = Some(txn);
        }
        Ok(self.txn.as_ref().unwrap())
    }

    fn commit(&mut self) -> Result<()> {
        self.ops = 0;
        if let Some(txn) = self.txn.take() {
            txn.commit().map_err(map_mdbx_error)?;
            if let Some(t0) = self.txn_started.take() {
                rw_stats::record(rw_stats::CHUNK, t0);
            }
        }
        Ok(())
    }

    fn wrote(&mut self, n: usize) -> Result<()> {
        self.ops += n;
        if self.ops >= self.chunk_ops {
            self.commit()?;
        }
        Ok(())
    }
}

thread_local! {
    static ACTIVE_WRITE: std::cell::RefCell<Option<ActiveWrite>> =
        std::cell::RefCell::new(None);
}

/// Run `f` on the current thread's chunked write txn for `env`, if a
/// [`MdbxEnv::with_chunked_writes`] scope for `env` is active. `writes`
/// is the number of mutations `f` makes (counted towards the chunk).
fn in_write_scope<R>(
    env: &Arc<MdbxEnv>, writes: usize,
    f: impl FnOnce(
        &libmdbx::Transaction<'static, libmdbx::RW, NoWriteMap>,
    ) -> Result<R>,
) -> Option<Result<R>> {
    ACTIVE_WRITE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let aw = match guard.as_mut() {
            Some(aw) if Arc::ptr_eq(&aw.env, env) => aw,
            _ => return None,
        };
        let out = (|| {
            let r = f(aw.txn()?)?;
            if writes > 0 {
                aw.wrote(writes)?;
            }
            Ok(r)
        })();
        Some(out)
    })
}

impl MdbxEnv {
    /// See the "chunked write scope" comment above. Not atomic: chunks
    /// committed before an error (or a crash) stay. Nested calls (for any
    /// env) run `f` inside the outer scope.
    pub fn with_chunked_writes<T>(
        self: &Arc<Self>, chunk_ops: usize, f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let installed = ACTIVE_WRITE.with(|cell| {
            let mut guard = cell.borrow_mut();
            if guard.is_some() {
                return false;
            }
            *guard = Some(ActiveWrite {
                txn: None,
                txn_started: None,
                env: Arc::clone(self),
                ops: 0,
                chunk_ops: chunk_ops.max(1),
            });
            true
        });
        if !installed {
            return f();
        }
        // Abort the open chunk if `f` panics.
        struct Uninstall;
        impl Drop for Uninstall {
            fn drop(&mut self) {
                let _ = ACTIVE_WRITE.try_with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        guard.take();
                    }
                });
            }
        }
        let uninstall = Uninstall;
        let out = f();
        let active = ACTIVE_WRITE.with(|cell| cell.borrow_mut().take());
        std::mem::forget(uninstall);
        let mut active = active.expect("chunked write scope vanished");
        match out {
            Ok(v) => {
                active.commit()?;
                Ok(v)
            }
            // Dropping `active` aborts the open chunk.
            Err(e) => Err(e),
        }
    }
}

impl MdbxEnv {
    /// Apply `(column, op)` writes spanning several columns of this env
    /// in ONE rw txn: all of them land, or (on error) none.
    pub fn write_multi(
        self: &Arc<Self>, ops: &[(u32, BatchOp)],
    ) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        MDBX_BATCH_OPS_TOTAL.inc(ops.len());
        fn apply(
            txn: &libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>,
            ops: &[(u32, BatchOp)],
        ) -> Result<()> {
            let mut tables = std::collections::HashMap::new();
            for (col, op) in ops {
                if !tables.contains_key(col) {
                    let table = txn
                        .create_table(
                            Some(&col_table_name(*col)),
                            TableFlags::default(),
                        )
                        .map_err(map_mdbx_error)?;
                    tables.insert(*col, table);
                }
                let table = &tables[col];
                match op {
                    BatchOp::Put(k, v) => {
                        txn.put(table, k, v, WriteFlags::empty())
                            .map_err(map_mdbx_error)?;
                    }
                    BatchOp::Delete(k) => {
                        let _ =
                            txn.del(table, k, None).map_err(map_mdbx_error)?;
                    }
                }
            }
            Ok(())
        }
        if let Some(r) = in_write_scope(self, ops.len(), |txn| apply(txn, ops))
        {
            return r;
        }
        let rw_t0 = std::time::Instant::now();
        let txn = self.begin_rw()?;
        apply(&txn, ops)?;
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::BATCH, rw_t0);
        Ok(())
    }
}

fn get_in<K: libmdbx::TransactionKind>(
    txn: &libmdbx::Transaction<'_, K, NoWriteMap>, col: u32, key: &[u8],
) -> Result<Option<Box<[u8]>>> {
    let table = match txn.open_table(Some(&col_table_name(col))) {
        Ok(t) => t,
        // NotFound is normal — the sub-table is created on first write.
        Err(libmdbx::Error::NotFound) => return Ok(None),
        Err(e) => return Err(map_mdbx_error(e)),
    };
    match txn.get::<Vec<u8>>(&table, key).map_err(map_mdbx_error)? {
        Some(v) => Ok(Some(v.into_boxed_slice())),
        None => Ok(None),
    }
}

fn range_in<K: libmdbx::TransactionKind>(
    txn: &libmdbx::Transaction<'_, K, NoWriteMap>, col: u32,
    lower_bound_incl: &[u8], upper_bound_excl: Option<&[u8]>,
    limit: Option<usize>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let table = match txn.open_table(Some(&col_table_name(col))) {
        Ok(t) => t,
        Err(libmdbx::Error::NotFound) => return Ok(Vec::new()),
        Err(e) => return Err(map_mdbx_error(e)),
    };
    let mut cursor = txn.cursor(&table).map_err(map_mdbx_error)?;
    let mut out = Vec::new();
    for pair in cursor.iter_from::<Vec<u8>, Vec<u8>>(lower_bound_incl) {
        let (k, v) = pair.map_err(map_mdbx_error)?;
        if let Some(upper) = upper_bound_excl {
            if k.as_slice() >= upper {
                break;
            }
        }
        out.push((k, v));
        if limit.map_or(false, |l| out.len() >= l) {
            break;
        }
    }
    Ok(out)
}

fn write_ops_in(
    txn: &libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>, col: u32,
    ops: &[BatchOp],
) -> Result<()> {
    let table = txn
        .create_table(Some(&col_table_name(col)), TableFlags::default())
        .map_err(map_mdbx_error)?;
    for op in ops {
        match op {
            BatchOp::Put(k, v) => {
                txn.put(&table, k, v, WriteFlags::empty())
                    .map_err(map_mdbx_error)?;
            }
            BatchOp::Delete(k) => {
                let _ = txn.del(&table, k, None).map_err(map_mdbx_error)?;
            }
        }
    }
    Ok(())
}

fn delete_keys_in(
    txn: &libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>, col: u32,
    keys: &[Vec<u8>],
) -> Result<()> {
    let ops: Vec<BatchOp> =
        keys.iter().map(|k| BatchOp::Delete(k.as_slice())).collect();
    write_ops_in(txn, col, &ops)
}

// -------------------------- read path --------------------------

impl KeyValueDbTraitRead for KvdbMdbx {
    fn get(&self, key: &[u8]) -> Result<Option<Box<[u8]>>> {
        MDBX_GET_CALLS.inc(1);
        if let Some(r) =
            in_write_scope(&self.env, 0, |txn| get_in(txn, self.col, key))
        {
            return r;
        }
        let txn = self.env.db.begin_ro_txn().map_err(map_mdbx_error)?;
        let table = match txn.open_table(Some(&col_table_name(self.col))) {
            Ok(t) => t,
            // NotFound is normal — the sub-table is created on first write.
            Err(libmdbx::Error::NotFound) => return Ok(None),
            Err(e) => return Err(map_mdbx_error(e)),
        };
        match txn.get::<Vec<u8>>(&table, key).map_err(map_mdbx_error)? {
            Some(v) => Ok(Some(v.into_boxed_slice())),
            None => Ok(None),
        }
    }
}

/// One entry in a batched write. `Put(k, v)` upserts; `Delete(k)`
/// removes (silently succeeds if the key is absent — matches
/// [`KeyValueDbTrait::delete`] semantics).
pub enum BatchOp<'a> {
    Put(&'a [u8], &'a [u8]),
    Delete(&'a [u8]),
}

impl KvdbMdbx {
    /// Apply a batch of writes inside a single MDBX `rw_txn`.
    ///
    /// The whole batch commits atomically — either every op lands or
    /// none of them do (on error, the txn is dropped). Compared to
    /// looping over [`KeyValueDbTrait::put`] this collapses N `rw_txn`
    /// begin/commit round-trips into one, which matters because MDBX
    /// serializes rw_txns globally: a state-commit that flushes 10k
    /// modified accounts one-put-at-a-time contends with itself all
    /// the way through, while the batched form takes the write lock
    /// once. In-tree consumer will be the executor's
    /// `apply_changes_to_storage` in
    /// `crates/dbs/statedb/src/lib.rs` — Phase 2 wiring.
    ///
    /// **Empty batch**: no-op, returns `Ok(())` without opening a txn.
    /// Cheap sanity check for callers that build a batch from a filter
    /// / iterator without knowing whether it will emit anything.
    ///
    /// **Ordering**: MDBX applies puts and deletes in the order given.
    /// If a caller submits `[Put(k, v1), Put(k, v2)]` the resulting
    /// stored value is `v2`. `[Put(k, v), Delete(k)]` leaves `k`
    /// absent. This matches the semantics of the batched transaction
    /// path (`KvdbMdbxTransaction::commit`) but is exposed as a
    /// single method for callers that don't need a hold-and-commit
    /// transaction object.
    /// Snapshot storage occupancy for this column. Wraps
    /// `libmdbx::Transaction::table_stat` on a fresh read txn so the
    /// caller gets a MVCC-consistent view without holding any lock
    /// after the call returns.
    ///
    /// A column that has never been written to has no sub-table on
    /// disk yet — we return a zero-filled `KvdbMdbxStats` instead of
    /// bubbling `libmdbx::Error::NotFound`, so operator dashboards can
    /// poll every declared column without racing against first-write
    /// creation.
    pub fn stats(&self) -> Result<KvdbMdbxStats> {
        let txn = self.env.db.begin_ro_txn().map_err(map_mdbx_error)?;
        let table = match txn.open_table(Some(&col_table_name(self.col)))
        {
            Ok(t) => t,
            Err(libmdbx::Error::NotFound) => {
                return Ok(KvdbMdbxStats {
                    page_size_bytes: 0,
                    btree_depth: 0,
                    branch_pages: 0,
                    leaf_pages: 0,
                    overflow_pages: 0,
                    entries: 0,
                    bytes_used: 0,
                });
            }
            Err(e) => return Err(map_mdbx_error(e)),
        };
        let stat =
            txn.table_stat(&table).map_err(map_mdbx_error)?;
        Ok(KvdbMdbxStats {
            page_size_bytes: stat.page_size(),
            btree_depth: stat.depth(),
            branch_pages: stat.branch_pages(),
            leaf_pages: stat.leaf_pages(),
            overflow_pages: stat.overflow_pages(),
            entries: stat.entries(),
            bytes_used: stat.total_size(),
        })
    }

    pub fn write_batch(&self, ops: &[BatchOp]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let _timer =
            MeterTimer::time_func(MDBX_BATCH_COMMIT_TIMER.as_ref());
        MDBX_BATCH_OPS_TOTAL.inc(ops.len());
        if let Some(r) = in_write_scope(&self.env, ops.len(), |txn| {
            write_ops_in(txn, self.col, ops)
        }) {
            return r;
        }
        let rw_t0 = std::time::Instant::now();
        let txn =
            self.env.begin_rw()?;
        let table = txn
            .create_table(
                Some(&col_table_name(self.col)),
                TableFlags::default(),
            )
            .map_err(map_mdbx_error)?;
        for op in ops {
            match op {
                BatchOp::Put(k, v) => {
                    txn.put(&table, k, v, WriteFlags::empty())
                        .map_err(map_mdbx_error)?;
                }
                BatchOp::Delete(k) => {
                    let _ = txn
                        .del(&table, k, None)
                        .map_err(map_mdbx_error)?;
                }
            }
        }
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::BATCH, rw_t0);
        Ok(())
    }

    /// Snapshot-consistent range scan. Reads a fresh MVCC snapshot at
    /// call time and returns every `(key, value)` pair in
    /// `[lower_bound_incl, upper_bound_excl)` in ascending key order.
    ///
    /// `upper_bound_excl = None` iterates to the end of the column.
    /// If the column has never been written to, returns an empty vector
    /// (matching the [`KeyValueDbTraitRead::get`] semantics for a
    /// missing sub-table).
    ///
    /// **Memory footprint**: results are materialized into `Vec` before
    /// return, so a range scan over a hot state column can be large.
    /// This is deliberate for the Phase 1 milestone — self-referential
    /// borrowed iterators over a `libmdbx` txn/cursor require careful
    /// lifetime management (`ouroboros` / unsafe pinning). We defer
    /// streaming iteration to Phase 2 when a real consumer needs it.
    /// The change-index range queries designed in
    /// `docs/internal/storage-design.md` §6.3 are bounded by construction
    /// (one bitmap lookup + one `AccountChangeSet` walk over the touched
    /// epochs), so the owned variant is enough for the Phase 1 goal:
    /// feature-parity smoke tests against `KvdbParitydb`.
    pub fn iter_range_owned(
        &self, lower_bound_incl: &[u8], upper_bound_excl: Option<&[u8]>,
    ) -> Result<Vec<(Box<[u8]>, Box<[u8]>)>> {
        let _timer =
            MeterTimer::time_func(MDBX_RANGE_SCAN_TIMER.as_ref());
        if let Some(r) = in_write_scope(&self.env, 0, |txn| {
            range_in(txn, self.col, lower_bound_incl, upper_bound_excl, None)
        }) {
            let out: Vec<(Box<[u8]>, Box<[u8]>)> = r?
                .into_iter()
                .map(|(k, v)| (k.into_boxed_slice(), v.into_boxed_slice()))
                .collect();
            MDBX_RANGE_SCAN_ROWS.inc(out.len());
            return Ok(out);
        }
        let txn = self.env.db.begin_ro_txn().map_err(map_mdbx_error)?;
        let table = match txn.open_table(Some(&col_table_name(self.col))) {
            Ok(t) => t,
            Err(libmdbx::Error::NotFound) => return Ok(Vec::new()),
            Err(e) => return Err(map_mdbx_error(e)),
        };
        let mut cursor = txn.cursor(&table).map_err(map_mdbx_error)?;

        let mut out: Vec<(Box<[u8]>, Box<[u8]>)> = Vec::new();
        let iter =
            cursor.iter_from::<Vec<u8>, Vec<u8>>(lower_bound_incl);
        for pair in iter {
            let (k, v) = pair.map_err(map_mdbx_error)?;
            if let Some(upper) = upper_bound_excl {
                if k.as_slice() >= upper {
                    break;
                }
            }
            out.push((
                k.into_boxed_slice(),
                v.into_boxed_slice(),
            ));
        }
        MDBX_RANGE_SCAN_ROWS.inc(out.len());
        Ok(out)
    }

    /// Delete every key in `[lower_bound_incl, upper_bound_excl)`
    /// inside a single MDBX `rw_txn`. Returns the number of keys
    /// removed.
    ///
    /// Consumed by [`super::prefixed_kvdb_mdbx::PrefixedKvdbMdbx`]-
    /// based managers (Phase 4c delta MPTs) to purge one snapshot's
    /// entire slice at destroy time — a 32-byte prefix carves out
    /// a contiguous range `[prefix, prefix + 1)`, and this walks
    /// the range with a cursor + `del` per entry.
    ///
    /// **Atomicity**: the whole range is deleted in one txn; either
    /// every entry goes or none do (on error, the txn drops without
    /// committing). Cost is O(N) in the range size — expected for
    /// a destroy path.
    pub fn delete_range(
        &self, lower_bound_incl: &[u8],
        upper_bound_excl: Option<&[u8]>,
    ) -> Result<usize> {
        if let Some(r) = self.delete_range_in_scope(
            lower_bound_incl,
            upper_bound_excl,
        ) {
            return r;
        }
        let rw_t0 = std::time::Instant::now();
        let txn = self.env.begin_rw()?;
        let table = match txn.open_table(Some(&col_table_name(self.col))) {
            Ok(t) => t,
            // Column doesn't exist yet — nothing to delete.
            Err(libmdbx::Error::NotFound) => return Ok(0),
            Err(e) => return Err(map_mdbx_error(e)),
        };
        // Collect keys first, then delete in a second pass. Deleting
        // via the cursor while iterating is possible but subtle
        // (libmdbx invalidates the cursor position on some
        // deletions); the two-pass form is simpler and the cost is
        // dominated by the delete work either way.
        let mut cursor = txn.cursor(&table).map_err(map_mdbx_error)?;
        let iter =
            cursor.iter_from::<Vec<u8>, Vec<u8>>(lower_bound_incl);
        let mut to_delete: Vec<Vec<u8>> = Vec::new();
        for pair in iter {
            let (k, _v) = pair.map_err(map_mdbx_error)?;
            if let Some(upper) = upper_bound_excl {
                if k.as_slice() >= upper {
                    break;
                }
            }
            to_delete.push(k);
        }
        let n = to_delete.len();
        for k in to_delete {
            let _ = txn.del(&table, &k, None).map_err(map_mdbx_error)?;
        }
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::RANGE, rw_t0);
        Ok(n)
    }

    /// Return the first `(key, value)` pair strictly within
    /// `[lower_bound_incl, upper_bound_excl)`, or `None` if the range
    /// is empty. **Constant-time cursor seek** — does NOT materialize
    /// the whole range like [`Self::iter_range_owned`].
    ///
    /// Consumed by prefix-existence probes (§2.3.2.4 of the migration
    /// design doc) — a delta MPT or snapshot's "does this epoch have
    /// any data?" check on a shared column is cheap when it stops at
    /// the first hit instead of copying every key + value. Retrofits
    /// [`super::delta_db_manager_mdbx::DeltaDbManagerMdbx::
    /// prefix_has_any`] onto this too.
    pub fn first_in_range(
        &self, lower_bound_incl: &[u8],
        upper_bound_excl: Option<&[u8]>,
    ) -> Result<Option<(Box<[u8]>, Box<[u8]>)>> {
        if let Some(r) = in_write_scope(&self.env, 0, |txn| {
            range_in(txn, self.col, lower_bound_incl, upper_bound_excl, Some(1))
        }) {
            return Ok(r?.into_iter().next().map(|(k, v)| {
                (k.into_boxed_slice(), v.into_boxed_slice())
            }));
        }
        let txn = self.env.db.begin_ro_txn().map_err(map_mdbx_error)?;
        let table = match txn.open_table(Some(&col_table_name(self.col))) {
            Ok(t) => t,
            Err(libmdbx::Error::NotFound) => return Ok(None),
            Err(e) => return Err(map_mdbx_error(e)),
        };
        let mut cursor = txn.cursor(&table).map_err(map_mdbx_error)?;
        let mut iter =
            cursor.iter_from::<Vec<u8>, Vec<u8>>(lower_bound_incl);
        match iter.next() {
            None => Ok(None),
            Some(Err(e)) => Err(map_mdbx_error(e)),
            Some(Ok((k, v))) => {
                if let Some(upper) = upper_bound_excl {
                    if k.as_slice() >= upper {
                        return Ok(None);
                    }
                }
                Ok(Some((k.into_boxed_slice(), v.into_boxed_slice())))
            }
        }
    }

    /// Chunked variant of [`Self::delete_range`] for large ranges
    /// (snapshot destroy, Phase 5c). Each iteration begins a fresh
    /// `rw_txn`, collects up to `chunk_size_keys` keys inside the
    /// bound range starting from where the previous chunk left off,
    /// deletes them, commits, and repeats until the range is empty.
    /// Returns the **total keys deleted** across all chunks.
    ///
    /// Why this exists: `delete_range` materializes the whole range
    /// into RAM and holds the env's writer lock for the entire delete.
    /// Fine for a delta MPT (few thousand keys); catastrophic for a
    /// snapshot's `PREFIX_KV` (millions). This form caps peak RAM at
    /// `chunk_size_keys` × avg-key-size and yields the writer lock
    /// between chunks so concurrent snapshot-env writers (a merge, a
    /// full-sync finalize) never wait longer than one chunk. See
    /// §2.3.2.2 of the migration design doc.
    ///
    /// **Space semantics** (design doc §2.3.2.2 — worth stating in
    /// code for future ops readers): freed pages return to the MDBX
    /// freelist and are reused by later writes, but with a
    /// growth-enabled geometry the file **never shrinks below its
    /// peak**. Capacity math must therefore be done at peak
    /// occupancy, not steady state.
    ///
    /// `chunk_size_keys == 0` is a caller error — returns
    /// `Err(...)` rather than looping forever.
    pub fn delete_range_chunked(
        &self, lower_bound_incl: &[u8],
        upper_bound_excl: Option<&[u8]>, chunk_size_keys: usize,
    ) -> Result<usize> {
        if chunk_size_keys == 0 {
            return Err(Error::from(ErrorKind::Msg(
                "delete_range_chunked: chunk_size_keys must be > 0"
                    .to_string(),
            )));
        }
        if let Some(r) = self.delete_range_in_scope(
            lower_bound_incl,
            upper_bound_excl,
        ) {
            return r;
        }
        // Track the resumption point — the smallest key we haven't
        // yet processed. Starts at `lower_bound_incl`; after each
        // chunk we advance past the last deleted key.
        let mut cursor_start: Vec<u8> = lower_bound_incl.to_vec();
        let mut total_deleted: usize = 0;

        loop {
            let rw_t0 = std::time::Instant::now();
            let txn = self.env.begin_rw()?;
            let table =
                match txn.open_table(Some(&col_table_name(self.col))) {
                    Ok(t) => t,
                    Err(libmdbx::Error::NotFound) => return Ok(total_deleted),
                    Err(e) => return Err(map_mdbx_error(e)),
                };
            let mut cursor =
                txn.cursor(&table).map_err(map_mdbx_error)?;
            let iter =
                cursor.iter_from::<Vec<u8>, Vec<u8>>(&cursor_start);
            let mut batch: Vec<Vec<u8>> = Vec::with_capacity(
                chunk_size_keys.min(1024),
            );
            for pair in iter {
                let (k, _v) = pair.map_err(map_mdbx_error)?;
                if let Some(upper) = upper_bound_excl {
                    if k.as_slice() >= upper {
                        break;
                    }
                }
                batch.push(k);
                if batch.len() >= chunk_size_keys {
                    break;
                }
            }
            if batch.is_empty() {
                // No more work — commit an empty txn (releases the
                // writer lock cleanly) and return.
                txn.commit().map_err(map_mdbx_error)?;
                rw_stats::record(rw_stats::RANGE, rw_t0);
                return Ok(total_deleted);
            }
            // Set the resumption cursor to the byte-successor of the
            // last deleted key so the next iteration doesn't re-see
            // the current batch. Because keys can be arbitrary
            // lengths, append a 0 byte to the last key — that gives
            // us the smallest key that sorts strictly after it under
            // MDBX's memcmp ordering.
            let last = batch.last().unwrap().clone();
            cursor_start = last;
            cursor_start.push(0);

            let n = batch.len();
            for k in batch {
                let _ =
                    txn.del(&table, &k, None).map_err(map_mdbx_error)?;
            }
            txn.commit().map_err(map_mdbx_error)?;
            rw_stats::record(rw_stats::RANGE, rw_t0);
            total_deleted += n;
        }
    }
}

mark_kvdb_multi_reader!(KvdbMdbx);

impl KeyValueDbTypes for KvdbMdbx {
    type ValueType = Box<[u8]>;
}

// -------------------------- write path --------------------------

impl KeyValueDbTrait for KvdbMdbx {
    fn delete(&self, key: &[u8]) -> Result<Option<Option<Box<[u8]>>>> {
        if let Some(r) = in_write_scope(&self.env, 1, |txn| {
            write_ops_in(txn, self.col, &[BatchOp::Delete(key)])
        }) {
            return r.map(|_| None);
        }
        let rw_t0 = std::time::Instant::now();
        let txn = self.env.begin_rw()?;
        let table = txn
            .create_table(Some(&col_table_name(self.col)), TableFlags::default())
            .map_err(map_mdbx_error)?;
        let _ = txn.del(&table, key, None).map_err(map_mdbx_error)?;
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::DELETE, rw_t0);
        Ok(None)
    }

    fn put(
        &self, key: &[u8], value: &[u8],
    ) -> Result<Option<Option<Box<[u8]>>>> {
        MDBX_PUT_CALLS.inc(1);
        if let Some(r) = in_write_scope(&self.env, 1, |txn| {
            write_ops_in(txn, self.col, &[BatchOp::Put(key, value)])
        }) {
            return r.map(|_| None);
        }
        let rw_t0 = std::time::Instant::now();
        let txn = self.env.begin_rw()?;
        let table = txn
            .create_table(Some(&col_table_name(self.col)), TableFlags::default())
            .map_err(map_mdbx_error)?;
        txn.put(&table, key, value, WriteFlags::empty())
            .map_err(map_mdbx_error)?;
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::PUT, rw_t0);
        Ok(None)
    }
}

// -------------------------- transactional path --------------------------

/// Buffer of pending operations. We replay them inside one MDBX rw_txn
/// at `commit()` time so a batch is atomic.
enum PendingOp {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

pub struct KvdbMdbxTransaction {
    env: Arc<MdbxEnv>,
    col: u32,
    pending: Mutex<Vec<PendingOp>>,
}

impl KeyValueDbTypes for KvdbMdbxTransaction {
    type ValueType = Box<[u8]>;
}

impl KeyValueDbTraitOwnedRead for KvdbMdbxTransaction {
    fn get_mut(&mut self, _key: &[u8]) -> Result<Option<Box<[u8]>>> {
        // Matches KvdbParityDbTransaction: writes-only buffer, no
        // in-transaction reads. The caller reads through the parent
        // `KvdbMdbx` for the latest committed state.
        unreachable!("KvdbMdbxTransaction does not support reads — use the parent KvdbMdbx::get")
    }
}

impl KeyValueDbTraitSingleWriter for KvdbMdbxTransaction {
    fn delete(&mut self, key: &[u8]) -> Result<Option<Option<Box<[u8]>>>> {
        self.pending.lock().unwrap().push(PendingOp::Delete(key.to_vec()));
        Ok(None)
    }

    fn put(
        &mut self, key: &[u8], value: &[u8],
    ) -> Result<Option<Option<Box<[u8]>>>> {
        self.pending
            .lock()
            .unwrap()
            .push(PendingOp::Put(key.to_vec(), value.to_vec()));
        Ok(None)
    }
}

impl KeyValueDbTransactionTrait for KvdbMdbxTransaction {
    fn commit(&mut self, db: &dyn Any) -> Result<()> {
        let kvdb = match db.downcast_ref::<KvdbMdbx>() {
            Some(k) => k,
            None => bail!(
                "KvdbMdbxTransaction::commit: db is not a KvdbMdbx instance"
            ),
        };
        if !Arc::ptr_eq(&kvdb.env, &self.env) {
            bail!(
                "KvdbMdbxTransaction::commit: db env does not match the txn's env"
            );
        }
        if kvdb.col != self.col {
            bail!(
                "KvdbMdbxTransaction::commit: db col {} != txn col {}",
                kvdb.col,
                self.col
            );
        }

        let mut pending = self.pending.lock().unwrap();
        if pending.is_empty() { return Ok(()); }
        {
            let ops: Vec<BatchOp> = pending
                .iter()
                .map(|op| match op {
                    PendingOp::Put(k, v) => BatchOp::Put(k, v),
                    PendingOp::Delete(k) => BatchOp::Delete(k),
                })
                .collect();
            if let Some(r) = in_write_scope(&self.env, ops.len(), |txn| {
                write_ops_in(txn, self.col, &ops)
            }) {
                drop(ops);
                pending.clear();
                return r;
            }
        }

        let rw_t0 = std::time::Instant::now();
        let txn = self.env.begin_rw()?;
        let table = txn
            .create_table(Some(&col_table_name(self.col)), TableFlags::default())
            .map_err(map_mdbx_error)?;
        for op in pending.drain(..) {
            match op {
                PendingOp::Put(k, v) => {
                    txn.put(&table, &k, &v, WriteFlags::empty())
                        .map_err(map_mdbx_error)?;
                }
                PendingOp::Delete(k) => {
                    // del returns Ok(false) when the key didn't exist,
                    // which is fine for a delete batch.
                    let _ = txn.del(&table, &k, None).map_err(map_mdbx_error)?;
                }
            }
        }
        txn.commit().map_err(map_mdbx_error)?;
        rw_stats::record(rw_stats::TXN, rw_t0);
        Ok(())
    }

    fn revert(&mut self) -> Result<()> {
        self.pending.lock().unwrap().clear();
        Ok(())
    }

    fn restart(
        &mut self, _immediate_write: bool, no_revert: bool,
    ) -> Result<()> {
        if !no_revert { self.revert()?; }
        Ok(())
    }
}

impl Drop for KvdbMdbxTransaction {
    fn drop(&mut self) {
        // Pending ops are dropped silently — matches KvdbParityDbTransaction.
    }
}

impl KeyValueDbTraitTransactional for KvdbMdbx {
    type TransactionType = KvdbMdbxTransaction;

    fn start_transaction(
        &self, _immediate_write: bool,
    ) -> Result<Self::TransactionType> {
        // Ensure the column sub-table exists so reads-during-transaction
        // via the parent handle find an empty table rather than a not-
        // found error.
        self.create_table()?;
        Ok(KvdbMdbxTransaction {
            env: Arc::clone(&self.env),
            col: self.col,
            pending: Mutex::new(Vec::new()),
        })
    }
}

impl DeltaDbTrait for KvdbMdbx {}

// -------------------------- smoke tests --------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    /// Inside a chunked write scope, reads see the scope's own writes
    /// (also across chunk commits), other threads see only committed
    /// chunks, and everything is committed when the scope ends.
    #[test]
    fn chunked_write_scope_read_your_writes_and_commit() {
        let dir = tempfile::Builder::new().prefix("kvdb_mdbx_scope").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let db = KvdbMdbx::with_column(Arc::clone(&env), 3);
        db.put(b"pre", b"0").unwrap();
        env.with_chunked_writes(3, || {
            for i in 0u8..10 {
                db.put(&[b'k', i], &[i]).unwrap();
                assert_eq!(db.get(&[b'k', i]).unwrap().as_deref(), Some(&[i][..]));
            }
            // Another thread sees committed chunks only: 10 writes so far
            // -> 3 chunks of 3 committed, the 10th still open.
            let db2 = db.clone();
            let seen = std::thread::spawn(move || {
                db2.iter_range_owned(b"k", Some(b"l")).unwrap().len()
            })
            .join()
            .unwrap();
            assert_eq!(seen, 9);
            db.delete(b"pre").unwrap();
            assert_eq!(db.get(b"pre").unwrap(), None);
            // Range ops see uncommitted writes too.
            assert_eq!(db.iter_range_owned(b"k", Some(b"l")).unwrap().len(), 10);
            assert_eq!(
                db.first_in_range(b"k", None).unwrap().unwrap().0.as_ref(),
                &[b'k', 0][..]
            );
            assert_eq!(db.delete_range(&[b'k', 8], Some(b"l")).unwrap(), 2);
            assert_eq!(db.iter_range_owned(b"k", Some(b"l")).unwrap().len(), 8);
            let mut txn = db.start_transaction(false).unwrap();
            txn.put(b"t", b"1").unwrap();
            txn.commit(&db as &dyn Any).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(db.get(b"pre").unwrap(), None);
        assert_eq!(db.iter_range_owned(b"k", Some(b"l")).unwrap().len(), 8);
        assert_eq!(db.get(b"t").unwrap().as_deref(), Some(&b"1"[..]));
        // Outside the scope writes are immediate again.
        db.put(b"after", b"x").unwrap();
        assert_eq!(db.get(b"after").unwrap().as_deref(), Some(&b"x"[..]));
    }

    /// An error ends the scope: the open chunk is aborted, earlier
    /// chunks stay committed.
    #[test]
    fn chunked_write_scope_error_aborts_open_chunk() {
        let dir = tempfile::Builder::new().prefix("kvdb_mdbx_scope_err").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let db = KvdbMdbx::with_column(Arc::clone(&env), 0);
        let r: Result<()> = env.with_chunked_writes(2, || {
            db.put(b"a", b"1").unwrap();
            db.put(b"b", b"1").unwrap(); // chunk committed
            db.put(b"c", b"1").unwrap(); // open chunk
            bail!("boom")
        });
        assert!(r.is_err());
        assert!(db.get(b"a").unwrap().is_some());
        assert!(db.get(b"b").unwrap().is_some());
        assert!(db.get(b"c").unwrap().is_none());
        db.put(b"d", b"1").unwrap();
        assert!(db.get(b"d").unwrap().is_some());
    }

    /// Open → write → reopen → read. Verifies the MDBX env survives a
    /// clean shutdown/restart and round-trips byte payloads byte-for-byte.
    #[test]
    fn open_write_reopen_read() {
        let dir = tempfile::Builder::new().prefix("kvdb_mdbx_smoke").tempdir().unwrap();
        let path = dir.path();

        // First session: write a few entries across two columns.
        {
            let env = MdbxEnv::open(path).unwrap();
            let col0 = KvdbMdbx::with_column(Arc::clone(&env), 0);
            let col1 = KvdbMdbx::with_column(env, 1);
            col0.put(b"alpha", b"one").unwrap();
            col0.put(b"beta", b"two").unwrap();
            col1.put(b"gamma", b"three").unwrap();
        }

        // Second session: reopen, confirm values + column isolation.
        {
            let env = MdbxEnv::open(path).unwrap();
            let col0 = KvdbMdbx::with_column(Arc::clone(&env), 0);
            let col1 = KvdbMdbx::with_column(env, 1);
            assert_eq!(
                col0.get(b"alpha").unwrap().as_deref(),
                Some(&b"one"[..])
            );
            assert_eq!(
                col0.get(b"beta").unwrap().as_deref(),
                Some(&b"two"[..])
            );
            // Column 0 shouldn't see column 1's keys, and vice versa.
            assert!(col0.get(b"gamma").unwrap().is_none());
            assert!(col1.get(b"alpha").unwrap().is_none());
            assert_eq!(
                col1.get(b"gamma").unwrap().as_deref(),
                Some(&b"three"[..])
            );

            // Delete + verify absence.
            col0.delete(b"alpha").unwrap();
            assert!(col0.get(b"alpha").unwrap().is_none());
            assert_eq!(
                col0.get(b"beta").unwrap().as_deref(),
                Some(&b"two"[..])
            );
        }
    }

    /// `iter_range_owned` returns keys in ascending order, honors
    /// `[lower_incl, upper_excl)`, tolerates an empty column, and yields
    /// each key exactly once. Verifies the Phase 1 milestone: MDBX has
    /// range-scan parity with ParityDB at the KV level.
    #[test]
    fn iter_range_owned_semantics() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_iter").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);

        // Empty column: iterating returns an empty vector, never errors.
        assert!(col0
            .iter_range_owned(b"", None)
            .unwrap()
            .is_empty());

        // Seed a set of keys — inserted out of order to prove the
        // returned iterator sorts by key, not by insertion order.
        let seed: [(&[u8], &[u8]); 5] = [
            (b"delta", b"4"),
            (b"alpha", b"1"),
            (b"echo", b"5"),
            (b"charlie", b"3"),
            (b"bravo", b"2"),
        ];
        for (k, v) in &seed {
            col0.put(k, v).unwrap();
        }

        // Full scan: every key, in ascending order.
        let full: Vec<(Box<[u8]>, Box<[u8]>)> =
            col0.iter_range_owned(b"", None).unwrap();
        let full_keys: Vec<&[u8]> =
            full.iter().map(|(k, _)| k.as_ref()).collect();
        assert_eq!(
            full_keys,
            vec![
                b"alpha".as_ref(),
                b"bravo".as_ref(),
                b"charlie".as_ref(),
                b"delta".as_ref(),
                b"echo".as_ref(),
            ]
        );
        // Values follow the keys correctly.
        assert_eq!(full[0].1.as_ref(), b"1");
        assert_eq!(full[4].1.as_ref(), b"5");

        // Half-open range [bravo, delta): expect bravo, charlie.
        let mid: Vec<(Box<[u8]>, Box<[u8]>)> =
            col0.iter_range_owned(b"bravo", Some(b"delta")).unwrap();
        let mid_keys: Vec<&[u8]> =
            mid.iter().map(|(k, _)| k.as_ref()).collect();
        assert_eq!(
            mid_keys,
            vec![b"bravo".as_ref(), b"charlie".as_ref()]
        );

        // Lower bound below first key, upper bound above last: full scan.
        let unbounded: Vec<(Box<[u8]>, Box<[u8]>)> =
            col0.iter_range_owned(b"", Some(b"zeta")).unwrap();
        assert_eq!(unbounded.len(), 5);

        // Empty range: lower == upper yields nothing.
        let empty: Vec<(Box<[u8]>, Box<[u8]>)> =
            col0.iter_range_owned(b"bravo", Some(b"bravo")).unwrap();
        assert!(empty.is_empty());

        // Lower bound above every key: empty result.
        let above: Vec<(Box<[u8]>, Box<[u8]>)> =
            col0.iter_range_owned(b"zeta", None).unwrap();
        assert!(above.is_empty());
    }

    /// `stats()` returns zeros on a never-written column and grows
    /// after writes. Verifies the operator-dashboard contract: probing
    /// a fresh column doesn't race against sub-table creation, and
    /// occupancy fields actually reflect the write volume.
    #[test]
    fn stats_zero_before_writes_grow_after() {
        let dir = tempfile::Builder::new().prefix("kvdb_mdbx_stats").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);

        // Column never written: zeros, no error.
        let before = col0.stats().unwrap();
        assert_eq!(before.entries, 0);
        assert_eq!(before.leaf_pages, 0);
        assert_eq!(before.bytes_used, 0);

        // Ingest a batch — 300 keys with meaningful payload so leaf
        // pages get allocated. We build the (k, v) buffers first and
        // then borrow into BatchOp so the ops live for the batch call
        // (BatchOp holds slices).
        let owned: Vec<(Vec<u8>, Vec<u8>)> = (0u32..300)
            .map(|i| {
                (
                    i.to_be_bytes().to_vec(),
                    format!("payload-{}-with-some-body", i).into_bytes(),
                )
            })
            .collect();
        let ops: Vec<BatchOp> = owned
            .iter()
            .map(|(k, v)| BatchOp::Put(k.as_slice(), v.as_slice()))
            .collect();
        col0.write_batch(&ops).unwrap();

        let after = col0.stats().unwrap();
        assert_eq!(after.entries, 300);
        assert!(
            after.page_size_bytes >= 4096,
            "page size should be at least 4 KiB, got {}",
            after.page_size_bytes
        );
        assert!(
            after.leaf_pages >= 1,
            "at least one leaf page should be allocated for 300 entries"
        );
        assert!(after.bytes_used > 0);
        // Sanity: bytes_used = (branch + leaf + overflow) * page_size.
        let expected_bytes = (after.branch_pages
            + after.leaf_pages
            + after.overflow_pages) as u64
            * after.page_size_bytes as u64;
        assert_eq!(after.bytes_used, expected_bytes);
    }

    /// `write_batch`: empty batch is a no-op that returns `Ok(())`
    /// without touching the DB. Verifies the callers-with-empty-filter
    /// case doesn't accidentally create a spurious txn.
    #[test]
    fn write_batch_empty_is_noop() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_batch_empty").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);
        // Populate one value to prove the empty batch doesn't disturb it.
        col0.put(b"unrelated", b"kept").unwrap();
        col0.write_batch(&[]).unwrap();
        assert_eq!(
            col0.get(b"unrelated").unwrap().as_deref(),
            Some(&b"kept"[..])
        );
    }

    /// `write_batch`: a mix of puts and deletes applies in order and
    /// atomically. In particular:
    ///   - later writes to the same key win (`[Put(k, v1), Put(k, v2)]`
    ///     → stored `v2`),
    ///   - a delete after a put erases (`[Put(k, v), Delete(k)]` → k
    ///     absent),
    ///   - a put after a delete resurrects (`[Delete(k), Put(k, v)]`
    ///     → stored `v`).
    #[test]
    fn write_batch_ordering() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_batch_order").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);

        col0.put(b"pre-existing", b"prev").unwrap();

        col0.write_batch(&[
            BatchOp::Put(b"a", b"1"),
            BatchOp::Put(b"a", b"2"),
            BatchOp::Put(b"b", b"one"),
            BatchOp::Delete(b"b"),
            BatchOp::Delete(b"c"), // absent — silent success
            BatchOp::Delete(b"pre-existing"),
            BatchOp::Put(b"pre-existing", b"resurrected"),
        ])
        .unwrap();

        assert_eq!(col0.get(b"a").unwrap().as_deref(), Some(&b"2"[..]));
        assert!(col0.get(b"b").unwrap().is_none());
        assert!(col0.get(b"c").unwrap().is_none());
        assert_eq!(
            col0.get(b"pre-existing").unwrap().as_deref(),
            Some(&b"resurrected"[..])
        );
    }

    /// `write_batch`: many puts in one call produce the same final
    /// state as the same puts issued one-by-one. This is the operational
    /// substitution the executor will make in Phase 2 — flush thousands
    /// of state modifications per epoch in a single MDBX txn instead of
    /// one txn per key — so the equivalence must be exact.
    #[test]
    fn write_batch_matches_individual_puts() {
        let dir_a = tempfile::Builder::new().prefix("mdbx_ind").tempdir().unwrap();
        let dir_b = tempfile::Builder::new().prefix("mdbx_bat").tempdir().unwrap();
        let ind = KvdbMdbx::with_column(
            MdbxEnv::open(dir_a.path()).unwrap(),
            0,
        );
        let bat = KvdbMdbx::with_column(
            MdbxEnv::open(dir_b.path()).unwrap(),
            0,
        );

        // Same 200-key workload driven two ways.
        let keys: Vec<[u8; 4]> =
            (0u32..200).map(|i| i.to_be_bytes()).collect();
        let values: Vec<Vec<u8>> = (0u32..200)
            .map(|i| format!("val-{}", i).into_bytes())
            .collect();

        for (k, v) in keys.iter().zip(values.iter()) {
            ind.put(k, v).unwrap();
        }

        let ops: Vec<BatchOp> = keys
            .iter()
            .zip(values.iter())
            .map(|(k, v)| BatchOp::Put(k.as_slice(), v.as_slice()))
            .collect();
        bat.write_batch(&ops).unwrap();

        // Full-column scans must be identical.
        let scan_ind = ind.iter_range_owned(b"", None).unwrap();
        let scan_bat = bat.iter_range_owned(b"", None).unwrap();
        assert_eq!(
            scan_ind, scan_bat,
            "batched writes produced a different final state than individual puts"
        );
    }

    /// Fuzz-style parity test. Runs a deterministic randomized workload
    /// of put/delete/get/range_scan against both `KvdbMdbx` and an
    /// in-memory `BTreeMap` reference. After every op, MDBX's observable
    /// state must match the map byte-for-byte:
    ///   - `get(k)` returns the same value (or the same absence)
    ///   - `iter_range_owned(lo, hi)` returns the same (k, v) sequence
    ///     in the same order
    ///
    /// The reference `BTreeMap` is the semantic definition of what a
    /// KV store with ordered range scan should do — matching it means
    /// MDBX is a drop-in replacement for anything sitting behind the
    /// `KeyValueDbTraitRead` + `iter_range_owned` surface. This is the
    /// Phase 1 feature-parity gate: with it green, Phase 2 can start
    /// swapping ParityDB tables to MDBX without worrying about a KV-
    /// semantic mismatch at the swap boundary.
    ///
    /// Deterministic seed so failures are reproducible without an RNG
    /// dance. Workload sized to exercise range scans across a mix of
    /// present/absent keys and covers all three interleavings
    /// (insert-scan, delete-scan, scan-through-mutation-window).
    #[test]
    fn parity_against_btreemap_reference() {
        use std::collections::BTreeMap;

        // Tiny linear-congruential PRNG. Deterministic, dependency-free,
        // good enough to shake out edge cases without pulling `rand`
        // into a test-only path.
        struct Lcg(u64);
        impl Lcg {
            fn next_u32(&mut self) -> u32 {
                // Numerical Recipes constants (Park & Miller variant).
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 32) as u32
            }
            fn key(&mut self, keyspace_size: u32) -> [u8; 4] {
                (self.next_u32() % keyspace_size).to_be_bytes()
            }
            fn value(&mut self) -> Vec<u8> {
                // 8..40 random bytes.
                let len = 8 + (self.next_u32() % 32) as usize;
                (0..len)
                    .map(|_| (self.next_u32() & 0xff) as u8)
                    .collect()
            }
        }

        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_parity").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let mdbx = KvdbMdbx::with_column(env, 0);
        let mut reference: BTreeMap<Vec<u8>, Vec<u8>> =
            BTreeMap::new();

        let mut rng = Lcg(0xC0FFEE_C0FFEE);
        // Small keyspace (256) forces frequent collisions so both
        // "overwrite existing" and "delete existing" get exercised.
        // 5000 ops is enough to bury regressions but stays under 1s.
        const KEYSPACE: u32 = 256;
        const OPS: u32 = 5000;

        for _ in 0..OPS {
            // Op mix: 50% put, 20% get, 15% delete, 15% range_scan.
            let op = rng.next_u32() % 100;
            if op < 50 {
                // put
                let k = rng.key(KEYSPACE);
                let v = rng.value();
                mdbx.put(&k, &v).unwrap();
                reference.insert(k.to_vec(), v);
            } else if op < 70 {
                // get — same result on both sides.
                let k = rng.key(KEYSPACE);
                let mdbx_val: Option<Box<[u8]>> =
                    mdbx.get(&k).unwrap();
                let ref_val: Option<&Vec<u8>> = reference.get(&k[..]);
                match (mdbx_val, ref_val) {
                    (Some(m), Some(r)) => {
                        assert_eq!(&*m, r.as_slice(), "get mismatch at key {:?}", k);
                    }
                    (None, None) => {}
                    (m, r) => panic!(
                        "get presence mismatch at {:?}: mdbx={:?} ref={:?}",
                        k, m, r
                    ),
                }
            } else if op < 85 {
                // delete — remove from both, don't care about the
                // return value (both backends return None for us).
                let k = rng.key(KEYSPACE);
                mdbx.delete(&k).unwrap();
                reference.remove(&k[..]);
            } else {
                // range_scan — pick a lower/upper bound, compare the
                // full ordered sequence of (k, v) pairs.
                let lo = rng.key(KEYSPACE);
                let hi = rng.key(KEYSPACE);
                let (lo_key, hi_key) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                let mdbx_scan: Vec<(Vec<u8>, Vec<u8>)> = mdbx
                    .iter_range_owned(&lo_key, Some(&hi_key))
                    .unwrap()
                    .into_iter()
                    .map(|(k, v)| (k.into_vec(), v.into_vec()))
                    .collect();
                let ref_scan: Vec<(Vec<u8>, Vec<u8>)> = reference
                    .range(lo_key.to_vec()..hi_key.to_vec())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(
                    mdbx_scan.len(),
                    ref_scan.len(),
                    "range size mismatch on [{:?}, {:?}): mdbx={} ref={}",
                    lo_key,
                    hi_key,
                    mdbx_scan.len(),
                    ref_scan.len(),
                );
                for (m, r) in mdbx_scan.iter().zip(ref_scan.iter()) {
                    assert_eq!(
                        m, r,
                        "range item mismatch on [{:?}, {:?})",
                        lo_key, hi_key
                    );
                }
            }
        }

        // Sanity check the final full-column scan matches the reference
        // exactly. If the per-op checks above pass, this is a
        // belt-and-suspenders end state assertion.
        let final_scan: Vec<(Vec<u8>, Vec<u8>)> = mdbx
            .iter_range_owned(b"", None)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.into_vec(), v.into_vec()))
            .collect();
        let ref_scan: Vec<(Vec<u8>, Vec<u8>)> = reference
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(final_scan, ref_scan, "final full-scan divergence");
    }

    /// Iterator sees a consistent MVCC snapshot: writes committed
    /// concurrently (from a fresh txn) after the range scan begins are
    /// not observed. The libmdbx read txn holds the snapshot open for
    /// the iterator's lifetime; the owned `Vec<>` return type is built
    /// from that snapshot.
    #[test]
    fn iter_range_owned_snapshot_isolation() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_iter_iso").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);

        col0.put(b"a", b"1").unwrap();
        col0.put(b"b", b"2").unwrap();

        // First scan captures the initial two entries.
        let snap1 = col0.iter_range_owned(b"", None).unwrap();
        assert_eq!(snap1.len(), 2);

        // Concurrent writer inserts a third entry.
        col0.put(b"c", b"3").unwrap();

        // Snap1 was already materialized — still 2 entries.
        assert_eq!(snap1.len(), 2);

        // A fresh scan sees the new entry.
        let snap2 = col0.iter_range_owned(b"", None).unwrap();
        assert_eq!(snap2.len(), 3);
    }

    /// Batched transaction commits atomically. Mid-batch reads through
    /// the parent handle see the *pre-commit* state; only after
    /// `commit` does the parent see the new values.
    #[test]
    fn transaction_commits_atomically() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_txn_smoke").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col0 = KvdbMdbx::with_column(env, 0);

        // Seed one value via the non-transactional path.
        col0.put(b"keep", b"original").unwrap();

        let mut txn = col0.start_transaction(false).unwrap();
        KeyValueDbTraitSingleWriter::put(&mut txn, b"keep", b"changed")
            .unwrap();
        KeyValueDbTraitSingleWriter::put(&mut txn, b"new", b"value")
            .unwrap();
        KeyValueDbTraitSingleWriter::delete(&mut txn, b"missing").unwrap();
        // Pre-commit: parent handle still sees the original value.
        assert_eq!(
            col0.get(b"keep").unwrap().as_deref(),
            Some(&b"original"[..])
        );
        assert!(col0.get(b"new").unwrap().is_none());

        let as_any: &dyn Any = &col0;
        txn.commit(as_any).unwrap();

        // Post-commit: parent sees the updated state.
        assert_eq!(
            col0.get(b"keep").unwrap().as_deref(),
            Some(&b"changed"[..])
        );
        assert_eq!(
            col0.get(b"new").unwrap().as_deref(),
            Some(&b"value"[..])
        );
    }

    // -------------------------- 5c pre-work --------------------------

    /// `open_with_geometry` rejects zero growth step and inverted
    /// `initial > max`. These are caller mistakes, not runtime
    /// conditions; error early instead of letting libmdbx choke.
    #[test]
    fn open_with_geometry_rejects_bad_sizes() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_geom_bad").tempdir().unwrap();
        // zero growth step
        assert!(MdbxEnv::open_with_geometry(
            dir.path(),
            1 << 20,
            1 << 30,
            0,
        )
        .is_err());
        // initial > max
        assert!(MdbxEnv::open_with_geometry(
            dir.path(),
            1 << 30,
            1 << 20,
            1 << 20,
        )
        .is_err());
    }

    /// Happy-path open + write + close under a growth-enabled
    /// geometry. Verifies the env starts smaller than max and
    /// accepts normal put/get traffic.
    #[test]
    fn open_with_geometry_round_trip() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_mdbx_geom_ok").tempdir().unwrap();
        let env = MdbxEnv::open_with_geometry(
            dir.path(),
            8 * 1024 * 1024, // 8 MiB initial
            64 * 1024 * 1024, // 64 MiB max
            4 * 1024 * 1024, // 4 MiB step
        )
        .unwrap();
        let col = KvdbMdbx::with_column(env, 0);
        col.put(b"k", b"v").unwrap();
        assert_eq!(col.get(b"k").unwrap().as_deref(), Some(&b"v"[..]));
    }

    /// The fleet case of 2026-11-25: an env created with a pinned map
    /// fills up (MDBX_MAP_FULL), then is reopened with a growth-enabled
    /// geometry whose ceiling is higher and an initial size smaller
    /// than the existing file. The old data must survive and new
    /// writes must succeed.
    #[test]
    fn full_pinned_env_reopens_with_growth() {
        let dir = tempfile::Builder::new()
            .prefix("kvdb_mdbx_pinned_to_growth")
            .tempdir()
            .unwrap();
        let value = vec![7u8; 4096];
        let mut written = 0u32;
        {
            let env =
                MdbxEnv::open_with_map_size(dir.path(), 16 * 1024 * 1024)
                    .unwrap();
            let col = KvdbMdbx::with_column(env, 0);
            loop {
                match col.put(&written.to_be_bytes(), &value) {
                    Ok(_) => written += 1,
                    Err(e) => {
                        assert!(
                            format!("{:?}", e).contains("MAP_FULL"),
                            "unexpected error: {:?}",
                            e
                        );
                        break;
                    }
                }
                assert!(written < 100_000, "pinned map never filled");
            }
        }
        assert!(written > 100);
        let env = MdbxEnv::open_with_geometry(
            dir.path(),
            4 * 1024 * 1024,   // initial below the existing file size
            256 * 1024 * 1024, // higher ceiling
            4 * 1024 * 1024,
        )
        .unwrap();
        assert!(
            env.db.info().unwrap().map_size() >= 240 * 1024 * 1024,
            "growth geometry not applied on reopen"
        );
        let col = KvdbMdbx::with_column(env, 0);
        for i in [0u32, written / 2, written - 1] {
            assert_eq!(col.get(&i.to_be_bytes()).unwrap().as_deref(), Some(&value[..]));
        }
        for i in written..written * 3 {
            col.put(&i.to_be_bytes(), &value).unwrap();
        }
        assert_eq!(
            col.get(&(written * 3 - 1).to_be_bytes()).unwrap().as_deref(),
            Some(&value[..])
        );
    }

    /// `first_in_range` on an empty column returns `None` without
    /// materializing any keys. `NotFound` on the column open path
    /// (no writes yet) is handled explicitly.
    #[test]
    fn first_in_range_empty() {
        let dir =
            tempfile::Builder::new().prefix("kvdb_first_empty").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col = KvdbMdbx::with_column(env, 3);
        assert_eq!(col.first_in_range(b"", None).unwrap(), None);
    }

    /// After some writes, `first_in_range` returns the smallest
    /// key ≥ `lower` and stops. Verifies (a) the seek finds the
    /// right position, (b) it stops at the first hit (unlike
    /// `iter_range_owned`), (c) `upper_bound_excl` is respected.
    #[test]
    fn first_in_range_returns_first_hit() {
        let dir = tempfile::Builder::new().prefix("kvdb_first_hit").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col = KvdbMdbx::with_column(env, 5);
        for i in 0u8..8 {
            col.put(&[i], &[i * 10]).unwrap();
        }
        // Seek from 3 → returns 3.
        let (k, v) = col.first_in_range(&[3], None).unwrap().unwrap();
        assert_eq!(&*k, &[3]);
        assert_eq!(&*v, &[30]);
        // Upper bound clips: seek from 6 with upper=6 → empty.
        assert_eq!(
            col.first_in_range(&[6], Some(&[6])).unwrap(),
            None
        );
        // Seek from 6 with upper=7 → returns 6.
        let (k, _) =
            col.first_in_range(&[6], Some(&[7])).unwrap().unwrap();
        assert_eq!(&*k, &[6]);
    }

    /// `delete_range_chunked` deletes the whole range in multiple
    /// txns bounded by `chunk_size_keys`. Verifies (a) all target
    /// keys are gone, (b) keys outside the range are untouched,
    /// (c) chunk boundary bookkeeping doesn't skip or double-count.
    #[test]
    fn delete_range_chunked_purges_range() {
        let dir = tempfile::Builder::new().prefix("kvdb_del_chunk").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col = KvdbMdbx::with_column(env, 7);
        // Layout: keys 0x00..0x20 in-range, keys 0x40..0x50 out-of-range.
        for i in 0u8..0x20 {
            col.put(&[i], &[i]).unwrap();
        }
        for i in 0x40u8..0x50 {
            col.put(&[i], &[i]).unwrap();
        }
        // chunk_size=5 forces ~7 chunks for the 32-key range.
        let n = col
            .delete_range_chunked(&[0x00], Some(&[0x20]), 5)
            .unwrap();
        assert_eq!(n, 0x20);
        // Everything in-range is gone.
        for i in 0u8..0x20 {
            assert!(col.get(&[i]).unwrap().is_none(), "kept key {:x}", i);
        }
        // Everything out-of-range survived.
        for i in 0x40u8..0x50 {
            assert_eq!(col.get(&[i]).unwrap().as_deref(), Some(&[i][..]));
        }
    }

    /// `delete_range_chunked` rejects `chunk_size_keys == 0` up
    /// front instead of looping forever.
    #[test]
    fn delete_range_chunked_rejects_zero_chunk() {
        let dir = tempfile::Builder::new().prefix("kvdb_del_bad").tempdir().unwrap();
        let env = MdbxEnv::open(dir.path()).unwrap();
        let col = KvdbMdbx::with_column(env, 9);
        col.put(b"k", b"v").unwrap();
        assert!(col
            .delete_range_chunked(b"", None, 0)
            .is_err());
    }
}
