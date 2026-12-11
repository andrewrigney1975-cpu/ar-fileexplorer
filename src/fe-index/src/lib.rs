//! fe_index - the native search-index engine behind SearchIndexService.
//!
//! C ABI, called from C# via P/Invoke. Strings cross the boundary as NUL-terminated UTF-16.
//! Every entry point catches panics: unwinding into .NET is undefined behaviour.
//!
//! Threads: one writer (sole owner of the write connection), one scan coordinator per scan plus
//! its walker workers, one watcher per root, one watcher flusher. C# never receives callbacks - it
//! polls fe_get_stats, which keeps all native threads out of the CLR.

pub mod db;
pub mod engine;
pub mod excl;
pub mod walk;
pub mod watch;

use engine::{Engine, ScanKind, ScanState};
use serde::Deserialize;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn log(msg: &str) {
    let line = format!("{} {}\n", engine::now_dotnet_ticks(), msg);
    if let Ok(mut guard) = LOG.lock() {
        if let Some(f) = guard.as_mut() {
            let _ = f.write_all(line.as_bytes());
            return;
        }
    }
    eprint!("{line}");
}

pub fn set_log_file(path: &str) {
    let _ = std::fs::metadata(path).map(|m| {
        if m.len() > 5 * 1024 * 1024 {
            let _ = std::fs::remove_file(path);
        }
    });
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        *LOG.lock().unwrap() = Some(f);
    }
}

fn set_error(msg: impl Into<String>) {
    let msg = msg.into();
    log(&format!("error: {msg}"));
    *LAST_ERROR.lock().unwrap() = msg;
}

/// # Safety
/// `p` must be null or a valid NUL-terminated UTF-16 string.
unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

/// Copies `s` into a caller buffer of `cap` u16s (NUL-terminated, truncated if needed); returns
/// the full length so the caller can retry with a bigger buffer.
unsafe fn to_buffer(s: &str, buf: *mut u16, cap: i32) -> i32 {
    let wide: Vec<u16> = s.encode_utf16().collect();
    if !buf.is_null() && cap > 0 {
        let n = wide.len().min(cap as usize - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), buf, n);
            *buf.add(n) = 0;
        }
    }
    wide.len() as i32
}

fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            set_error("panic in fe_index");
            fallback
        }
    }
}

fn engine() -> Option<&'static Arc<Engine>> {
    let e = ENGINE.get();
    if e.is_none() {
        set_error("fe_open has not been called");
    }
    e
}

/// Opens (creating/migrating as needed) the index database and starts the writer. Idempotent.
/// Returns 0 on success.
///
/// # Safety
/// Pointer arguments must be valid NUL-terminated UTF-16 strings (log_path may be null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_open(db_path: *const u16, log_path: *const u16) -> i32 {
    let db_path = unsafe { from_wide(db_path) };
    let log_path = unsafe { from_wide(log_path) };
    guard(-1, || {
        if !log_path.is_empty() {
            set_log_file(&log_path);
        }
        if ENGINE.get().is_some() {
            return 0;
        }
        match Engine::new(db_path) {
            Ok(e) => {
                let _ = ENGINE.set(e);
                log("engine opened");
                0
            }
            Err(e) => {
                set_error(e);
                -1
            }
        }
    })
}

/// JSON: {"appPrefixes":[..],"contains":[..],"segments":[..],"userExcluded":[..]}
///
/// # Safety
/// `json` must be a valid NUL-terminated UTF-16 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_set_exclusions(json: *const u16) -> i32 {
    let json = unsafe { from_wide(json) };
    guard(-1, || {
        let Some(e) = engine() else { return -1 };
        match serde_json::from_str::<excl::ExclusionConfig>(&json) {
            Ok(cfg) => {
                e.set_exclusions(&cfg);
                0
            }
            Err(err) => {
                set_error(format!("fe_set_exclusions: {err}"));
                -1
            }
        }
    })
}

