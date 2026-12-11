//! Parallel directory walker.
//!
//! Replaces SearchIndexService.ScanDirectory. The old walk paid, for every single entry, a
//! thread-pool hop (TryRunWithTimeout) plus two extra metadata syscalls (File.GetAttributes +
//! FileInfo) for data the directory listing had already returned - on an SMB root each of those is
//! a network round trip. Here one GetFileInformationByHandleEx(FileFullDirectoryInfo) call returns
//! a 64 KB buffer of entries complete with attributes, size and mtime, and N workers walk
//! different directories at once.
//!
//! Hung-I/O protection moves from per entry to per directory: a watchdog cancels a listing that
//! runs past the timeout (CancelSynchronousIo) and, if the driver ignores that, abandons the worker
//! so the walk can still finish.

use crate::excl::{fold, Exclusions};
use crossbeam_channel::Sender;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};

/// FILETIME (100ns since 1601) -> .NET DateTime.Ticks (100ns since 0001).
pub const FILETIME_TO_DOTNET_TICKS: i64 = 504_911_232_000_000_000;

const LIST_BUFFER_BYTES: usize = 64 * 1024; // SMB servers cap a single query near 64 KB.

/// One index row. `name` is a suffix of `path` (saves an allocation per entry); `dir` is shared by
/// every child of the same directory.
#[derive(Clone, Debug)]
pub struct Row {
    pub path: String,
    pub name_off: u32,
    pub dir: Arc<str>,
    pub is_dir: bool,
    pub size: i64,
    pub mtime_ticks: i64,
    pub root: u16,
}

impl Row {
    pub fn name(&self) -> &str {
        &self.path[self.name_off as usize..]
    }

    /// `name` must be a suffix of `path` (for a root row C# uses the whole root path as the Name,
    /// which trivially is).
    pub fn new(path: String, name: &str, dir: Arc<str>, is_dir: bool, size: i64, mtime_ticks: i64, root: u16) -> Row {
        assert!(path.ends_with(name));
        let name_off = (path.len() - name.len()) as u32;
        Row { path, name_off, dir, is_dir, size, mtime_ticks, root }
    }
}

pub struct RawEntry {
    pub name: String,
    pub attrs: u32,
    pub size: i64,
    pub mtime: i64,
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// \\?\ form so paths past MAX_PATH work, matching .NET's own long-path support.
pub fn to_long_wide(path: &str) -> Vec<u16> {
    let p = path.replace('/', "\\");
    let long = if p.starts_with(r"\\?\") {
        p
    } else if let Some(unc) = p.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{p}")
    };
    to_wide(&long)
}

pub fn child_path(dir: &str, name: &str) -> String {
    let mut s = String::with_capacity(dir.len() + 1 + name.len());
    s.push_str(dir);
    if !dir.ends_with('\\') {
        s.push('\\');
    }
    s.push_str(name);
    s
}

/// True for UNC paths and mapped network drive letters (Z:\ -> \\server\share). Network
/// listings are round-trip bound (so they want more requests in flight) and SMB refuses change
/// notification buffers over 64 KB.
pub fn is_network(path: &str) -> bool {
    if path.starts_with(r"\\") {
        return true;
    }
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        let root = to_wide(&format!("{}:\\", b[0] as char));
        return unsafe { GetDriveTypeW(root.as_ptr()) } == 4; // DRIVE_REMOTE
    }
    false
}

/// Path.GetDirectoryName, for the shapes of path this app indexes.
pub fn directory_name(path: &str) -> Option<&str> {
    let p = path.trim_end_matches('\\');
    // Drive root ("C:" / "C:\").
    if p.len() <= 2 && p.as_bytes().get(1) == Some(&b':') {
        return None;
    }
    // UNC share root (\\server\share).
    if let Some(rest) = p.strip_prefix(r"\\") {
        if rest.matches('\\').count() <= 1 {
            return None;
        }
    }
    let idx = p.rfind('\\')?;
    if idx == 2 && p.as_bytes()[1] == b':' {
        Some(&path[..3])
    } else {
        Some(&path[..idx])
    }
}

