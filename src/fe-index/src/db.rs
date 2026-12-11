//! search-index.db schema and the single writer thread.
//!
//! Schema contract: Advanced Search runs the user's own SQL against Entries / EntriesFts / Meta /
//! ExcludedPaths, so those keep their names and columns. What changed versus the C# era:
//! - FileHashes and the Md5Hash column are gone (file hashing was removed from the index).
//! - IX_Entries_Name, IX_Entries_SizeBytes and the legacy IX_Entries_SizeHash are dropped: search goes through the trigram FTS
//!   index (a LIKE '%x%' can't use a B-tree) and SizeBytes only served the hash backfill. Two fewer
//!   B-trees to maintain per inserted row.
//! - Tables built by a full rebuild key Path with a UNIQUE index instead of PRIMARY KEY (a
//!   rowid table + unique index is what PRIMARY KEY on a TEXT column already was internally; the
//!   difference is that an index can be built in one sorted pass after a bulk load).

use crate::walk::Row;
use crossbeam_channel::{Receiver, Sender};
use rusqlite::{params, Connection, OpenFlags};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ENTRY_COLUMNS: &str = "Path TEXT NOT NULL, Name TEXT NOT NULL, DirectoryPath TEXT NOT NULL, IsDirectory INTEGER NOT NULL, \
     SizeBytes INTEGER NOT NULL, ModifiedTicks INTEGER NOT NULL, RootPath TEXT NOT NULL, ScanGeneration INTEGER NOT NULL";

const FTS_SQL: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS EntriesFts USING fts5(Name, content='Entries', content_rowid='rowid', tokenize='trigram');
    DROP TRIGGER IF EXISTS Entries_fts_ai;
    DROP TRIGGER IF EXISTS Entries_fts_ad;
    DROP TRIGGER IF EXISTS Entries_fts_au;
    CREATE TRIGGER Entries_fts_ai AFTER INSERT ON Entries BEGIN
        INSERT INTO EntriesFts(rowid, Name) VALUES (new.rowid, new.Name);
    END;
    CREATE TRIGGER Entries_fts_ad AFTER DELETE ON Entries BEGIN
        INSERT INTO EntriesFts(EntriesFts, rowid, Name) VALUES ('delete', old.rowid, old.Name);
    END;
    CREATE TRIGGER Entries_fts_au AFTER UPDATE ON Entries WHEN old.Name IS NOT new.Name BEGIN
        INSERT INTO EntriesFts(EntriesFts, rowid, Name) VALUES ('delete', old.rowid, old.Name);
        INSERT INTO EntriesFts(rowid, Name) VALUES (new.rowid, new.Name);
    END;";

pub fn open(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-131072; PRAGMA threads=4;",
    )?;
    Ok(conn)
}

pub fn open_read(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch("PRAGMA cache_size=-65536;")?;
    Ok(conn)
}

fn has_object(conn: &Connection, name: &str) -> bool {
    conn.query_row("SELECT 1 FROM sqlite_master WHERE name = ?1", [name], |_| Ok(()))
        .is_ok()
}

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS Entries ({ENTRY_COLUMNS});
         CREATE TABLE IF NOT EXISTS Meta (Key TEXT PRIMARY KEY, Value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS ExcludedPaths (Path TEXT PRIMARY KEY, AddedUtcTicks INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS IX_Entries_RootPath ON Entries(RootPath);
         DROP TABLE IF EXISTS Entries_build;
         DROP INDEX IF EXISTS IX_Entries_Name;
         DROP INDEX IF EXISTS IX_Entries_SizeBytes;
         DROP INDEX IF EXISTS IX_Entries_SizeHash;"
    ))?;

    // A legacy table (Path TEXT PRIMARY KEY) already has an equivalent unique index; anything
    // else needs one for ON CONFLICT(Path) and path lookups.
    if !has_object(conn, "sqlite_autoindex_Entries_1") {
        conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS IX_Entries_Path ON Entries(Path);")?;
    }

    if has_object(conn, "FileHashes") {
        crate::log("schema: dropping FileHashes (file hashing removed)");
        conn.execute_batch("DROP TABLE FileHashes;")?;
    }

    conn.execute_batch(FTS_SQL)?;
    Ok(())
}

