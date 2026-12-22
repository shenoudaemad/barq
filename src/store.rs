//! On-disk index format: header + deflate-compressed sections.
//! Sections: names blob, packed entries, trigram keys, trigram offsets, trigram postings, roots.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Instant;

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

pub const MAGIC: &[u8; 8] = b"BARQIDX\x01";
pub const VERSION: u32 = 1;
pub const F_DIR: u8 = 1;
pub const F_HIDDEN: u8 = 2;
pub const F_DELETED: u8 = 4;
pub const NO_PARENT: u32 = u32::MAX;
const ENTRY_SIZE: usize = 23;
const SECTIONS: usize = 7;
const HEADER: usize = 24 + SECTIONS * 8;

#[derive(Clone, Copy, Default)]
pub struct Entry {
    pub name_off: u32,
    pub name_len: u16,
    pub parent: u32,
    pub size: u64,
    pub mtime: u32,
    pub flags: u8,
}

pub struct Index {
    pub names: Vec<u8>,
    pub lower: Vec<u8>,
    pub entries: Vec<Entry>,
    pub tri_keys: Vec<u8>,
    pub tri_off: Vec<u32>,
    pub tri_post: Vec<u32>,
    pub exts: Vec<(Vec<u8>, Vec<u32>)>,
    pub roots: Vec<String>,
    pub file_size: u64,
    pub load_ms: f64,
    pub dirty_tris: bool,
}

impl Default for Index {
    fn default() -> Self {
        Index {
            names: Vec::new(),
            lower: Vec::new(),
            entries: Vec::new(),
            tri_keys: Vec::new(),
            tri_off: vec![0],
            tri_post: Vec::new(),
            exts: Vec::new(),
            roots: Vec::new(),
            file_size: 0,
            load_ms: 0.0,
            dirty_tris: false,
        }
    }
}

impl Index {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn name_bytes(&self, i: u32) -> &[u8] {
        let e = &self.entries[i as usize];
        let a = e.name_off as usize;
        &self.names[a..a + e.name_len as usize]
    }

    pub fn lower_bytes(&self, i: u32) -> &[u8] {
        let e = &self.entries[i as usize];
        let a = e.name_off as usize;
        &self.lower[a..a + e.name_len as usize]
    }

    pub fn name(&self, i: u32) -> String {
        String::from_utf8_lossy(self.name_bytes(i)).into_owned()
    }

    /// Push a name into the blob and return (offset, len).
    pub fn push_name(&mut self, s: &str) -> (u32, u16) {
        let off = self.names.len() as u32;
        let b = s.as_bytes();
        self.names.extend_from_slice(b);
        let mut lb = b.to_vec();
        lb.make_ascii_lowercase();
        self.lower.extend_from_slice(&lb);
        (off, b.len().min(u16::MAX as usize) as u16)
    }

    /// Rebuild the full path of entry `i` by walking parents. Root entries store an absolute path.
    pub fn path_of(&self, i: u32) -> String {
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut cur = i;
        let mut guard = 0u32;
        while cur != NO_PARENT && guard < 8192 {
            let e = &self.entries[cur as usize];
            let a = e.name_off as usize;
            parts.push(&self.names[a..a + e.name_len as usize]);
            cur = e.parent;
            guard += 1;
        }
        parts.reverse();
        let mut out = String::new();
        for (k, p) in parts.iter().enumerate() {
            if k > 0 && !out.ends_with('/') {
                out.push('/');
            }
            out.push_str(&String::from_utf8_lossy(p));
        }
        out
    }