pub fn file_name(path: &str) -> &str {
    let p = path.trim_end_matches('\\');
    match p.rfind('\\') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// A listed directory: its own last-write time (read from the directory itself - see below) and
/// its children.
pub struct Listing {
    pub own_mtime: Option<i64>,
    pub entries: Vec<RawEntry>,
}

/// Lists one directory in as few syscalls as the filesystem allows.
///
/// Also reads the directory's own FileBasicInfo through the handle it already has open. The
/// metadata a listing returns for a child *directory* comes from NTFS's cached copy in the
/// parent's index, which is updated lazily - a folder that just gained files can show its old
/// mtime there for a long time (found by the parity test against the C# walk, which stat'ed every
/// directory individually). Files are not affected: their cached copy is refreshed on close.
pub fn list_dir(path: &str) -> io::Result<Listing> {
    let wide = to_long_wide(path);
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let h = Handle(h);

    let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let own_mtime = (unsafe {
        GetFileInformationByHandleEx(h.0, FileBasicInfo, (&mut basic as *mut FILE_BASIC_INFO).cast(), std::mem::size_of::<FILE_BASIC_INFO>() as u32)
    } != 0)
        .then_some(basic.LastWriteTime);

    let mut buf = vec![0u64; LIST_BUFFER_BYTES / 8];
    let mut out = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    let name_offset = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);

    loop {
        let ok = unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr().cast(), LIST_BUFFER_BYTES as u32) };
        class = FileFullDirectoryInfo;
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                break;
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        let base = buf.as_ptr() as *const u8;
        let mut offset = 0usize;
        loop {
            // SAFETY: the OS filled `buf` with a chain of FILE_FULL_DIR_INFO records, each 8-byte
            // aligned, linked by NextEntryOffset and lying entirely within the buffer.
            let (next, attrs, size, mtime, name) = unsafe {
                let p = base.add(offset) as *const FILE_FULL_DIR_INFO;
                let name_len = (*p).FileNameLength as usize / 2;
                let name_ptr = base.add(offset + name_offset) as *const u16;
                let name = std::slice::from_raw_parts(name_ptr, name_len);
                // For a reparse point, EaSize holds the reparse tag instead of an EA size.
                let attrs = present_attributes((*p).FileAttributes, (*p).EaSize);
                ((*p).NextEntryOffset, attrs, (*p).EndOfFile, (*p).LastWriteTime, name)
            };

            let is_dot = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
            if !is_dot {
                out.push(RawEntry { name: String::from_utf16_lossy(name), attrs, size, mtime });
            }

            if next == 0 {
                break;
            }
            offset += next as usize;
        }
    }

    Ok(Listing { own_mtime, entries: out })
}

/// Cloud Files placeholders (OneDrive, Phone Link/CrossDevice, other sync engines) are reparse
/// points with an IO_REPARSE_TAG_CLOUD* tag. Win32 calls such as GetFileAttributesEx and
/// FindFirstFile hide that from ordinary processes ("placeholder disguise"), so the C# walk saw
/// these folders as plain directories and descended into them. A raw directory listing does not
/// hide the flag, and treating it as a junction would skip every OneDrive folder. Present the
/// attributes the same way Win32 does.
pub fn present_attributes(attrs: u32, reparse_tag: u32) -> u32 {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && is_cloud_tag(reparse_tag) {
        attrs & !FILE_ATTRIBUTE_REPARSE_POINT
    } else {
        attrs
    }
}

/// IO_REPARSE_TAG_CLOUD and its CLOUD_1..CLOUD_F variants (bits 12-15 vary).
pub fn is_cloud_tag(tag: u32) -> bool {
    tag & 0xFFFF_0FFF == 0x9000_001A
}