pub fn read_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT Value FROM Meta WHERE Key = ?1", [key], |r| r.get(0)).ok()
}

pub fn write_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO Meta (Key, Value) VALUES (?1, ?2) ON CONFLICT(Key) DO UPDATE SET Value = excluded.Value",
        params![key, value],
    )?;
    Ok(())
}

/// Bounds for "this path and everything nested under it", as an index-friendly range rather than
/// a LIKE (which can never use the Path index): every descendant sorts between "p\" and "p]",
/// ']' being the character right after '\'.
pub fn subtree_bounds(path: &str) -> (String, String, String) {
    let p = path.trim_end_matches('\\').to_string();
    (p.clone(), format!("{p}\\"), format!("{p}]"))
}

pub type Roots = Arc<Vec<Arc<str>>>;

pub enum Job {
    /// Insert-or-update by Path.
    Upsert { rows: Vec<Row>, roots: Roots, generation: i64 },
    /// Rows whose metadata changed, updated in place by rowid (the diff already knows it).
    Update { rows: Vec<(i64, Row)>, roots: Roots, generation: i64 },
    DeleteRowids(Vec<i64>),
    /// Each path plus its whole subtree.
    DeleteSubtrees(Vec<String>),
    BuildBegin,
    BuildInsert { rows: Vec<Row>, roots: Roots, generation: i64 },
    BuildFinish(Sender<Result<(), String>>),
    BuildAbort,
    Exec { stmts: Vec<(String, Vec<rusqlite::types::Value>)>, reply: Sender<Result<usize, String>> },
    SetMeta(String, String),
    Barrier(Sender<()>),
    Checkpoint { truncate: bool },
}

const CHECKPOINT_EVERY: Duration = Duration::from_secs(120);

pub fn writer_loop(db_path: String, rx: Receiver<Job>, busy: Arc<std::sync::atomic::AtomicBool>) {
    let conn = match open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            crate::log(&format!("writer: cannot open {db_path}: {e}"));
            return;
        }
    };

    if read_meta(&conn, "FtsBuilt").as_deref() != Some("1") {
        crate::log("writer: building trigram FTS index (one-time)");
        let started = Instant::now();
        if let Err(e) = conn.execute_batch("INSERT INTO EntriesFts(EntriesFts) VALUES ('rebuild');") {
            crate::log(&format!("writer: FTS rebuild failed: {e}"));
        } else {
            let _ = write_meta(&conn, "FtsBuilt", "1");
            crate::log(&format!("writer: FTS built in {:.1}s", started.elapsed().as_secs_f64()));
        }
    }

    let mut last_checkpoint = Instant::now();
    for job in rx.iter() {
        busy.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = run_job(&conn, job) {
            crate::log(&format!("writer: job failed: {e}"));
        }
        busy.store(false, std::sync::atomic::Ordering::Relaxed);

        // A long scan must not let the WAL grow without bound; PASSIVE never blocks readers.
        if last_checkpoint.elapsed() >= CHECKPOINT_EVERY {
            last_checkpoint = Instant::now();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }
}

fn root_of<'a>(roots: &'a Roots, row: &Row) -> &'a str {
    &roots[row.root as usize]
}