    /// Posting list of entries with this extension (lowercase, no dot), if the index has one.
    pub fn ext_postings(&self, ext: &[u8]) -> Option<&[u32]> {
        let mut lo = 0usize;
        let mut hi = self.exts.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.exts[mid].0.as_slice().cmp(ext) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(&self.exts[mid].1),
            }
        }
        None
    }

    pub fn rebuild_trigrams(&mut self) {
        let mut pairs: Vec<u64> = Vec::with_capacity(self.entries.len() * 12);
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & F_DELETED != 0 || e.name_len < 3 {
                continue;
            }
            let a = e.name_off as usize;
            let s = &self.lower[a..a + e.name_len as usize];
            for w in s.windows(3) {
                let tri = ((w[0] as u32) << 16) | ((w[1] as u32) << 8) | (w[2] as u32);
                pairs.push(((tri as u64) << 32) | (i as u64));
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        let mut keys: Vec<u8> = Vec::with_capacity(pairs.len() * 3);
        let mut off: Vec<u32> = Vec::new();
        let mut post: Vec<u32> = Vec::with_capacity(pairs.len());
        let mut cur: u32 = u32::MAX;
        for p in &pairs {
            let tri = (p >> 32) as u32;
            let id = (*p & 0xffff_ffff) as u32;
            if tri != cur {
                cur = tri;
                keys.push((tri >> 16) as u8);
                keys.push((tri >> 8) as u8);
                keys.push(tri as u8);
                off.push(post.len() as u32);
            }
            post.push(id);
        }
        off.push(post.len() as u32);
        self.tri_keys = keys;
        self.tri_off = off;
        self.tri_post = post;

        let mut map: std::collections::HashMap<Vec<u8>, Vec<u32>> = std::collections::HashMap::new();
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & F_DELETED != 0 || e.flags & F_DIR != 0 || e.name_len < 3 {
                continue;
            }
            let a = e.name_off as usize;
            let n = &self.lower[a..a + e.name_len as usize];
            if let Some(p) = n.iter().rposition(|&c| c == b'.') {
                if p + 1 < n.len() && p > 0 {
                    map.entry(n[p + 1..].to_vec()).or_default().push(i as u32);
                }
            }
        }
        let mut exts: Vec<(Vec<u8>, Vec<u32>)> = map.into_iter().collect();
        exts.sort_by(|a, b| a.0.cmp(&b.0));
        self.exts = exts;
    }

    pub fn postings(&self, t: [u8; 3]) -> Option<&[u32]> {
        let n = self.tri_off.len().saturating_sub(1);
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let k = &self.tri_keys[mid * 3..mid * 3 + 3];
            if k < &t[..] {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < n && self.tri_keys[lo * 3..lo * 3 + 3] == t[..] {
            let a = self.tri_off[lo] as usize;
            let b = self.tri_off[lo + 1] as usize;
            Some(&self.tri_post[a..b])
        } else {
            None
        }
    }

    pub fn trigram_count(&self) -> usize {
        self.tri_off.len().saturating_sub(1)
    }

    /// Drop tombstoned entries and remap parent links.
    pub fn compact(&mut self) -> usize {
        let mut remap: Vec<u32> = vec![u32::MAX; self.entries.len()];
        let mut kept: Vec<Entry> = Vec::with_capacity(self.entries.len());
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & F_DELETED == 0 {
                remap[i] = kept.len() as u32;
                kept.push(*e);
            }
        }
        let removed = self.entries.len() - kept.len();
        if removed > 0 {
            for e in kept.iter_mut() {
                if e.parent != NO_PARENT {
                    e.parent = remap[e.parent as usize];
                }
            }
            self.entries = kept;
            self.dirty_tris = true;
        }
        removed
    }

    pub fn save(&mut self, path: &Path) -> io::Result<u64> {
        self.compact();
        if self.dirty_tris {
            self.rebuild_trigrams();
            self.dirty_tris = false;
        }
        let raw: Vec<Vec<u8>> = vec![
            self.names.clone(),
            pack_entries(&self.entries),
            self.tri_keys.clone(),
            pack_u32(&self.tri_off),
            pack_u32_delta(&self.tri_post),
            self.roots.join("\n").into_bytes(),
            pack_exts(&self.exts),
        ];
        let mut comp: Vec<Vec<u8>> = Vec::with_capacity(SECTIONS);
        for s in &raw {
            let mut e = DeflateEncoder::new(Vec::new(), Compression::new(1));
            e.write_all(s)?;
            comp.push(e.finish()?);
        }
        let mut out: Vec<u8> = Vec::with_capacity(HEADER + comp.iter().map(|c| c.len()).sum::<usize>());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.roots.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for i in 0..SECTIONS {
            out.extend_from_slice(&(raw[i].len() as u32).to_le_bytes());
            out.extend_from_slice(&(comp[i].len() as u32).to_le_bytes());
        }
        for c in &comp {
            out.extend_from_slice(c);
        }
        if let Some(p) = path.parent() {
            if !p.as_os_str().is_empty() {
                fs::create_dir_all(p)?;
            }
        }
        let tmp = path.with_extension("barq.tmp");
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, path)?;
        self.file_size = out.len() as u64;
        Ok(out.len() as u64)
    }

    pub fn load(path: &Path) -> io::Result<Index> {
        let t0 = Instant::now();
        let data = fs::read(path)?;
        let file_size = data.len() as u64;
        if data.len() < HEADER || &data[0..8] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a barq index file"));
        }
        let ver = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if ver != VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported index version"));
        }
        let count = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        let mut off = HEADER;
        let mut secs: Vec<Vec<u8>> = Vec::with_capacity(SECTIONS);
        for i in 0..SECTIONS {
            let h = 24 + i * 8;
            let raw = u32::from_le_bytes(data[h..h + 4].try_into().unwrap()) as usize;
            let clen = u32::from_le_bytes(data[h + 4..h + 8].try_into().unwrap()) as usize;
            if off + clen > data.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated index"));
            }
            let mut d = DeflateDecoder::new(&data[off..off + clen]);
            let mut v = Vec::with_capacity(raw);
            d.read_to_end(&mut v)?;
            off += clen;
            secs.push(v);
        }
        let names = secs[0].clone();
        let mut lower = names.clone();
        lower.make_ascii_lowercase();
        let entries = unpack_entries(&secs[1], count);
        let tri_keys = secs[2].clone();
        let tri_off = unpack_u32(&secs[3]);
        let tri_post = unpack_u32_delta(&secs[4]);
        let exts = unpack_exts(&secs[6]);
        let roots: Vec<String> = String::from_utf8_lossy(&secs[5])
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(Index { names, lower, entries, tri_keys, tri_off, tri_post, exts, roots, file_size, load_ms, dirty_tris: false })
    }

    pub fn stats(&self) -> Stats {
        let mut files = 0u64;
        let mut dirs = 0u64;
        let mut bytes = 0u64;
        let mut deleted = 0u64;
        for e in &self.entries {
            if e.flags & F_DELETED != 0 {
                deleted += 1;
                continue;
            }
            if e.flags & F_DIR != 0 {
                dirs += 1;
            } else {
                files += 1;
                bytes += e.size;
            }
        }
        Stats {
            entries: self.entries.len() as u64,
            files,
            dirs,
            deleted,
            total_bytes: bytes,
            index_bytes: self.file_size,
            names_bytes: self.names.len() as u64,
            trigrams: self.trigram_count() as u64,
            postings: self.tri_post.len() as u64,
            extensions: self.exts.len() as u64,
            roots: self.roots.clone(),
        }
    }
}