/// Attributes, size and mtime of a single path (watcher resolution, root rows).
pub fn stat(path: &str) -> Option<(u32, i64, i64)> {
    let wide = to_long_wide(path);
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileAttributesExW(wide.as_ptr(), GetFileExInfoStandard, (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast()) };
    if ok == 0 {
        return None;
    }
    let size = ((data.nFileSizeHigh as i64) << 32) | data.nFileSizeLow as i64;
    let mtime = ((data.ftLastWriteTime.dwHighDateTime as i64) << 32) | data.ftLastWriteTime.dwLowDateTime as i64;
    Some((data.dwFileAttributes, size, mtime))
}

pub fn is_hidden_or_system(attrs: u32) -> bool {
    attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
}

pub fn is_directory(attrs: u32) -> bool {
    attrs & FILE_ATTRIBUTE_DIRECTORY != 0
}

pub fn is_reparse(attrs: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub enum WalkMsg {
    /// The children of one directory.
    Rows(Vec<Row>),
    /// A directory that could not be listed (access denied, timed out, vanished) - its existing
    /// index rows must not be treated as deleted.
    Failed(String),
    Done,
}

#[derive(Default)]
pub struct Progress {
    pub entries: AtomicU64,
    pub current_path: Mutex<String>,
}

pub struct WalkOptions {
    pub threads: usize,
    pub dir_timeout: Duration,
}

struct Task {
    path: Arc<str>,
    folded: Arc<str>,
    root: u16,
    /// This directory's own row, emitted by whichever worker lists it (so its mtime can be
    /// corrected - see list_dir). None for the walk's starting directories.
    row: Option<Row>,
}

struct Queue {
    tasks: Vec<Task>,
    active: usize,
    done: bool,
}

struct Slot {
    started: Option<(Instant, String)>,
    /// The worker's own stack of pending subdirectories, parked here for the duration of each
    /// listing call so the watchdog can hand them to other workers if this one gets abandoned.
    parked: Vec<Task>,
    cancel_sent: bool,
    abandoned: bool,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
    idle: AtomicUsize,
    slots: Vec<Mutex<Slot>>,
    thread_handles: Vec<Mutex<HANDLE>>,
    done_sent: AtomicBool,
    tx: Sender<WalkMsg>,
    excl: Arc<Exclusions>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
}

// HANDLE is a raw pointer; the thread handles are only used for CancelSynchronousIo/CloseHandle.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn finish(&self) {
        if !self.done_sent.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(WalkMsg::Done);
        }
    }
}

/// Starts walking `roots` (each `(path, root index)`, already known to be directories) and
/// returns immediately. Every row arrives on `tx` as WalkMsg::Rows, followed by exactly one
/// WalkMsg::Done. The consumer must keep draining `tx` until Done, including after cancelling.
pub fn spawn_walk(roots: Vec<(String, u16)>, opts: WalkOptions, excl: Arc<Exclusions>, cancel: Arc<AtomicBool>, progress: Arc<Progress>, tx: Sender<WalkMsg>) {
    let threads = opts.threads.max(1);
    let tasks = roots
        .into_iter()
        .map(|(p, r)| Task { folded: Arc::from(fold(&p)), path: Arc::from(p), root: r, row: None })
        .collect();
    let shared = Arc::new(Shared {
        q: Mutex::new(Queue { tasks, active: threads, done: false }),
        cv: Condvar::new(),
        idle: AtomicUsize::new(0),
        slots: (0..threads).map(|_| Mutex::new(Slot { started: None, parked: Vec::new(), cancel_sent: false, abandoned: false })).collect(),
        thread_handles: (0..threads).map(|_| Mutex::new(std::ptr::null_mut())).collect(),
        done_sent: AtomicBool::new(false),
        tx,
        excl,
        cancel,
        progress,
    });

    for i in 0..threads {
        let s = shared.clone();
        std::thread::Builder::new()
            .name(format!("fe-walk-{i}"))
            .spawn(move || worker(s, i, threads))
            .expect("spawn walker");
    }

    let s = shared.clone();
    let timeout = opts.dir_timeout;
    std::thread::Builder::new()
        .name("fe-walk-watchdog".into())
        .spawn(move || watchdog(s, timeout))
        .expect("spawn watchdog");
}

