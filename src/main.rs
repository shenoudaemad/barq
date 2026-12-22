//! barq - instant file search.

mod bench;
mod query;
mod scan;
mod serve;
mod store;
mod watch;

use std::path::PathBuf;
use std::time::Instant;

use query::Query;
use store::{fmt_time, human_bytes, json_escape, F_DIR, Index};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn default_db() -> PathBuf {
    if let Ok(p) = std::env::var("BARQ_DB") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".barq").join("index.barq")
}

fn usage() {
    println!(
        "barq {} - instant file search\n\
\n\
USAGE:\n\
  barq index [ROOT...] [--db FILE] [--exclude PATTERN]... [--json]\n\
  barq search [TOKENS...] [--db FILE] [--ext LIST] [--size SPEC] [--after DATE]\n\
              [--before DATE] [--regex RE] [--path TERM] [--type file|dir]\n\
              [--limit N] [--long] [--json] [--stats]\n\
  barq watch [--db FILE] [--flush SECS] [--verbose]\n\
  barq serve [--db FILE] [--port N] [--watch] [--open]\n\
  barq stats [--db FILE] [--json]\n\
  barq bench [--db FILE] [--n N] [--json]\n\
\n\
QUERY TOKENS (inline in the search text):\n\
  ext:rs,pdf      size:>1mb     size:10kb..2mb   after:2026-01-01\n\
  before:7d       path:src      type:dir|file\n\
\n\
EXAMPLES:\n\
  barq index ~/projects ~/Downloads\n\
  barq search report ext:pdf size:>1mb\n\
  barq search --regex '^log_[0-9]+\\.txt$' --limit 20\n\
  barq serve --watch\n\
\n\
Default index: {} (override with --db or BARQ_DB)\n",
        VERSION,
        default_db().display()
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        return;
    }
    let rest = &args[1..];
    let rc = match args[0].as_str() {
        "index" | "idx" => cmd_index(rest),
        "search" | "s" | "find" => cmd_search(rest),
        "watch" => cmd_watch(rest),
        "serve" | "ui" => cmd_serve(rest),
        "stats" | "info" => cmd_stats(rest),
        "bench" => cmd_bench(rest),
        "help" | "-h" | "--help" => {
            usage();
            0
        }
        "version" | "-V" | "--version" => {
            println!("barq {}", VERSION);
            0
        }
        other => {
            eprintln!("barq: unknown command '{}'\n", other);
            usage();
            2
        }
    };
    if rc != 0 {
        std::process::exit(rc);
    }
}

fn take_val(args: &[String], i: &mut usize, inline: Option<&str>) -> String {
    if let Some(v) = inline {
        *i += 1;
        return v.to_string();
    }
    if *i + 1 < args.len() {
        let v = args[*i + 1].clone();
        *i += 2;
        v
    } else {
        eprintln!("barq: missing value for {}", args[*i]);
        std::process::exit(2);
    }
}

fn split_flag(a: &str) -> (&str, Option<&str>) {
    match a.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (a, None),
    }
}

