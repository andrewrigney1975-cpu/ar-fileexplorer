# fe-index: native search-index engine

The Rust engine behind `SearchIndexService` (Search Everywhere, Advanced Search, index-backed
duplicate detection). It owns every write to `search-index.db`: the filesystem walk, full
rebuilds, incremental rescans, the live watchers and the single writer thread. C# keeps the roots
list, the exclusion lists, the rescan schedule and every read.

Built automatically by `FileExplorer.csproj` (`BuildFeIndex` target → `cargo build --release`) and
copied next to `docket.exe` as `fe_index.dll`. Needs rustup with the `x86_64-pc-windows-msvc`
target on PATH.

## Plan (as executed)

Goal: 10x faster indexing than the C# `SearchIndexService` it replaces.

| # | Cost in the C# version | Fix |
|---|---|---|
| 1 | `Task.Run` + `WaitAny` (`TryRunWithTimeout`) for **every entry** | Timeout watchdog per *directory*, not per entry (`CancelSynchronousIo`, then abandon the worker) |
| 2 | `File.GetAttributes` + `FileInfo` per entry: 2 extra syscalls (network round trips on SMB) for data the listing already had | `GetFileInformationByHandleEx(FileFullDirectoryInfo)`: 64 KB of entries with attrs/size/mtime per call |
| 3 | Single-threaded, depth-first walk | Work-stealing parallel walk (CPU count, clamped 4-16 locally; 24 on UNC roots) |
| 4 | Every row inserted through 5 B-trees + a per-row trigram FTS trigger | Full rebuild bulk-loads an index-free table, builds indexes and FTS in one pass each, then swaps it in atomically. `IX_Entries_Name` (unusable for `LIKE '%x%'`) and `IX_Entries_SizeBytes` (hash backfill only) dropped |
| 5 | The daily rescan wiped and re-inserted every row | Incremental diff: compact in-memory map (path hash → rowid + metadata fingerprint); only inserts, updates and deletes are written. Rows under unreadable directories are kept, not deleted |
| 6 | Watcher/exclusion deletes used `Path LIKE 'x\%'` (full table scan per event) | Index range `Path >= 'x\' AND Path < 'x]'` |
| 7 | **MD5 hash backfill**: always-on, very expensive, very seldom used | **Removed.** `FileHashes` is dropped on first open. Duplicate detection still uses the index's sizes to avoid walking the tree, and hashes only same-size candidates from disk |

Watcher (ReadDirectoryChangesW, 512 KB buffer, 64 KB on network shares) also fixes two old gaps: a buffer overflow
now triggers an incremental rescan of that root instead of silently losing changes until the next
24h rescan, and a folder created or renamed into place gets its subtree indexed (previously only the
folder row appeared).

### Contracts kept
- Advanced Search's tables and columns: `Entries` (minus the dead `Md5Hash` column), `EntriesFts`, `Meta`,
  `ExcludedPaths`.
- Row shapes: a root's `Name` is its full path; `ModifiedTicks` are .NET ticks (FILETIME + 504911232000000000);
  watcher rows have generation -1; hidden/system entries skipped; reparse points indexed but not
  descended; identical exclusion rules (passed in from C#).
- One writer: C#'s own writes (exclusions, root removal) go through `fe_exec` onto the same writer
  thread.

### NTFS detail found by the parity test
A directory listing returns NTFS's *cached* copy of each child's metadata, which is refreshed lazily
for directories. A folder that just gained files can show a stale mtime there. The walker therefore
reads each directory's own `FileBasicInfo` through the handle it already opened to list it, at no
extra syscall cost.

## Results

`fe-index-bench` (this crate's bench binary) against a verbatim copy of the C# walk and writer.
Samsung 990 PRO NVMe, warm cache.

| Scenario | C# | Rust | Speed-up |
|---|---|---|---|
| Full index, synthetic 310k entries | 20.5-26.4 s | 1.85-2.4 s | **~11x** |
| Full index, real source tree (179k) | 10.6-13.5 s | 1.16-1.5 s | **~9-11x** |
| Daily rescan, nothing changed (310k) | 26.3 s (wipe + rewrite) | 0.30-0.45 s | **~60-87x** |
| Rescan after ~1.6k changes (310k) | 29-32 s | 0.55-0.75 s | **~45x** |
| Watcher: change visible in search | 5 s flush + LIKE scans | ~0.8-1.6 s | - |

**Real-world run**: the user's own 10 index roots (`C:` `F:` NVMe, `E:` `G:` USB HDDs, `S:` pool,
`T:`-`W:` USB disks, `Z:` mapped NAS share), 3.7M entries, 8 user-excluded folders:

| Scenario | C# | Rust | Speed-up |
|---|---|---|---|
| Full index from scratch | 230 s | 24.9 s (17.7 s of it SQLite index/FTS build) | **~9.2x** |
| Incremental rescan | 230 s + wipe (full rewrite) | 4.4-4.8 s | **~48x** |

Parity: after a full index, and after an incremental rescan following deletes, renames, appends, new
files and excluded folders, the Entries table is identical to the C# result in all 7 columns, and
trigram search results match.

About 70% of a full rebuild is now SQLite building the Path index and the trigram FTS index
(~0.5 s + ~0.85 s per 300k rows), which is inherent to the schema. The walk itself is ~0.6 s.

## Bugs the real-drive run caught (fixed)
- OneDrive / Phone Link Cloud Files placeholders: a raw listing reports them as reparse points, so
  they were skipped like junctions (~34k rows). They are now treated the way GetFileAttributesEx
  presents them.
- Mapped network drive letters weren't recognised as network (watcher error 87 on a 512 KB buffer).
- The watcher (old and new) added files from inside hidden folders such as AppData, which every
  rescan then removed again. It now checks the parent folders.

## Not done / next steps
- Cold-cache measurements (the numbers above are with the filesystem cache warm).
- Optional elevated MFT/USN fast path for local NTFS volumes (50-100x for whole drives), behind an
  explicit opt-in. That would follow the existing elevated `--backup-run` helper pattern.
- MSIX: the `.wapproj` should pick `fe_index.dll` up from the app's output, but a Release package
  build hasn't been verified yet.

## Bench

```
cargo build --release
target\release\fe-index-bench.exe <db> full|diff|folder <path>...
```