pub struct Stats {
    pub entries: u64,
    pub files: u64,
    pub dirs: u64,
    pub deleted: u64,
    pub total_bytes: u64,
    pub index_bytes: u64,
    pub names_bytes: u64,
    pub trigrams: u64,
    pub postings: u64,
    pub extensions: u64,
    pub roots: Vec<String>,
}

fn pack_entries(entries: &[Entry]) -> Vec<u8> {
    let mut v = Vec::with_capacity(entries.len() * ENTRY_SIZE);
    for e in entries {
        v.extend_from_slice(&e.name_off.to_le_bytes());
        v.extend_from_slice(&e.name_len.to_le_bytes());
        v.extend_from_slice(&e.parent.to_le_bytes());
        v.extend_from_slice(&e.size.to_le_bytes());
        v.extend_from_slice(&e.mtime.to_le_bytes());
        v.push(e.flags);
    }
    v
}

fn unpack_entries(buf: &[u8], count: usize) -> Vec<Entry> {
    let mut out = Vec::with_capacity(count);
    let mut o = 0usize;
    for _ in 0..count {
        if o + ENTRY_SIZE > buf.len() {
            break;
        }
        let name_off = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
        let name_len = u16::from_le_bytes(buf[o + 4..o + 6].try_into().unwrap());
        let parent = u32::from_le_bytes(buf[o + 6..o + 10].try_into().unwrap());
        let size = u64::from_le_bytes(buf[o + 10..o + 18].try_into().unwrap());
        let mtime = u32::from_le_bytes(buf[o + 18..o + 22].try_into().unwrap());
        let flags = buf[o + 22];
        out.push(Entry { name_off, name_len, parent, size, mtime, flags });
        o += ENTRY_SIZE;
    }
    out
}

fn pack_u32_delta(v: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 2);
    let mut prev = 0u32;
    for &x in v {
        let mut d = x.wrapping_sub(prev);
        prev = x;
        loop {
            let b = (d & 0x7f) as u8;
            d >>= 7;
            if d == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    out
}

fn unpack_u32_delta(buf: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(buf.len());
    let mut prev = 0u32;
    let mut shift = 0u32;
    let mut cur = 0u32;
    for &b in buf {
        cur |= ((b & 0x7f) as u32) << shift;
        if b & 0x80 == 0 {
            let v = prev.wrapping_add(cur);
            out.push(v);
            prev = v;
            cur = 0;
            shift = 0;
        } else {
            shift += 7;
            if shift > 28 {
                break;
            }
        }
    }
    out
}

fn pack_exts(exts: &[(Vec<u8>, Vec<u32>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(exts.len() * 24);
    out.extend_from_slice(&(exts.len() as u32).to_le_bytes());
    for (name, ids) in exts {
        let n = name.len().min(255);
        out.push(n as u8);
        out.extend_from_slice(&name[..n]);
        out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
        out.extend_from_slice(&pack_u32_delta(ids));
    }
    out
}

fn unpack_exts(buf: &[u8]) -> Vec<(Vec<u8>, Vec<u32>)> {
    let mut out = Vec::new();
    if buf.len() < 4 {
        return out;
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut o = 4usize;
    for _ in 0..count {
        if o >= buf.len() {
            break;
        }
        let n = buf[o] as usize;
        o += 1;
        if o + n + 4 > buf.len() {
            break;
        }
        let name = buf[o..o + n].to_vec();
        o += n;
        let cnt = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
        o += 4;
        let start = o;
        let mut seen = 0usize;
        while seen < cnt && o < buf.len() {
            if buf[o] & 0x80 == 0 {
                seen += 1;
            }
            o += 1;
        }
        let ids = unpack_u32_delta(&buf[start..o]);
        out.push((name, ids));
    }
    out
}

fn pack_u32(v: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn unpack_u32(buf: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(buf.len() / 4);
    let mut o = 0;
    while o + 4 <= buf.len() {
        out.push(u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()));
        o += 4;
    }
    out
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn fmt_time(secs: u32) -> String {
    let days = secs as i64 / 86400;
    let rem = secs as i64 % 86400;
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, rem / 3600, (rem % 3600) / 60)
}

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", b, U[0])
    } else {
        format!("{:.1} {}", v, U[i])
    }
}
