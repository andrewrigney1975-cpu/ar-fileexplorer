//! Live index updates: one ReadDirectoryChangesW watcher per root, coalesced and applied every
//! FLUSH_INTERVAL.
//!
//! Improvements over the C# FileSystemWatcher version:
//! - a buffer overflow (or a pending-change backlog past MAX_PENDING) triggers an incremental
//!   rescan of that root, instead of silently dropping changes until the next 24h rescan;
//! - a directory created or renamed into place gets its subtree walked, instead of only the
//!   directory row itself appearing (its children used to stay missing until the next rescan);
//! - deletes are index range deletes, not a LIKE that scanned the whole table per event.

use crate::db::Roots;
use crate::engine::{Engine, ScanKind};
use crate::excl::fold;
use crate::walk::{self, Progress, Row, WalkMsg, WalkOptions};
use crossbeam_channel::bounded;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE};

const FLUSH_INTERVAL: Duration = Duration::from_millis(1500);
const MAX_PENDING: usize = 50_000;
const OVERFLOW_RESCAN_DEBOUNCE: Duration = Duration::from_secs(30);
const LOCAL_BUFFER: u32 = 512 * 1024;
const NETWORK_BUFFER: u32 = 64 * 1024; // the SMB protocol limit

#[derive(Default, Clone, Copy)]
struct Change {
    delete: bool,
    upsert: bool,
    /// Created or renamed into place: if it turns out to be a directory, walk its subtree.
    walk_subtree: bool,
}

struct WatcherHandle {
    stop_event: usize, // HANDLE, stored as usize to be Send
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
pub struct WatchManager {
    watchers: Mutex<HashMap<String, WatcherHandle>>,
    pending: Mutex<HashMap<String, Change>>,
    overflowed: Mutex<HashSet<String>>,
    last_overflow_rescan: Mutex<Option<Instant>>,
}

impl WatchManager {
    pub fn sync_roots(&self, engine: Arc<Engine>, roots: &[String]) {
        let mut watchers = self.watchers.lock().unwrap();
        let wanted: HashSet<String> = roots.iter().map(|r| fold(r)).collect();

        let stale: Vec<String> = watchers.keys().filter(|k| !wanted.contains(&fold(k))).cloned().collect();
        for key in stale {
            if let Some(w) = watchers.remove(&key) {
                stop_watcher(w);
            }
        }

        for root in roots {
            if watchers.keys().any(|k| fold(k) == fold(root)) {
                continue;
            }
            let stop = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if stop.is_null() {
                continue;
            }
            let stop_usize = stop as usize;
            let root_owned = root.clone();
            let eng = engine.clone();
            let thread = std::thread::Builder::new()
                .name("fe-watch".into())
                .spawn(move || watch_root(&eng, &root_owned, stop_usize as HANDLE))
                .ok();
            watchers.insert(root.clone(), WatcherHandle { stop_event: stop_usize, thread });
        }
    }

    pub fn stop_all(&self) {
        let mut watchers = self.watchers.lock().unwrap();
        for (_, w) in watchers.drain() {
            stop_watcher(w);
        }
    }

    fn record(&self, engine: &Engine, root: &str, path: String, f: impl FnOnce(&mut Change)) {
        let excl = engine.exclusions();
        if excl.is_excluded(&path) {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        if pending.len() >= MAX_PENDING && !pending.contains_key(&path) {
            // Too much churn to track one by one - let an incremental rescan reconcile.
            self.overflowed.lock().unwrap().insert(root.to_string());
            return;
        }
        f(pending.entry(path).or_default());
    }

    fn mark_overflow(&self, root: &str) {
        self.overflowed.lock().unwrap().insert(root.to_string());
    }

    pub fn start_flusher(engine: Arc<Engine>) {
        std::thread::Builder::new()
            .name("fe-watch-flush".into())
            .spawn(move || loop {
                std::thread::sleep(FLUSH_INTERVAL);
                if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flush(&engine))) {
                    crate::log(&format!("watch flush panicked: {e:?}"));
                }
            })
            .expect("spawn flusher");
    }
}