fn run_job(conn: &Connection, job: Job) -> rusqlite::Result<()> {
    match job {
        Job::Upsert { rows, roots, generation } => {
            let tx = conn.unchecked_transaction()?;
            {
                let mut st = tx.prepare_cached(
                    "INSERT INTO Entries (Path, Name, DirectoryPath, IsDirectory, SizeBytes, ModifiedTicks, RootPath, ScanGeneration)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(Path) DO UPDATE SET
                        Name = excluded.Name, DirectoryPath = excluded.DirectoryPath, IsDirectory = excluded.IsDirectory,
                        SizeBytes = excluded.SizeBytes, ModifiedTicks = excluded.ModifiedTicks, RootPath = excluded.RootPath,
                        ScanGeneration = excluded.ScanGeneration",
                )?;
                for r in &rows {
                    st.execute(params![r.path, r.name(), &*r.dir, r.is_dir as i64, r.size, r.mtime_ticks, root_of(&roots, r), generation])?;
                }
            }
            tx.commit()
        }
        Job::Update { rows, roots, generation } => {
            let tx = conn.unchecked_transaction()?;
            {
                let mut st = tx.prepare_cached(
                    "UPDATE Entries SET IsDirectory = ?1, SizeBytes = ?2, ModifiedTicks = ?3, RootPath = ?4, ScanGeneration = ?5 WHERE rowid = ?6",
                )?;
                for (rowid, r) in &rows {
                    st.execute(params![r.is_dir as i64, r.size, r.mtime_ticks, root_of(&roots, r), generation, rowid])?;
                }
            }
            tx.commit()
        }
        Job::DeleteRowids(ids) => {
            let tx = conn.unchecked_transaction()?;
            {
                let mut st = tx.prepare_cached("DELETE FROM Entries WHERE rowid = ?1")?;
                for id in &ids {
                    st.execute([id])?;
                }
            }
            tx.commit()
        }
        Job::DeleteSubtrees(paths) => {
            let tx = conn.unchecked_transaction()?;
            {
                let mut st = tx.prepare_cached("DELETE FROM Entries WHERE Path = ?1 OR (Path >= ?2 AND Path < ?3)")?;
                for p in &paths {
                    let (a, b, c) = subtree_bounds(p);
                    st.execute(params![a, b, c])?;
                }
            }
            tx.commit()
        }
        Job::BuildBegin => {
            conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS Entries_build; CREATE TABLE Entries_build ({ENTRY_COLUMNS}); PRAGMA synchronous=OFF;"
            ))
        }
        Job::BuildInsert { rows, roots, generation } => {
            let tx = conn.unchecked_transaction()?;
            {
                let mut st = tx.prepare_cached("INSERT INTO Entries_build VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
                for r in &rows {
                    st.execute(params![r.path, r.name(), &*r.dir, r.is_dir as i64, r.size, r.mtime_ticks, root_of(&roots, r), generation])?;
                }
            }
            tx.commit()
        }
        Job::BuildFinish(reply) => {
            let started = Instant::now();
            let result = finish_build(conn);
            let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
            crate::log(&format!("writer: build finalised in {:.1}s ({:?})", started.elapsed().as_secs_f64(), result.as_ref().err()));
            let _ = reply.send(result.map_err(|e| e.to_string()));
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            Ok(())
        }
        Job::BuildAbort => conn.execute_batch("DROP TABLE IF EXISTS Entries_build; PRAGMA synchronous=NORMAL;"),
        Job::Exec { stmts, reply } => {
            let result = (|| -> rusqlite::Result<usize> {
                let tx = conn.unchecked_transaction()?;
                let mut n = 0;
                for (sql, args) in &stmts {
                    n += tx.execute(sql, rusqlite::params_from_iter(args.iter()))?;
                }
                tx.commit()?;
                Ok(n)
            })();
            let _ = reply.send(result.map_err(|e| e.to_string()));
            Ok(())
        }
        Job::SetMeta(k, v) => write_meta(conn, &k, &v),
        Job::Barrier(reply) => {
            let _ = reply.send(());
            Ok(())
        }
        Job::Checkpoint { truncate } => {
            conn.execute_batch(if truncate { "PRAGMA wal_checkpoint(TRUNCATE);" } else { "PRAGMA wal_checkpoint(PASSIVE);" })
        }
    }
}

/// Swaps the freshly bulk-loaded table in. Indexes are built in one sorted pass each and the FTS
/// index with a single 'rebuild' - far cheaper than maintaining 3 B-trees plus trigram postings
/// row by row. One transaction: readers keep seeing the old index until the commit.
fn finish_build(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS Entries_fts_ai;
         DROP TRIGGER IF EXISTS Entries_fts_ad;
         DROP TRIGGER IF EXISTS Entries_fts_au;
         DROP TABLE IF EXISTS EntriesFts;
         DROP TABLE Entries;
         ALTER TABLE Entries_build RENAME TO Entries;
         CREATE UNIQUE INDEX IX_Entries_Path ON Entries(Path);
         CREATE INDEX IX_Entries_RootPath ON Entries(RootPath);",
    )?;
    tx.execute_batch(FTS_SQL)?;
    tx.execute_batch("INSERT INTO EntriesFts(EntriesFts) VALUES ('rebuild');")?;
    write_meta(&tx, "FtsBuilt", "1")?;
    tx.commit()
}
