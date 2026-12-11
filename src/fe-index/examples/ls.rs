fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let names: Vec<String> = std::env::args().skip(2).collect();
    let l = fe_index::walk::list_dir(&dir).unwrap();
    for e in l.entries.iter().filter(|e| names.iter().any(|n| n.eq_ignore_ascii_case(&e.name))) {
        println!("{:30} listing attrs={:#x} reparse={}", e.name, e.attrs, fe_index::walk::is_reparse(e.attrs));
        let full = fe_index::walk::child_path(&dir, &e.name);
        println!("{:30} stat attrs   ={:#x}", "", fe_index::walk::stat(&full).map(|s| s.0).unwrap_or(0));
    }
}