fn stop_watcher(mut w: WatcherHandle) {
    unsafe { SetEvent(w.stop_event as HANDLE) };
    if let Some(t) = w.thread.take() {
        let _ = t.join();
    }
    unsafe { CloseHandle(w.stop_event as HANDLE) };
}

/// Longest configured root that contains `path` (on a path-segment boundary).
fn owning_root(roots: &[String], path: &str) -> Option<usize> {
    let lp = fold(path);
    roots
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            let lr = fold(r.trim_end_matches('\\'));
            lp == lr || (lp.starts_with(&lr) && lp.as_bytes().get(lr.len()) == Some(&b'\\'))
        })
        .max_by_key(|(_, r)| r.len())
        .map(|(i, _)| i)
}

fn flush(engine: &Arc<Engine>) {
    let wm = &engine.watch;

    // A bulk rebuild is about to replace the whole table: hold changes until it has swapped in.
    if engine.bulk_active.load(Ordering::SeqCst) {
        return;
    }

    let overflowed: Vec<String> = wm.overflowed.lock().unwrap().drain().collect();
    if !overflowed.is_empty() {
        let mut last = wm.last_overflow_rescan.lock().unwrap();
        let due = last.map_or(true, |t| t.elapsed() >= OVERFLOW_RESCAN_DEBOUNCE);
        if due && !engine.is_scan_running() {
            *last = Some(Instant::now());
            crate::log(&format!("watcher overflow on {overflowed:?} - incremental rescan"));
            engine.start_scan(ScanKind::Roots(overflowed));
        } else {
            // Try again on a later tick.
            wm.overflowed.lock().unwrap().extend(overflowed);
        }
    }

    let changes: Vec<(String, Change)> = wm.pending.lock().unwrap().drain().collect();
    if changes.is_empty() {
        return;
    }

    let roots = engine.roots.read().unwrap().clone();
    let tags: Roots = Arc::new(roots.iter().map(|r| Arc::from(r.as_str())).collect());
    let excl = engine.exclusions();

    let mut deletes = Vec::new();
    let mut upserts = Vec::new();
    let mut subtrees: Vec<(String, u16)> = Vec::new();
    let mut hidden_dirs: HashMap<String, bool> = HashMap::new();

    for (path, change) in changes {
        if change.delete {
            deletes.push(path.clone());
        }
        if !change.upsert {
            continue;
        }
        let Some(root) = owning_root(&roots, &path) else { continue };
        let Some((attrs, size, mtime)) = walk::stat(&path) else { continue };
        if walk::is_hidden_or_system(attrs) || under_hidden_dir(&path, &roots[root], &mut hidden_dirs) {
            continue;
        }
        let is_dir = walk::is_directory(attrs);
        let dir: Arc<str> = Arc::from(walk::directory_name(&path).unwrap_or(&path));
        let name = walk::file_name(&path).to_string();
        if is_dir && change.walk_subtree && !walk::is_reparse(attrs) {
            subtrees.push((path.clone(), root as u16));
        }
        upserts.push(Row::new(path, &name, dir, is_dir, if is_dir { 0 } else { size }, mtime + walk::FILETIME_TO_DOTNET_TICKS, root as u16));
    }

    if !subtrees.is_empty() {
        let (tx, rx) = bounded::<WalkMsg>(64);
        walk::spawn_walk(
            subtrees,
            WalkOptions { threads: 2, dir_timeout: Duration::from_secs(60) },
            excl,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Progress::default()),
            tx,
        );
        for msg in rx.iter() {
            match msg {
                WalkMsg::Rows(rows) => upserts.extend(rows),
                WalkMsg::Failed(_) => {}
                WalkMsg::Done => break,
            }
        }
    }

    engine.apply_watcher(deletes, upserts, tags);
}

