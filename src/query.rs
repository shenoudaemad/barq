//! Query parsing and the search engine.

use std::time::Instant;

use regex::Regex;

use crate::store::{days_from_civil, F_DELETED, F_DIR, Index};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Any,
    File,
    Dir,
}

pub struct Query {
    pub terms: Vec<String>,
    pub ext: Vec<String>,
    pub path_terms: Vec<String>,
    pub size_min: Option<u64>,
    pub size_max: Option<u64>,
    pub after: Option<u32>,
    pub before: Option<u32>,
    pub kind: Kind,
    pub regex: Option<Regex>,
    pub limit: usize,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            terms: Vec::new(),
            ext: Vec::new(),
            path_terms: Vec::new(),
            size_min: None,
            size_max: None,
            after: None,
            before: None,
            kind: Kind::Any,
            regex: None,
            limit: 100,
        }
    }
}

pub struct Hits {
    pub ids: Vec<u32>,
    pub total_matches: usize,
    pub candidates: usize,
    pub scanned: usize,
    pub micros: u64,
}

pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(v) = s.strip_suffix("kb").or_else(|| s.strip_suffix("k")) {
        (v, 1024u64)
    } else if let Some(v) = s.strip_suffix("mb").or_else(|| s.strip_suffix("m")) {
        (v, 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("gb").or_else(|| s.strip_suffix("g")) {
        (v, 1024 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix('b') {
        (v, 1)
    } else {
        (s.as_str(), 1)
    };
    num.trim().parse::<f64>().ok().map(|n| (n * mult as f64) as u64)
}

/// Accepts `>1mb`, `<10k`, `=0`, `1mb..10mb`.
pub fn parse_size_spec(spec: &str) -> Option<(Option<u64>, Option<u64>)> {
    let s = spec.trim();
    if let Some((a, b)) = s.split_once("..") {
        let lo = if a.trim().is_empty() { None } else { parse_size(a) };
        let hi = if b.trim().is_empty() { None } else { parse_size(b) };
        return Some((lo, hi));
    }
    if let Some(v) = s.strip_prefix(">=") {
        return parse_size(v).map(|n| (Some(n), None));
    }
    if let Some(v) = s.strip_prefix('>') {
        return parse_size(v).map(|n| (Some(n + 1), None));
    }
    if let Some(v) = s.strip_prefix("<=") {
        return parse_size(v).map(|n| (None, Some(n)));
    }
    if let Some(v) = s.strip_prefix('<') {
        return parse_size(v).map(|n| (None, Some(n.saturating_sub(1))));
    }
    if let Some(v) = s.strip_prefix('=') {
        return parse_size(v).map(|n| (Some(n), Some(n)));
    }
    parse_size(s).map(|n| (Some(n), Some(n)))
}

pub fn parse_date(s: &str, now: u32) -> Option<u32> {
    let s = s.trim().to_ascii_lowercase();
    if s == "today" {
        return Some(now - now % 86400);
    }
    if s == "yesterday" {
        return Some(now - now % 86400 - 86400);
    }
    if let Some(d) = s.strip_suffix('d') {
        if let Ok(n) = d.parse::<i64>() {
            return Some((now as i64 - n * 86400).max(0) as u32);
        }
    }
    if let Some(w) = s.strip_suffix('w') {
        if let Ok(n) = w.parse::<i64>() {
            return Some((now as i64 - n * 7 * 86400).max(0) as u32);
        }
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 3 {
        let y: i64 = parts[0].parse().ok()?;
        let m: u32 = parts[1].parse().ok()?;
        let d: u32 = parts[2].parse().ok()?;
        return Some((days_from_civil(y, m, d) * 86400).max(0) as u32);
    }
    None
}

/// Apply one `key:value` token. Returns false when the key is unknown.
pub fn apply_token(q: &mut Query, key: &str, val: &str) -> bool {
    match key {
        "ext" | "ext:" => {
            for e in val.split(',') {
                let e = e.trim().trim_start_matches('.').to_ascii_lowercase();
                if !e.is_empty() {
                    q.ext.push(e);
                }
            }
            true
        }
        "size" => {
            if let Some((lo, hi)) = parse_size_spec(val) {
                q.size_min = lo;
                q.size_max = hi;
            }
            true
        }
        "after" | "newer" => {
            if let Some(t) = parse_date(val, crate::scan::now_secs()) {
                q.after = Some(t);
            }
            true
        }
        "before" | "older" => {
            if let Some(t) = parse_date(val, crate::scan::now_secs()) {
                q.before = Some(t);
            }
            true
        }
        "name" => {
            let v = val.to_ascii_lowercase();
            if !v.is_empty() {
                q.terms.push(v);
            }
            true
        }
        "path" | "in" => {
            let v = val.to_ascii_lowercase();
            if !v.is_empty() {
                q.path_terms.push(v);
            }
            true
        }
        "type" => {
            q.kind = match val.to_ascii_lowercase().as_str() {
                "dir" | "folder" | "d" => Kind::Dir,
                "file" | "f" => Kind::File,
                _ => Kind::Any,
            };
            true
        }
        _ => false,
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0usize;
    while i <= last {
        if hay[i] == first && &hay[i..i + needle.len()] == needle {
            return true;
        }
        i += 1;
    }
    false
}

fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(a[i]);
            i += 1;
            j += 1;
        } else if a[i] < b[j] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(a[i]);
            i += 1;
            j += 1;
        } else if a[i] < b[j] {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

fn candidates(ix: &Index, q: &Query) -> Option<Vec<u32>> {
    if ix.dirty_tris {
        return None;
    }
    let mut acc: Option<Vec<u32>> = None;

    if !q.ext.is_empty() {
        let mut ext_set: Option<Vec<u32>> = None;
        for e in &q.ext {
            let p = match ix.ext_postings(e.as_bytes()) {
                Some(p) => p,
                None => return Some(Vec::new()),
            };
            ext_set = Some(match ext_set {
                None => p.to_vec(),
                Some(prev) => union(&prev, p),
            });
        }
        if let Some(es) = ext_set {
            acc = Some(es);
        }
    }
    for t in &q.terms {
        let b = t.as_bytes();
        if b.len() < 3 {
            continue;
        }
        let mut term_set: Option<Vec<u32>> = None;
        for w in b.windows(3) {
            let tri = [w[0], w[1], w[2]];
            let p = match ix.postings(tri) {
                Some(p) => p,
                None => return Some(Vec::new()),
            };
            term_set = Some(match term_set {
                None => p.to_vec(),
                Some(prev) => {
                    if prev.len() <= p.len() {
                        intersect(&prev, p)
                    } else {
                        intersect(p, &prev)
                    }
                }
            });
            if term_set.as_ref().map(|v| v.is_empty()).unwrap_or(false) {
                return Some(Vec::new());
            }
        }
        if let Some(ts) = term_set {
            acc = Some(match acc {
                None => ts,
                Some(prev) => {
                    if prev.len() <= ts.len() {
                        intersect(&prev, &ts)
                    } else {
                        intersect(&ts, &prev)
                    }
                }
            });
        }
    }
    acc
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0usize;
    while i <= last {
        if hay[i].to_ascii_lowercase() == first {
            let mut k = 1usize;
            while k < needle.len() && hay[i + k].to_ascii_lowercase() == needle[k] {
                k += 1;
            }
            if k == needle.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Reconstruct the full path into `buf` without allocating per call.
fn path_into(ix: &Index, i: u32, chain: &mut Vec<u32>, buf: &mut Vec<u8>) {
    chain.clear();
    buf.clear();
    let mut cur = i;
    let mut guard = 0u32;
    while cur != crate::store::NO_PARENT && guard < 8192 {
        chain.push(cur);
        cur = ix.entries[cur as usize].parent;
        guard += 1;
    }
    for (k, &id) in chain.iter().rev().enumerate() {
        let e = &ix.entries[id as usize];
        let a = e.name_off as usize;
        let nm = &ix.names[a..a + e.name_len as usize];
        if k > 0 && !buf.ends_with(b"/") {
            buf.push(b'/');
        }
        buf.extend_from_slice(nm);
    }
}

fn matches(ix: &Index, q: &Query, i: u32, chain: &mut Vec<u32>, pbuf: &mut Vec<u8>) -> bool {
    let e = &ix.entries[i as usize];
    if e.flags & F_DELETED != 0 {
        return false;
    }
    match q.kind {
        Kind::File if e.flags & F_DIR != 0 => return false,
        Kind::Dir if e.flags & F_DIR == 0 => return false,
        _ => {}
    }
    if let Some(lo) = q.size_min {
        if e.size < lo {
            return false;
        }
    }
    if let Some(hi) = q.size_max {
        if e.size > hi {
            return false;
        }
    }
    if let Some(a) = q.after {
        if e.mtime < a {
            return false;
        }
    }
    if let Some(b) = q.before {
        if e.mtime > b {
            return false;
        }
    }
    if !q.ext.is_empty() {
        let n = ix.lower_bytes(i);
        let ext: &[u8] = match n.iter().rposition(|&c| c == b'.') {
            Some(p) if p + 1 < n.len() => &n[p + 1..],
            _ => &n[0..0],
        };
        if !q.ext.iter().any(|x| x.as_bytes() == ext) {
            return false;
        }
    }
    let name = ix.lower_bytes(i);
    for t in &q.terms {
        if !contains(name, t.as_bytes()) {
            return false;
        }
    }
    if let Some(re) = &q.regex {
        let nm = std::str::from_utf8(ix.name_bytes(i)).unwrap_or("");
        if !re.is_match(nm) {
            return false;
        }
    }
    if !q.path_terms.is_empty() {
        path_into(ix, i, chain, pbuf);
        for t in &q.path_terms {
            if !contains_ci(pbuf, t.as_bytes()) {
                return false;
            }
        }
    }
    true
}

pub fn search(ix: &Index, q: &Query) -> Hits {
    let t0 = Instant::now();
    let cand = candidates(ix, q);
    let cand_len = cand.as_ref().map(|c| c.len()).unwrap_or(0);
    let mut out: Vec<u32> = Vec::new();
    let mut scanned = 0usize;
    let mut chain: Vec<u32> = Vec::with_capacity(16);
    let mut pbuf: Vec<u8> = Vec::with_capacity(256);

    match &cand {
        Some(ids) => {
            scanned = ids.len();
            for &i in ids {
                if matches(ix, q, i, &mut chain, &mut pbuf) {
                    out.push(i);
                }
            }
        }
        None => {
            scanned = ix.entries.len();
            for i in 0..ix.entries.len() as u32 {
                if matches(ix, q, i, &mut chain, &mut pbuf) {
                    out.push(i);
                }
            }
        }
    }

    let total = out.len();
    if q.limit > 0 && out.len() > q.limit {
        let k = q.limit;
        out.select_nth_unstable_by(k, |&a, &b| cmp(ix, a, b));
        out.truncate(k);
    }
    out.sort_by(|&a, &b| cmp(ix, a, b));
    let micros = t0.elapsed().as_micros() as u64;
    Hits { ids: out, total_matches: total, candidates: cand_len, scanned, micros }
}

fn cmp(ix: &Index, a: u32, b: u32) -> std::cmp::Ordering {
    let ea = &ix.entries[a as usize];
    let eb = &ix.entries[b as usize];
    ea.name_len
        .cmp(&eb.name_len)
        .then_with(|| eb.mtime.cmp(&ea.mtime))
        .then_with(|| a.cmp(&b))
}
