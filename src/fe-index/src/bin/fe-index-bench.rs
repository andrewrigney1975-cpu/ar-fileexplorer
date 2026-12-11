//! Benchmark / parity harness: runs the engine against a database outside the app.
//!
//!   fe-index-bench <db> full|diff|folder <path>...
//!
//! Uses the same built-in exclusion lists as SearchIndexService.

use fe_index::engine::{Engine, ScanKind, ScanState};
use fe_index::excl::ExclusionConfig;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: fe-index-bench <db> full|diff|folder <path>...");
        std::process::exit(2);
    }
    let (db, mode, paths) = (&args[1], args[2].as_str(), args[3..].to_vec());

    let engine = Engine::new(db.clone()).expect("open engine");
    let user_excluded: Vec<String> = {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut st = conn.prepare("SELECT Path FROM ExcludedPaths").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect()
    };
    println!("user-excluded paths: {}", user_excluded.len());
    engine.set_exclusions(&ExclusionConfig {
        app_prefixes: vec![],
        contains: vec![r"\AppData\Local\Temp\".into(), r"\AppData\Local\Packages\".into(), r"\AppData\Local\Microsoft\Windows\INetCache\".into()],
        segments: ["Windows", "$Recycle.Bin", "$RECYCLE.BIN", "System Volume Information", "$WinREAgent", "$SysReset", "Recovery",
                   "PerfLogs", "ProgramData", "Temp", "tmp", "Temporary Internet Files", "node_modules", "__pycache__", ".git"]
            .iter().map(|s| s.to_string()).collect(),
        user_excluded,
    });

    let kind = match mode {
        "full" => ScanKind::Full(paths),
        "diff" => ScanKind::Roots(paths),
        "folder" => ScanKind::Folder { root_tag: paths[0].clone(), folder: paths[0].clone() },
        _ => panic!("unknown mode {mode}"),
    };

    let started = Instant::now();
    let id = engine.start_scan(kind);
    loop {
        std::thread::sleep(Duration::from_millis(20));
        match engine.scan_state(id) {
            Some(ScanState::Running) => continue,
            Some(s) => {
                println!("state={s:?}");
                break;
            }
            None => unreachable!(),
        }
    }
    let secs = started.elapsed().as_secs_f64();
    let conn = rusqlite::Connection::open(db).unwrap();
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM Entries", [], |r| r.get(0)).unwrap();
    println!("mode={mode} seconds={secs:.3} rows={n} rows_per_sec={:.0}", n as f64 / secs);
}