fn cmd_index(args: &[String]) -> i32 {
    let mut roots: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut db = default_db();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--exclude" | "-x" => excludes.push(take_val(args, &mut i, inline)),
            "--json" => {
                json = true;
                i += 1;
            }
            a => {
                roots.push(a.to_string());
                i += 1;
            }
        }
    }
    if roots.is_empty() {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".to_string());
        roots.push(home);
    }
    let t0 = Instant::now();
    let (mut ix, st) = scan::build(&roots, &excludes);
    let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let bytes = match ix.save(&db) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("barq: cannot write index {}: {}", db.display(), e);
            return 1;
        }
    };
    let save_ms = t1.elapsed().as_secs_f64() * 1000.0;
    if json {
        println!(
            "{{\"files\":{},\"dirs\":{},\"errors\":{},\"symlinks_skipped\":{},\"walk_ms\":{:.1},\"save_ms\":{:.1},\"index_bytes\":{},\"entries\":{},\"roots\":[{}]}}",
            st.files,
            st.dirs,
            st.errors,
            st.skipped_symlinks,
            st.elapsed_ms,
            save_ms,
            bytes,
            ix.len(),
            ix.roots.iter().map(|r| format!("\"{}\"", json_escape(r))).collect::<Vec<_>>().join(",")
        );
    } else {
        println!(
            "indexed {} files + {} folders in {:.1} ms (walk) + {:.1} ms (compress+write)",
            st.files, st.dirs, st.elapsed_ms, save_ms
        );
        println!(
            "index file: {} ({} entries, {} of file names before compression)",
            human_bytes(bytes),
            ix.len(),
            human_bytes(ix.names.len() as u64)
        );
        if st.errors > 0 {
            println!("skipped {} unreadable paths", st.errors);
        }
        if st.skipped_symlinks > 0 {
            println!("skipped {} symlinks (not followed)", st.skipped_symlinks);
        }
        println!("total: {:.1} ms", build_ms + save_ms);
    }
    0
}

fn cmd_search(args: &[String]) -> i32 {
    let mut q = Query { limit: 100, ..Default::default() };
    let mut db = default_db();
    let mut json = false;
    let mut long = false;
    let mut stats = false;
    let mut count_only = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--ext" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "ext", &v);
            }
            "--size" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "size", &v);
            }
            "--after" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "after", &v);
            }
            "--before" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "before", &v);
            }
            "--path" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "path", &v);
            }
            "--type" => {
                let v = take_val(args, &mut i, inline);
                query::apply_token(&mut q, "type", &v);
            }
            "--regex" | "-r" => {
                let v = take_val(args, &mut i, inline);
                match regex::RegexBuilder::new(&v).case_insensitive(true).build() {
                    Ok(re) => q.regex = Some(re),
                    Err(e) => {
                        eprintln!("barq: bad regex: {}", e);
                        return 2;
                    }
                }
            }
            "--limit" | "-n" => {
                let v = take_val(args, &mut i, inline);
                q.limit = v.parse().unwrap_or(100);
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--long" | "-l" => {
                long = true;
                i += 1;
            }
            "--stats" => {
                stats = true;
                i += 1;
            }
            "--count" | "-c" => {
                count_only = true;
                i += 1;
            }
            a => {
                for tok in a.split_whitespace() {
                    if let Some((key, val)) = tok.split_once(':') {
                        if query::apply_token(&mut q, key, val) {
                            continue;
                        }
                    }
                    q.terms.push(tok.to_ascii_lowercase());
                }
                i += 1;
            }
        }
    }
    let t_load = Instant::now();
    let ix = match Index::load(&db) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("barq: cannot load index {}: {} (run `barq index` first)", db.display(), e);
            return 1;
        }
    };
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let hits = query::search(&ix, &q);

    if json {
        let mut items = Vec::new();
        for id in &hits.ids {
            let e = &ix.entries[*id as usize];
            items.push(format!(
                "{{\"path\":\"{}\",\"name\":\"{}\",\"size\":{},\"dir\":{},\"mtime\":{},\"mtime_str\":\"{}\"}}",
                json_escape(&ix.path_of(*id)),
                json_escape(&ix.name(*id)),
                e.size,
                e.flags & F_DIR != 0,
                e.mtime,
                fmt_time(e.mtime)
            ));
        }
        println!(
            "{{\"total\":{},\"shown\":{},\"search_us\":{},\"candidates\":{},\"scanned\":{},\"load_ms\":{:.2},\"hits\":[{}]}}",
            hits.total_matches,
            hits.ids.len(),
            hits.micros,
            hits.candidates,
            hits.scanned,
            load_ms,
            items.join(",")
        );
        return 0;
    }
    if stats {
        println!(
            "{} matches ({} candidates, {} checked) in {} us; index load {:.1} ms",
            hits.total_matches, hits.candidates, hits.scanned, hits.micros, load_ms
        );
    }
    if count_only {
        println!("{}", hits.total_matches);
        return 0;
    }
    for id in &hits.ids {
        let e = &ix.entries[*id as usize];
        let p = ix.path_of(*id);
        if long {
            let kind = if e.flags & F_DIR != 0 { "d" } else { "f" };
            let sz = if kind == "d" { "-".to_string() } else { human_bytes(e.size) };
            println!("{:>10}  {}  {}  {}", sz, fmt_time(e.mtime), kind, p);
        } else {
            println!("{}", p);
        }
    }
    0
}