/// JSON array of root paths. Starts watchers for new roots and stops removed ones.
///
/// # Safety
/// `json` must be a valid NUL-terminated UTF-16 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_set_roots(json: *const u16) -> i32 {
    let json = unsafe { from_wide(json) };
    guard(-1, || {
        let Some(e) = engine() else { return -1 };
        match serde_json::from_str::<Vec<String>>(&json) {
            Ok(roots) => {
                e.set_roots(roots);
                0
            }
            Err(err) => {
                set_error(format!("fe_set_roots: {err}"));
                -1
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanRequest {
    #[serde(default)]
    roots: Vec<String>,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    root_tag: String,
}

/// kind 0 = full bulk rebuild of `roots`, 1 = incremental rescan of `roots`, 2 = incremental
/// rescan of `folder` tagged `rootTag`. Supersedes any running scan. Returns the scan id (> 0),
/// or -1 on error.
///
/// # Safety
/// `json` must be a valid NUL-terminated UTF-16 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_scan(kind: i32, json: *const u16) -> i64 {
    let json = unsafe { from_wide(json) };
    guard(-1, || {
        let Some(e) = engine() else { return -1 };
        let req: ScanRequest = match serde_json::from_str(&json) {
            Ok(r) => r,
            Err(err) => {
                set_error(format!("fe_scan: {err}"));
                return -1;
            }
        };
        let kind = match kind {
            0 => ScanKind::Full(req.roots),
            1 => ScanKind::Roots(req.roots),
            2 => ScanKind::Folder { folder: req.folder, root_tag: req.root_tag },
            _ => {
                set_error(format!("fe_scan: unknown kind {kind}"));
                return -1;
            }
        };
        e.start_scan(kind)
    })
}

/// 0 running/queued, 1 completed, 2 cancelled/superseded, 3 failed, -1 unknown id.
#[unsafe(no_mangle)]
pub extern "C" fn fe_scan_status(id: i64) -> i32 {
    guard(-1, || match engine().and_then(|e| e.scan_state(id)) {
        Some(ScanState::Running) => 0,
        Some(ScanState::Completed) => 1,
        Some(ScanState::Cancelled) => 2,
        Some(ScanState::Failed) => 3,
        None => -1,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn fe_cancel_scan() {
    guard((), || {
        if let Some(e) = engine() {
            e.cancel_scan();
        }
    })
}

#[derive(Deserialize)]
struct ExecStatement {
    sql: String,
    #[serde(default)]
    params: Vec<serde_json::Value>,
}

/// Runs `[{"sql": "...", "params": [..]}, ...]` in one transaction on the writer thread and
/// blocks until done - so every write goes through the single writer. Returns rows changed, or -1.
///
/// # Safety
/// `json` must be a valid NUL-terminated UTF-16 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_exec(json: *const u16) -> i64 {
    let json = unsafe { from_wide(json) };
    guard(-1, || {
        let Some(e) = engine() else { return -1 };
        let stmts: Vec<ExecStatement> = match serde_json::from_str(&json) {
            Ok(s) => s,
            Err(err) => {
                set_error(format!("fe_exec: {err}"));
                return -1;
            }
        };
        use rusqlite::types::Value;
        let converted = stmts
            .into_iter()
            .map(|s| {
                let params = s
                    .params
                    .into_iter()
                    .map(|v| match v {
                        serde_json::Value::Null => Value::Null,
                        serde_json::Value::Bool(b) => Value::Integer(b as i64),
                        serde_json::Value::Number(n) => n.as_i64().map(Value::Integer).unwrap_or_else(|| Value::Real(n.as_f64().unwrap_or(0.0))),
                        serde_json::Value::String(s) => Value::Text(s),
                        other => Value::Text(other.to_string()),
                    })
                    .collect();
                (s.sql, params)
            })
            .collect();
        match e.exec(converted) {
            Ok(n) => n as i64,
            Err(err) => {
                set_error(format!("fe_exec: {err}"));
                -1
            }
        }
    })
}

#[repr(C)]
#[derive(Default)]
pub struct FeStats {
    pub is_scanning: i32,
    /// 0 idle, 1 walking, 2 finalizing (index build / deletes)
    pub phase: i32,
    pub entries_walked: i64,
    pub pending_writes: i32,
    pub writer_busy: i32,
    pub last_scan_utc_ticks: i64,
    pub scans_finished: i64,
    pub watcher_batches: i64,
}

/// # Safety
/// `out` must point to a writable FeStats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_get_stats(out: *mut FeStats) -> i32 {
    if out.is_null() {
        return -1;
    }
    let stats = guard(None, || {
        let e = ENGINE.get()?;
        let s = &e.stats;
        Some(FeStats {
            is_scanning: s.scanning.load(Ordering::Relaxed) as i32,
            phase: s.phase.load(Ordering::Relaxed),
            entries_walked: s.progress.read().unwrap().entries.load(Ordering::Relaxed) as i64,
            pending_writes: e.writer.len() as i32,
            writer_busy: s.writer_busy.load(Ordering::Relaxed) as i32,
            last_scan_utc_ticks: s.last_scan_utc_ticks.load(Ordering::Relaxed),
            scans_finished: s.scans_finished.load(Ordering::Relaxed) as i64,
            watcher_batches: s.watcher_batches.load(Ordering::Relaxed) as i64,
        })
    });
    match stats {
        Some(s) => {
            unsafe { *out = s };
            0
        }
        None => -1,
    }
}

/// The directory the walk is listing right now (empty when idle). Returns the full length.
///
/// # Safety
/// `buf` must be valid for `cap` u16 writes (or null with cap 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_current_path(buf: *mut u16, cap: i32) -> i32 {
    let path = guard(String::new(), || match ENGINE.get() {
        Some(e) if e.stats.scanning.load(Ordering::Relaxed) => e.stats.progress.read().unwrap().current_path.lock().unwrap().clone(),
        _ => String::new(),
    });
    unsafe { to_buffer(&path, buf, cap) }
}

/// # Safety
/// `buf` must be valid for `cap` u16 writes (or null with cap 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fe_last_error(buf: *mut u16, cap: i32) -> i32 {
    let msg = LAST_ERROR.lock().map(|m| m.clone()).unwrap_or_default();
    unsafe { to_buffer(&msg, buf, cap) }
}

/// Stops watchers and cancels any scan. The writer drains on its own.
#[unsafe(no_mangle)]
pub extern "C" fn fe_shutdown() {
    guard((), || {
        if let Some(e) = ENGINE.get() {
            e.shutdown();
        }
    })
}