fn watchdog(s: Arc<Shared>, timeout: Duration) {
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if s.q.lock().unwrap().done {
            return;
        }

        for (i, slot) in s.slots.iter().enumerate() {
            let mut slot = slot.lock().unwrap();
            let Some((started, path)) = slot.started.clone() else { continue };
            if slot.abandoned {
                continue;
            }
            let elapsed = started.elapsed();
            if elapsed > timeout && !slot.cancel_sent {
                slot.cancel_sent = true;
                let h = *s.thread_handles[i].lock().unwrap();
                if !h.is_null() {
                    unsafe { CancelSynchronousIo(h) };
                }
                crate::log(&format!("walk: listing '{path}' exceeded {}s - cancelling", timeout.as_secs()));
            } else if elapsed > timeout + timeout / 2 {
                // The driver ignored the cancel. Give up on this worker: the walk finishes
                // without it, and whatever it eventually returns is dropped.
                slot.abandoned = true;
                let parked = std::mem::take(&mut slot.parked);
                drop(slot);
                crate::log(&format!("walk: abandoning worker stuck on '{path}'"));
                let _ = s.tx.send(WalkMsg::Failed(path));
                let mut q = s.q.lock().unwrap();
                q.tasks.extend(parked);
                q.active -= 1;
                s.cv.notify_all();
                if q.active == 0 && q.tasks.is_empty() {
                    q.done = true;
                    s.cv.notify_all();
                    drop(q);
                    s.finish();
                }
            }
        }
    }
}

fn worker(s: Arc<Shared>, idx: usize, threads: usize) {
    let h = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
    *s.thread_handles[idx].lock().unwrap() = h;

    let mut local: Vec<Task> = Vec::new();
    loop {
        if s.cancel.load(Ordering::Relaxed) {
            local.clear();
        }

        let task = match local.pop() {
            Some(t) => t,
            None => match take_global(&s) {
                Some(t) => t,
                None => break,
            },
        };

        if !process_dir(&s, idx, task, &mut local) {
            // Abandoned by the watchdog: it already settled this worker's accounting.
            return;
        }

        // Share work when someone is idle: hand over the shallowest half of our stack, which
        // holds the biggest subtrees.
        if local.len() > 1 && s.idle.load(Ordering::Relaxed) > 0 {
            let give = (local.len() / 2).min(threads);
            let mut q = s.q.lock().unwrap();
            q.tasks.extend(local.drain(..give));
            drop(q);
            s.cv.notify_all();
        }
    }

    let h = std::mem::replace(&mut *s.thread_handles[idx].lock().unwrap(), std::ptr::null_mut());
    if !h.is_null() {
        unsafe { CloseHandle(h) };
    }
}

fn take_global(s: &Shared) -> Option<Task> {
    let mut q = s.q.lock().unwrap();
    let mut idle = false;
    loop {
        if s.cancel.load(Ordering::Relaxed) {
            q.tasks.clear();
        }
        if let Some(t) = q.tasks.pop() {
            if idle {
                q.active += 1;
                s.idle.fetch_sub(1, Ordering::Relaxed);
            }
            return Some(t);
        }
        if q.done {
            return None;
        }
        if !idle {
            idle = true;
            q.active -= 1;
            s.idle.fetch_add(1, Ordering::Relaxed);
            if q.active == 0 {
                q.done = true;
                s.cv.notify_all();
                drop(q);
                s.finish();
                return None;
            }
        }
        q = s.cv.wait(q).unwrap();
    }
}

