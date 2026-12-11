//! The indexing engine: owns the writer thread, runs scans (bulk rebuild or incremental diff) and
//! the per-root filesystem watchers. One instance per process, created by fe_open.

use crate::db::{self, Job, Roots};
use crate::excl::{ExclusionConfig, Exclusions};
use crate::walk::{self, Progress, Row, WalkMsg, WalkOptions};
use crate::watch::WatchManager;
use crossbeam_channel::{bounded, Sender};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const WRITE_BATCH: usize = 25_000;
const WRITER_QUEUE: usize = 32;
const DIR_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub enum ScanKind {
    /// Wipe-and-rebuild of every given root via the bulk-load path ("Rebuild now").
    Full(Vec<String>),
    /// Incremental: walk the given roots and write only what changed.
    Roots(Vec<String>),
    /// Incremental: one folder and its subtree, rows tagged with `root_tag`.
    Folder { folder: String, root_tag: String },
}

#[repr(i32)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ScanState {
    Running = 0,
    Completed = 1,
    Cancelled = 2,
    Failed = 3,
}

pub const PHASE_IDLE: i32 = 0;
pub const PHASE_WALKING: i32 = 1;
pub const PHASE_FINALIZING: i32 = 2;

#[derive(Default)]
pub struct Stats {
    pub scanning: AtomicBool,
    pub phase: AtomicI32,
    pub progress: RwLock<Arc<Progress>>,
    pub last_scan_utc_ticks: AtomicI64,
    pub scans_finished: AtomicU64,
    pub watcher_batches: AtomicU64,
    pub writer_busy: Arc<AtomicBool>,
}

struct ActiveScan {
    cancel: Arc<AtomicBool>,
}

pub struct Engine {
    pub db_path: String,
    pub writer: Sender<Job>,
    pub excl: RwLock<Arc<Exclusions>>,
    pub roots: RwLock<Vec<String>>,
    pub stats: Stats,
    /// Held for the whole duration of a scan: a newer request cancels the running one, then waits
    /// here for it to wind down - only ever one scan at a time.
    scan_lock: Mutex<()>,
    active: Mutex<Option<ActiveScan>>,
    results: Mutex<HashMap<i64, ScanState>>,
    next_id: AtomicI64,
    /// True while a bulk rebuild owns the table - the watcher holds its changes until the swap,
    /// since anything written to the old table then would be thrown away with it.
    pub bulk_active: AtomicBool,
    pub watch: WatchManager,
}

pub fn now_dotnet_ticks() -> i64 {
    let since_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // .NET ticks at the Unix epoch.
    621_355_968_000_000_000 + (since_unix.as_nanos() / 100) as i64
}

#[derive(Default)]
struct IdHasher(u64);
impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!()
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}
type IdMap<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;