fn cmd_stats(args: &[String]) -> i32 {
    let mut db = default_db();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--json" => {
                json = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let ix = match Index::load(&db) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("barq: cannot load index {}: {}", db.display(), e);
            return 1;
        }
    };
    let st = ix.stats();
    if json {
        println!(
            "{{\"entries\":{},\"files\":{},\"dirs\":{},\"deleted\":{},\"index_bytes\":{},\"names_bytes\":{},\"total_bytes\":{},\"trigrams\":{},\"postings\":{},\"load_ms\":{:.2},\"roots\":[{}]}}",
            st.entries,
            st.files,
            st.dirs,
            st.deleted,
            st.index_bytes,
            st.names_bytes,
            st.total_bytes,
            st.trigrams,
            st.postings,
            ix.load_ms,
            st.roots.iter().map(|r| format!("\"{}\"", json_escape(r))).collect::<Vec<_>>().join(",")
        );
    } else {
        println!("index:      {}", db.display());
        println!("entries:    {} ({} files, {} folders)", st.entries, st.files, st.dirs);
        if st.deleted > 0 {
            println!("tombstones: {}", st.deleted);
        }
        println!("size:       {} (names blob {} bytes)", human_bytes(st.index_bytes), st.names_bytes);
        println!("content:    {}", human_bytes(st.total_bytes));
        println!("trigrams:   {} distinct, {} postings", st.trigrams, st.postings);
        println!("extensions: {} distinct", st.extensions);
        println!("load time:  {:.1} ms", ix.load_ms);
        for r in &st.roots {
            println!("root:       {}", r);
        }
    }
    0
}

fn cmd_watch(args: &[String]) -> i32 {
    let mut db = default_db();
    let mut flush = 2u64;
    let mut verbose = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--flush" => flush = take_val(args, &mut i, inline).parse().unwrap_or(2),
            "--verbose" | "-v" => {
                verbose = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let ix = match Index::load(&db) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("barq: cannot load index {}: {}", db.display(), e);
            return 1;
        }
    };
    let roots = ix.roots.clone();
    if roots.is_empty() {
        eprintln!("barq: index has no roots; run `barq index PATH` first");
        return 1;
    }
    let ix = std::sync::Arc::new(std::sync::RwLock::new(ix));
    let _w = match watch::start(db.clone(), ix.clone(), flush, verbose) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("barq: cannot watch: {}", e);
            return 1;
        }
    };
    println!("watching {} root(s), flushing every {}s: {}", roots.len(), flush, roots.join(", "));
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

fn cmd_serve(args: &[String]) -> i32 {
    let mut db = default_db();
    let mut port = 7717u16;
    let mut with_watch = false;
    let mut open = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--port" | "-p" => port = take_val(args, &mut i, inline).parse().unwrap_or(7717),
            "--watch" | "-w" => {
                with_watch = true;
                i += 1;
            }
            "--open" => {
                open = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    match serve::run(db, port, with_watch, open) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("barq: serve failed: {}", e);
            1
        }
    }
}

fn cmd_bench(args: &[String]) -> i32 {
    let mut db = default_db();
    let mut n = 200usize;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let (k, inline) = split_flag(&args[i]);
        match k {
            "--db" => db = PathBuf::from(take_val(args, &mut i, inline)),
            "--n" | "--iterations" => n = take_val(args, &mut i, inline).parse().unwrap_or(200),
            "--json" => {
                json = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    bench::run(&db, n, json);
    0
}
