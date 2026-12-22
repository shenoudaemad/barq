//! Reproducible search benchmark.

use std::path::Path;
use std::time::Instant;

use crate::query::{self, Query};
use crate::store::Index;

pub struct Case {
    pub name: &'static str,
    pub query: Query,
}

fn q(terms: &[&str]) -> Query {
    Query { terms: terms.iter().map(|t| t.to_lowercase()).collect(), ..Default::default() }
}

pub fn cases() -> Vec<Case> {
    let mut v = Vec::new();
    v.push(Case { name: "name:report", query: q(&["report"]) });
    v.push(Case { name: "name:config", query: q(&["config"]) });
    v.push(Case { name: "name:screenshot", query: q(&["screenshot"]) });
    v.push(Case { name: "two terms: log 2026", query: q(&["log", "2026"]) });
    v.push(Case {
        name: "ext:rs",
        query: Query { ext: vec!["rs".into()], ..Default::default() },
    });
    v.push(Case {
        name: "ext:pdf + size:>1mb",
        query: Query { ext: vec!["pdf".into()], size_min: Some(1024 * 1024), ..Default::default() },
    });
    v.push(Case {
        name: "size:>10mb",
        query: Query { size_min: Some(10 * 1024 * 1024), ..Default::default() },
    });
    v.push(Case {
        name: "path:archive + ext:txt",
        query: Query { ext: vec!["txt".into()], path_terms: vec!["/archive".into()], ..Default::default() },
    });
    v.push(Case {
        name: "type:dir + name:report",
        query: Query { terms: vec!["report".into()], kind: query::Kind::Dir, ..Default::default() },
    });
    v.push(Case {
        name: "regex: ^log_[0-9]+\\.txt$",
        query: Query {
            regex: Some(regex::Regex::new(r"(?i)^log_[0-9]+\.txt$").unwrap()),
            ..Default::default()
        },
    });
    v.push(Case { name: "worst: single letter z", query: q(&["z"]) });
    v.push(Case { name: "no match: zzzqqq", query: q(&["zzzqqq"]) });
    v
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

pub fn run(db: &Path, n: usize, json: bool) {
    let ix = match Index::load(db) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("barq: cannot load index {}: {}", db.display(), e);
            return;
        }
    };
    let st = ix.stats();
    if !json {
        println!(
            "index: {} entries ({} files, {} dirs), {} on disk, loaded in {:.1} ms",
            st.entries,
            st.files,
            st.dirs,
            crate::store::human_bytes(st.index_bytes),
            ix.load_ms
        );
        println!("iterations per query: {}\n", n);
        println!("{:<28} {:>9} {:>9} {:>9} {:>9} {:>10}", "query", "p50 us", "p90 us", "p99 us", "max us", "matches");
    }
    let mut json_rows: Vec<String> = Vec::new();
    for c in cases() {
        for _ in 0..5 {
            let _ = query::search(&ix, &c.query);
        }
        let mut times: Vec<u64> = Vec::with_capacity(n);
        let mut matches = 0usize;
        for _ in 0..n {
            let h = query::search(&ix, &c.query);
            matches = h.total_matches;
            times.push(h.micros.max(1));
        }
        times.sort_unstable();
        let (p50, p90, p99) = (pct(&times, 0.50), pct(&times, 0.90), pct(&times, 0.99));
        let max = *times.last().unwrap();
        if json {
            json_rows.push(format!(
                "{{\"query\":\"{}\",\"p50_us\":{},\"p90_us\":{},\"p99_us\":{},\"max_us\":{},\"matches\":{}}}",
                c.name, p50, p90, p99, max, matches
            ));
        } else {
            println!("{:<28} {:>9} {:>9} {:>9} {:>9} {:>10}", c.name, p50, p90, p99, max, matches);
        }
    }
    if json {
        let mut overall: Vec<u64> = Vec::new();
        let t0 = Instant::now();
        let _ = t0;
        for c in cases() {
            for _ in 0..n {
                overall.push(query::search(&ix, &c.query).micros.max(1));
            }
        }
        overall.sort_unstable();
        println!(
            "{{\"entries\":{},\"files\":{},\"dirs\":{},\"index_bytes\":{},\"load_ms\":{:.3},\"iterations\":{},\"overall_p50_us\":{},\"overall_p99_us\":{},\"cases\":[{}]}}",
            st.entries,
            st.files,
            st.dirs,
            st.index_bytes,
            ix.load_ms,
            n,
            pct(&overall, 0.5),
            pct(&overall, 0.99),
            json_rows.join(",")
        );
    }
}