fn path_key(path: &str) -> u64 {
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

fn fingerprint(is_dir: bool, size: i64, mtime: i64) -> u64 {
    let mut h = DefaultHasher::new();
    (is_dir, size, mtime).hash(&mut h);
    h.finish()
}

fn walk_threads(paths: &[String]) -> usize {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    // Network listings are round-trip bound, so more requests in flight is more throughput.
    if paths.iter().any(|p| p.starts_with(r"\\")) {
        24
    } else {
        cpus.clamp(4, 16)
    }
}

impl Engine {
    pub fn new(db_path: String) -> Result<Arc<Engine>, String> {
        {
            let conn = db::open(&db_path).map_err(|e| e.to_string())?;
            db::ensure_schema(&conn).map_err(|e| e.to_string())?;
        }

        let (tx, rx) = bounded(WRITER_QUEUE);
        let stats = Stats::default();
        let busy = stats.writer_busy.clone();
        let path = db_path.clone();
        std::thread::Builder::new()
            .name("fe-writer".into())
            .spawn(move || db::writer_loop(path, rx, busy))
            .map_err(|e| e.to_string())?;

        let engine = Arc::new(Engine {
            db_path,
            writer: tx,
            excl: RwLock::new(Arc::new(Exclusions::default())),
            roots: RwLock::new(Vec::new()),
            stats,
            scan_lock: Mutex::new(()),
            active: Mutex::new(None),
            results: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            bulk_active: AtomicBool::new(false),
            watch: WatchManager::default(),
        });

        WatchManager::start_flusher(engine.clone());
        Ok(engine)
    }

    pub fn set_exclusions(&self, cfg: &ExclusionConfig) {
        *self.excl.write().unwrap() = Arc::new(Exclusions::new(cfg));
    }

    pub fn exclusions(&self) -> Arc<Exclusions> {
        self.excl.read().unwrap().clone()
    }

    pub fn set_roots(self: &Arc<Self>, roots: Vec<String>) {
        *self.roots.write().unwrap() = roots.clone();
        self.watch.sync_roots(self.clone(), &roots);
    }

    pub fn is_scan_running(&self) -> bool {
        self.active.lock().unwrap().is_some()
    }

    pub fn scan_state(&self, id: i64) -> Option<ScanState> {
        self.results.lock().unwrap().get(&id).copied()
    }

    pub fn cancel_scan(&self) {
        if let Some(a) = &*self.active.lock().unwrap() {
            a.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Queues a scan, superseding (cancelling) any scan already running. Returns its id at once.
    pub fn start_scan(self: &Arc<Self>, kind: ScanKind) -> i64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.results.lock().unwrap().insert(id, ScanState::Running);
        self.cancel_scan();

        let engine = self.clone();
        std::thread::Builder::new()
            .name(format!("fe-scan-{id}"))
            .spawn(move || {
                let _guard = engine.scan_lock.lock().unwrap_or_else(|e| e.into_inner());
                let cancel = Arc::new(AtomicBool::new(false));
                {
                    let mut active = engine.active.lock().unwrap();
                    // A newer request may have queued behind us while we waited for the lock.
                    if engine.next_id.load(Ordering::SeqCst) - 1 != id {
                        engine.results.lock().unwrap().insert(id, ScanState::Cancelled);
                        return;
                    }
                    *active = Some(ActiveScan { cancel: cancel.clone() });
                }

                let progress = Arc::new(Progress::default());
                *engine.stats.progress.write().unwrap() = progress.clone();
                engine.stats.scanning.store(true, Ordering::SeqCst);
                engine.stats.phase.store(PHASE_WALKING, Ordering::SeqCst);

                let started = Instant::now();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.run_scan(&kind, &cancel, &progress)));
                let state = match result {
                    Ok(Ok(())) if cancel.load(Ordering::SeqCst) => ScanState::Cancelled,
                    Ok(Ok(())) => ScanState::Completed,
                    Ok(Err(e)) => {
                        crate::log(&format!("scan {id} failed: {e}"));
                        ScanState::Failed
                    }
                    Err(_) => {
                        crate::log(&format!("scan {id} panicked"));
                        ScanState::Failed
                    }
                };
                crate::log(&format!(
                    "scan {id} {kind:?}: {state:?} in {:.2}s, {} entries walked",
                    started.elapsed().as_secs_f64(),
                    progress.entries.load(Ordering::Relaxed)
                ));

                engine.bulk_active.store(false, Ordering::SeqCst);
                engine.stats.phase.store(PHASE_IDLE, Ordering::SeqCst);
                engine.stats.scanning.store(false, Ordering::SeqCst);
                *engine.active.lock().unwrap() = None;
                engine.results.lock().unwrap().insert(id, state);
                engine.stats.scans_finished.fetch_add(1, Ordering::SeqCst);
            })
            .expect("spawn scan thread");
        id
    }

    fn send(&self, job: Job) -> Result<(), String> {
        self.writer.send(job).map_err(|_| "writer thread is gone".to_string())
    }

    fn barrier(&self) -> Result<(), String> {
        let (tx, rx) = bounded(1);
        self.send(Job::Barrier(tx))?;
        rx.recv().map_err(|_| "writer thread is gone".to_string())
    }

    /// Runs a batch of SQL statements in one transaction on the writer thread and waits for it.
    pub fn exec(&self, stmts: Vec<(String, Vec<rusqlite::types::Value>)>) -> Result<usize, String> {
        let (tx, rx) = bounded(1);
        self.send(Job::Exec { stmts, reply: tx })?;
        rx.recv().map_err(|_| "writer thread is gone".to_string())?
    }

    fn run_scan(&self, kind: &ScanKind, cancel: &Arc<AtomicBool>, progress: &Arc<Progress>) -> Result<(), String> {
        match kind {
            ScanKind::Full(roots) => self.run_full(roots, cancel, progress),
            ScanKind::Roots(roots) => {
                let tags: Vec<Arc<str>> = roots.iter().map(|r| Arc::from(r.as_str())).collect();
                let starts: Vec<(String, u16)> = roots.iter().enumerate().map(|(i, r)| (r.clone(), i as u16)).collect();
                self.run_diff(Scope::Roots(roots.clone()), Arc::new(tags), starts, true, cancel, progress)
            }
            ScanKind::Folder { folder, root_tag } => {
                let tags = Arc::new(vec![Arc::from(root_tag.as_str())]);
                self.run_diff(Scope::Folder(folder.clone()), tags, vec![(folder.clone(), 0)], false, cancel, progress)
            }
        }
    }

    /// The row a root (or rescanned folder) itself gets, matching the C# shape: a configured root's
    /// Name is its full path; a folder's is its file name.
    fn top_row(path: &str, is_root: bool, root: u16) -> Option<Row> {
        let (attrs, _, mtime) = walk::stat(path)?;
        if !walk::is_directory(attrs) {
            return None;
        }
        let dir: Arc<str> = Arc::from(walk::directory_name(path).unwrap_or(path));
        let name = if is_root { path.to_string() } else { walk::file_name(path).to_string() };
        Some(Row::new(path.to_string(), &name, dir, true, 0, mtime + walk::FILETIME_TO_DOTNET_TICKS, root))
    }

    fn run_full(&self, roots: &[String], cancel: &Arc<AtomicBool>, progress: &Arc<Progress>) -> Result<(), String> {
        let generation = now_dotnet_ticks();
        let tags: Roots = Arc::new(roots.iter().map(|r| Arc::from(r.as_str())).collect());

        let mut top_rows = Vec::new();
        let mut starts = Vec::new();
        for (i, root) in roots.iter().enumerate() {
            match Self::top_row(root, true, i as u16) {
                Some(row) => {
                    top_rows.push(row);
                    starts.push((root.clone(), i as u16));
                }
                None => crate::log(&format!("full rebuild: root '{root}' is missing or unreadable - skipped")),
            }
        }

        self.bulk_active.store(true, Ordering::SeqCst);
        self.send(Job::BuildBegin)?;

        let (tx, rx) = bounded::<WalkMsg>(256);
        walk::spawn_walk(starts.clone(), WalkOptions { threads: walk_threads(roots), dir_timeout: DIR_TIMEOUT }, self.exclusions(), cancel.clone(), progress.clone(), tx);

        let mut batch = top_rows;
        for msg in rx.iter() {
            match msg {
                WalkMsg::Rows(rows) => {
                    if cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    batch.extend(rows);
                    if batch.len() >= WRITE_BATCH {
                        self.send(Job::BuildInsert { rows: std::mem::take(&mut batch), roots: tags.clone(), generation })?;
                    }
                }
                WalkMsg::Failed(_) => {}
                WalkMsg::Done => break,
            }
        }

        if cancel.load(Ordering::SeqCst) {
            self.send(Job::BuildAbort)?;
            return Ok(());
        }
        if !batch.is_empty() {
            self.send(Job::BuildInsert { rows: batch, roots: tags, generation })?;
        }

        self.stats.phase.store(PHASE_FINALIZING, Ordering::SeqCst);
        let (rtx, rrx) = bounded(1);
        self.send(Job::BuildFinish(rtx))?;
        rrx.recv().map_err(|_| "writer thread is gone".to_string())??;
        self.bulk_active.store(false, Ordering::SeqCst);

        self.finish_meta()
    }

    fn finish_meta(&self) -> Result<(), String> {
        let now = now_dotnet_ticks();
        self.send(Job::SetMeta("LastScanUtc".into(), now.to_string()))?;
        self.send(Job::Checkpoint { truncate: true })?;
        self.barrier()?;
        self.stats.last_scan_utc_ticks.store(now, Ordering::SeqCst);
        Ok(())
    }

    /// Incremental scan: load the rows currently indexed for the scope into a compact map
    /// (path hash -> rowid + metadata fingerprint), walk, and send the writer only inserts,
    /// updates and - once the walk has completed - deletes for whatever was not seen. A rescan of
    /// an unchanged tree writes nothing at all, where the C# version deleted and re-inserted every
    /// row.
    fn run_diff(&self, scope: Scope, tags: Roots, starts: Vec<(String, u16)>, is_root_scan: bool, cancel: &Arc<AtomicBool>, progress: &Arc<Progress>) -> Result<(), String> {
        let generation = now_dotnet_ticks();
        let mut existing = self.load_scope(&scope)?;
        let loaded = existing.len();

        let mut walk_starts = Vec::new();
        let mut inserts = Vec::new();
        let mut updates = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut unchanged = 0usize;

        let mut classify = |row: Row, inserts: &mut Vec<Row>, updates: &mut Vec<(i64, Row)>, unchanged: &mut usize| {
            match existing.remove(&path_key(&row.path)) {
                Some((_, fp)) if fp == fingerprint(row.is_dir, row.size, row.mtime_ticks) => *unchanged += 1,
                Some((rowid, _)) => updates.push((rowid, row)),
                None => inserts.push(row),
            }
        };

        for (path, root) in &starts {
            match Self::top_row(path, is_root_scan, *root) {
                Some(row) => {
                    classify(row, &mut inserts, &mut updates, &mut unchanged);
                    walk_starts.push((path.clone(), *root));
                }
                None => {
                    // Missing/disconnected root: keep its rows rather than deleting the lot.
                    crate::log(&format!("diff scan: '{path}' is missing or unreadable - its rows are kept"));
                    failed.push(path.clone());
                }
            }
        }

        let threads = walk_threads(&starts.iter().map(|s| s.0.clone()).collect::<Vec<_>>());
        let (tx, rx) = bounded::<WalkMsg>(256);
        walk::spawn_walk(walk_starts, WalkOptions { threads, dir_timeout: DIR_TIMEOUT }, self.exclusions(), cancel.clone(), progress.clone(), tx);

        for msg in rx.iter() {
            match msg {
                WalkMsg::Rows(rows) => {
                    if cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    for row in rows {
                        classify(row, &mut inserts, &mut updates, &mut unchanged);
                    }
                    if inserts.len() >= WRITE_BATCH {
                        self.send(Job::Upsert { rows: std::mem::take(&mut inserts), roots: tags.clone(), generation })?;
                    }
                    if updates.len() >= WRITE_BATCH {
                        self.send(Job::Update { rows: std::mem::take(&mut updates), roots: tags.clone(), generation })?;
                    }
                }
                WalkMsg::Failed(dir) => failed.push(dir),
                WalkMsg::Done => break,
            }
        }

        if cancel.load(Ordering::SeqCst) {
            // A partial walk can't tell "deleted" from "not reached yet" - write nothing more.
            return Ok(());
        }

        let (n_ins, n_upd) = (inserts.len(), updates.len());
        if !inserts.is_empty() {
            self.send(Job::Upsert { rows: inserts, roots: tags.clone(), generation })?;
        }
        if !updates.is_empty() {
            self.send(Job::Update { rows: updates, roots: tags.clone(), generation })?;
        }

        // Everything left in the map was not found on disk.
        self.stats.phase.store(PHASE_FINALIZING, Ordering::SeqCst);
        let mut gone: Vec<i64> = existing.values().map(|(rowid, _)| *rowid).collect();
        if !failed.is_empty() && !gone.is_empty() {
            gone = self.filter_out_failed(gone, &failed)?;
        }
        let n_del = gone.len();
        for chunk in gone.chunks(WRITE_BATCH) {
            self.send(Job::DeleteRowids(chunk.to_vec()))?;
        }

        crate::log(&format!(
            "diff scan: {loaded} indexed before, {unchanged} unchanged, {n_ins}+ inserted, {n_upd}+ updated, {n_del} deleted, {} unreadable dirs",
            failed.len()
        ));

        if is_root_scan {
            self.finish_meta()
        } else {
            self.send(Job::Checkpoint { truncate: true })?;
            self.barrier()
        }
    }

    fn load_scope(&self, scope: &Scope) -> Result<IdMap<(i64, u64)>, String> {
        let conn = db::open_read(&self.db_path).map_err(|e| e.to_string())?;
        let mut map: IdMap<(i64, u64)> = IdMap::default();
        let mut add = |rowid: i64, path: String, is_dir: i64, size: i64, mtime: i64| {
            map.insert(path_key(&path), (rowid, fingerprint(is_dir != 0, size, mtime)));
        };
        const COLS: &str = "SELECT rowid, Path, IsDirectory, SizeBytes, ModifiedTicks FROM Entries";
        let run = |sql: &str, args: Vec<String>, add: &mut dyn FnMut(i64, String, i64, i64, i64)| -> rusqlite::Result<()> {
            let mut st = conn.prepare(sql)?;
            let mut rows = st.query(rusqlite::params_from_iter(args.iter()))?;
            while let Some(r) = rows.next()? {
                add(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            }
            Ok(())
        };
        match scope {
            Scope::Roots(roots) => {
                for root in roots {
                    run(&format!("{COLS} WHERE RootPath = ?1"), vec![root.clone()], &mut add).map_err(|e| e.to_string())?;
                }
            }
            Scope::Folder(folder) => {
                let (a, b, c) = db::subtree_bounds(folder);
                run(&format!("{COLS} WHERE Path = ?1 OR (Path >= ?2 AND Path < ?3)"), vec![a, b, c], &mut add).map_err(|e| e.to_string())?;
            }
        }
        Ok(map)
    }

    /// Drops rowids that sit under a directory the walk could not read - not seeing them says
    /// nothing about whether they still exist.
    fn filter_out_failed(&self, rowids: Vec<i64>, failed: &[String]) -> Result<Vec<i64>, String> {
        let conn = db::open_read(&self.db_path).map_err(|e| e.to_string())?;
        let mut st = conn.prepare("SELECT Path FROM Entries WHERE rowid = ?1").map_err(|e| e.to_string())?;
        let failed_bounds: Vec<(String, String)> = failed.iter().map(|f| {
            let (a, b, _) = db::subtree_bounds(f);
            (a, b)
        }).collect();
        let mut keep = Vec::with_capacity(rowids.len());
        for id in rowids {
            let path: String = match st.query_row([id], |r| r.get(0)) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let under_failed = failed_bounds.iter().any(|(exact, prefix)| path == *exact || path.starts_with(prefix.as_str()));
            if !under_failed {
                keep.push(id);
            }
        }
        Ok(keep)
    }

    /// Writes watcher-resolved changes (deletes first, then upserts), generation -1.
    pub fn apply_watcher(&self, deletes: Vec<String>, upserts: Vec<Row>, tags: Roots) {
        if !deletes.is_empty() {
            let _ = self.send(Job::DeleteSubtrees(deletes));
        }
        for chunk in upserts.chunks(WRITE_BATCH) {
            let _ = self.send(Job::Upsert { rows: chunk.to_vec(), roots: tags.clone(), generation: -1 });
        }
        self.stats.watcher_batches.fetch_add(1, Ordering::Relaxed);
    }

    pub fn shutdown(&self) {
        self.cancel_scan();
        self.watch.stop_all();
    }
}

enum Scope {
    Roots(Vec<String>),
    Folder(String),
}
