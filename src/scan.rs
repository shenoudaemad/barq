//! Directory walker: builds the index from one or more roots.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::store::{Entry, Index, F_DIR, F_HIDDEN, NO_PARENT};

pub struct ScanStats {
    pub files: u64,
    pub dirs: u64,
    pub errors: u64,
    pub skipped_symlinks: u64,
    pub elapsed_ms: f64,
}

pub fn mtime_secs(md: &fs::Metadata) -> u32 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

pub fn norm_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.len() > 1 && s.ends_with('/') {
        s[..s.len() - 1].to_string()
    } else {
        s
    }
}

/// Tiny glob: `*` any run, `?` one char. Case-insensitive.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn excluded(name: &str, full: &str, pats: &[String]) -> bool {
    for p in pats {
        if p.contains('/') {
            if glob_match(p, full) || full.contains(p.as_str()) {
                return true;
            }
        } else if glob_match(p, name) {
            return true;
        }
    }
    false
}

pub fn build(roots: &[String], excludes: &[String]) -> (Index, ScanStats) {
    let t0 = Instant::now();
    let mut ix = Index::default();
    let mut st = ScanStats { files: 0, dirs: 0, errors: 0, skipped_symlinks: 0, elapsed_ms: 0.0 };
    let mut stack: Vec<(PathBuf, u32)> = Vec::new();

    for r in roots {
        let p = std::path::absolute(Path::new(r)).unwrap_or_else(|_| PathBuf::from(r));
        if !p.exists() {
            st.errors += 1;
            eprintln!("barq: root does not exist: {}", r);
            continue;
        }
        let (off, len) = ix.push_name(&norm_path(&p));
        let idx = ix.entries.len() as u32;
        ix.entries.push(Entry { name_off: off, name_len: len, parent: NO_PARENT, size: 0, mtime: 0, flags: F_DIR });
        ix.roots.push(norm_path(&p));
        st.dirs += 1;
        stack.push((p, idx));
    }

    while let Some((dir, parent)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => {
                st.errors += 1;
                continue;
            }
        };
        for ent in rd {
            let ent = match ent {
                Ok(e) => e,
                Err(_) => {
                    st.errors += 1;
                    continue;
                }
            };
            let name = ent.file_name().to_string_lossy().into_owned();
            let full = dir.join(&name);
            let fulls = norm_path(&full);
            if excluded(&name, &fulls, excludes) {
                continue;
            }
            let ft = match ent.file_type() {
                Ok(t) => t,
                Err(_) => {
                    st.errors += 1;
                    continue;
                }
            };
            if ft.is_symlink() {
                st.skipped_symlinks += 1;
                continue;
            }
            let md = match ent.metadata() {
                Ok(m) => m,
                Err(_) => {
                    st.errors += 1;
                    continue;
                }
            };
            let mut flags = 0u8;
            if md.is_dir() {
                flags |= F_DIR;
            }
            if name.starts_with('.') {
                flags |= F_HIDDEN;
            }
            let (off, len) = ix.push_name(&name);
            let idx = ix.entries.len() as u32;
            ix.entries.push(Entry {
                name_off: off,
                name_len: len,
                parent,
                size: if md.is_dir() { 0 } else { md.len() },
                mtime: mtime_secs(&md),
                flags,
            });
            if md.is_dir() {
                st.dirs += 1;
                stack.push((full, idx));
            } else {
                st.files += 1;
            }
        }
    }

    ix.rebuild_trigrams();
    st.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    (ix, st)
}

/// Incrementally index a single path into an existing index (used by the watcher).
pub fn upsert_path(ix: &mut Index, full: &Path, map: &mut std::collections::HashMap<String, u32>) -> bool {
    let fulls = norm_path(full);
    let md = match fs::metadata(full) {
        Ok(m) => m,
        Err(_) => {
            if let Some(id) = map.remove(&fulls) {
                ix.entries[id as usize].flags |= crate::store::F_DELETED;
                ix.dirty_tris = true;
                return true;
            }
            return false;
        }
    };
    let name = full.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(&id) = map.get(&fulls) {
        let e = &mut ix.entries[id as usize];
        let changed = e.size != md.len() || e.flags & F_DIR != md.is_dir() as u8;
        e.size = if md.is_dir() { 0 } else { md.len() };
        e.mtime = mtime_secs(&md);
        if changed {
            ix.dirty_tris = true;
        }
        return true;
    }
    // New entry: make sure the parent chain exists.
    let parent_id = match full.parent() {
        Some(p) if !p.as_os_str().is_empty() => match map.get(&norm_path(p)) {
            Some(&id) => id,
            None => {
                // Parent not indexed (e.g. outside roots): create the chain.
                if !ensure_dir(ix, p, map) {
                    return false;
                }
                *map.get(&norm_path(p)).unwrap()
            }
        },
        _ => NO_PARENT,
    };
    let mut flags = 0u8;
    if md.is_dir() {
        flags |= F_DIR;
    }
    if name.starts_with('.') {
        flags |= F_HIDDEN;
    }
    let (off, len) = ix.push_name(&name);
    let id = ix.entries.len() as u32;
    ix.entries.push(Entry {
        name_off: off,
        name_len: len,
        parent: parent_id,
        size: if md.is_dir() { 0 } else { md.len() },
        mtime: mtime_secs(&md),
        flags,
    });
    map.insert(fulls, id);
    ix.dirty_tris = true;
    true
}

fn ensure_dir(ix: &mut Index, p: &Path, map: &mut std::collections::HashMap<String, u32>) -> bool {
    let s = norm_path(p);
    if map.contains_key(&s) {
        return true;
    }
    let parent = match p.parent() {
        Some(pp) if !pp.as_os_str().is_empty() => {
            if !ensure_dir(ix, pp, map) {
                return false;
            }
            *map.get(&norm_path(pp)).unwrap()
        }
        _ => NO_PARENT,
    };
    let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| s.clone());
    let (off, len) = ix.push_name(&name);
    let id = ix.entries.len() as u32;
    ix.entries.push(Entry { name_off: off, name_len: len, parent, size: 0, mtime: 0, flags: F_DIR });
    map.insert(s, id);
    ix.dirty_tris = true;
    true
}

pub fn now_secs() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0)
}