/// Returns false if this worker was abandoned while stuck in the listing call.
fn process_dir(s: &Shared, idx: usize, task: Task, local: &mut Vec<Task>) -> bool {
    {
        let mut slot = s.slots[idx].lock().unwrap();
        slot.started = Some((Instant::now(), task.path.to_string()));
        slot.cancel_sent = false;
        slot.parked = std::mem::take(local);
    }
    if let Ok(mut cp) = s.progress.current_path.try_lock() {
        cp.clear();
        cp.push_str(&task.path);
    }

    let listed = list_dir(&task.path);

    {
        let mut slot = s.slots[idx].lock().unwrap();
        slot.started = None;
        if slot.abandoned {
            return false;
        }
        *local = std::mem::take(&mut slot.parked);
    }

    let mut rows = Vec::new();
    let listing = match listed {
        Ok(l) => l,
        Err(_) => {
            // Still index the directory itself (the parent could see it), just not its contents.
            if let Some(row) = task.row {
                rows.push(row);
                s.progress.entries.fetch_add(1, Ordering::Relaxed);
                let _ = s.tx.send(WalkMsg::Rows(rows));
            }
            let _ = s.tx.send(WalkMsg::Failed(task.path.to_string()));
            return true;
        }
    };

    rows.reserve(listing.entries.len() + 1);
    if let Some(mut row) = task.row {
        if let Some(m) = listing.own_mtime {
            row.mtime_ticks = m + FILETIME_TO_DOTNET_TICKS;
        }
        rows.push(row);
    }

    let dir = task.path.clone();
    for e in listing.entries {
        let path = child_path(&dir, &e.name);
        let folded = child_path(&task.folded, &fold(&e.name));
        if s.excl.is_excluded_folded(&folded) {
            continue;
        }
        // System / hidden files are OS bookkeeping, not something a file search wants.
        if is_hidden_or_system(e.attrs) {
            continue;
        }

        let is_dir = is_directory(e.attrs);
        let name_off = (path.len() - e.name.len()) as u32;
        let row = Row {
            path,
            name_off,
            dir: dir.clone(),
            is_dir,
            size: if is_dir { 0 } else { e.size },
            mtime_ticks: e.mtime + FILETIME_TO_DOTNET_TICKS,
            root: task.root,
        };

        // Junctions/symlinks are indexed (findable by name) but never descended into - that
        // either duplicates another root's tree or recurses forever.
        if is_dir && !is_reparse(e.attrs) {
            local.push(Task { path: Arc::from(row.path.as_str()), folded: Arc::from(folded), root: task.root, row: Some(row) });
        } else {
            rows.push(row);
        }
    }

    s.progress.entries.fetch_add(rows.len() as u64, Ordering::Relaxed);
    if !rows.is_empty() {
        let _ = s.tx.send(WalkMsg::Rows(rows));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_name_matches_dotnet() {
        assert_eq!(directory_name(r"C:\"), None);
        assert_eq!(directory_name(r"C:\a"), Some(r"C:\"));
        assert_eq!(directory_name(r"D:\Data\Sub"), Some(r"D:\Data"));
        assert_eq!(directory_name(r"\\srv\share"), None);
        assert_eq!(directory_name(r"\\srv\share\x"), Some(r"\\srv\share"));
        assert_eq!(file_name(r"D:\Data\Sub"), "Sub");
        assert_eq!(child_path(r"C:\", "x"), r"C:\x");
        assert_eq!(child_path(r"C:\a", "x"), r"C:\a\x");
        assert!(is_cloud_tag(0x9000_001A) && is_cloud_tag(0x9000_701A));
        assert!(!is_cloud_tag(0xA000_0003)); // mount point / junction
        assert_eq!(present_attributes(0x100431, 0x9000_701A), 0x100031);
        assert_eq!(present_attributes(0x410, 0xA000_0003), 0x410);
    }
}