/// True if any folder between `root` (exclusive) and `path` (exclusive) is hidden or system.
/// The walk never enters such folders (e.g. %USERPROFILE%\AppData), so the watcher must not add
/// rows from inside them either - the old C# watcher did, and the next rescan removed them again.
fn under_hidden_dir(path: &str, root: &str, cache: &mut HashMap<String, bool>) -> bool {
    let root_len = root.trim_end_matches('\\').len();
    let mut dir = walk::directory_name(path);
    while let Some(d) = dir {
        if d.trim_end_matches('\\').len() <= root_len {
            return false;
        }
        let hidden = *cache
            .entry(d.to_string())
            .or_insert_with(|| walk::stat(d).is_some_and(|(a, _, _)| walk::is_hidden_or_system(a)));
        if hidden {
            return true;
        }
        dir = walk::directory_name(d);
    }
    false
}

fn watch_root(engine: &Arc<Engine>, root: &str, stop: HANDLE) {
    let wide = walk::to_long_wide(root);
    let dir = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if dir == INVALID_HANDLE_VALUE {
        crate::log(&format!("watch: cannot open '{root}': {}", std::io::Error::last_os_error()));
        return;
    }
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };

    let mut buf_len = if walk::is_network(root) { NETWORK_BUFFER } else { LOCAL_BUFFER };
    let mut buf = vec![0u64; buf_len as usize / 8];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
    let wm = &engine.watch;

    loop {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        unsafe { ResetEvent(event) };
        let ok = unsafe { ReadDirectoryChangesW(dir, buf.as_mut_ptr().cast(), buf_len, 1, filter, std::ptr::null_mut(), &mut ov, None) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_INVALID_PARAMETER && buf_len > NETWORK_BUFFER {
                // Some filesystems/redirectors refuse buffers above 64 KB.
                buf_len = NETWORK_BUFFER;
                buf = vec![0u64; buf_len as usize / 8];
                continue;
            }
            crate::log(&format!("watch: ReadDirectoryChangesW failed on '{root}': error {err}"));
            break;
        }

        let handles = [event, stop];
        let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        let mut bytes = 0u32;
        if w != WAIT_OBJECT_0 {
            unsafe {
                CancelIoEx(dir, &ov);
                GetOverlappedResult(dir, &ov, &mut bytes, 1);
            }
            break;
        }

        if unsafe { GetOverlappedResult(dir, &ov, &mut bytes, 0) } == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_NOTIFY_ENUM_DIR {
                wm.mark_overflow(root);
                continue;
            }
            if err == ERROR_INVALID_PARAMETER && buf_len > NETWORK_BUFFER {
                // The redirector accepted the request but rejected the buffer size on completion.
                buf_len = NETWORK_BUFFER;
                buf = vec![0u64; buf_len as usize / 8];
                continue;
            }
            crate::log(&format!("watch: '{root}' stopped: error {err}"));
            break;
        }
        if bytes == 0 {
            // Buffer overflow: individual changes were lost.
            wm.mark_overflow(root);
            continue;
        }

        let base = buf.as_ptr() as *const u8;
        let name_offset = std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
        let mut offset = 0usize;
        loop {
            // SAFETY: the OS wrote a chain of DWORD-aligned FILE_NOTIFY_INFORMATION records into
            // the first `bytes` bytes of `buf`.
            let (next, action, rel) = unsafe {
                let p = base.add(offset) as *const FILE_NOTIFY_INFORMATION;
                let len = (*p).FileNameLength as usize / 2;
                let name = std::slice::from_raw_parts(base.add(offset + name_offset) as *const u16, len);
                ((*p).NextEntryOffset, (*p).Action, String::from_utf16_lossy(name))
            };
            let path = walk::child_path(root, &rel);

            match action {
                FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => wm.record(engine, root, path, |c| {
                    c.upsert = true;
                    c.walk_subtree = true;
                }),
                FILE_ACTION_MODIFIED => wm.record(engine, root, path, |c| c.upsert = true),
                FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => wm.record(engine, root, path, |c| {
                    c.delete = true;
                    c.upsert = false;
                    c.walk_subtree = false;
                }),
                _ => {}
            }

            if next == 0 {
                break;
            }
            offset += next as usize;
        }
    }

    unsafe {
        CloseHandle(event);
        CloseHandle(dir);
    }
}
