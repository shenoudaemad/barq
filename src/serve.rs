//! Local web UI + JSON API over a tiny hand-rolled HTTP server.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::query::{self, Kind, Query};
use crate::scan::now_secs;
use crate::store::{fmt_time, json_escape, Index};

const PAGE: &str = include_str!("ui.html");

pub fn run(db: PathBuf, port: u16, with_watch: bool, open: bool) -> std::io::Result<()> {
    let ix = Arc::new(RwLock::new(Index::load(&db)?));
    let _watcher = if with_watch {
        Some(crate::watch::start(db.clone(), ix.clone(), 2, false)?)
    } else {
        None
    };
    {
        // Warm the index into page cache so the first UI query is not 10x slower.
        let g = ix.read().unwrap();
        let warm = Query { terms: vec!["a".to_string()], limit: 1, ..Default::default() };
        let _ = query::search(&g, &warm);
    }
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let url = format!("http://127.0.0.1:{}/", port);
    println!("barq ui: {}", url);
    if open {
        let _ = open_browser(&url);
    }
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let ix = ix.clone();
                std::thread::spawn(move || {
                    let _ = handle(s, ix);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn open_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    let cmd = "xdg-open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let cmd = "xdg-open";
    std::process::Command::new(cmd).arg(url).spawn().map(|_| ())
}

fn handle(mut s: TcpStream, ix: Arc<RwLock<Index>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    // Drain headers.
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let _method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    if path == "/" || path == "/index.html" {
        let body = PAGE.as_bytes();
        write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
        s.write_all(body)?;
        return Ok(());
    }
    if path == "/api/search" {
        let body = api_search(&ix, qs);
        write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
        s.write_all(body.as_bytes())?;
        return Ok(());
    }
    if path == "/api/stats" {
        let g = ix.read().unwrap();
        let st = g.stats();
        let body = format!(
            "{{\"files\":{},\"dirs\":{},\"entries\":{},\"index_bytes\":{},\"total_bytes\":{},\"roots\":[{}]}}",
            st.files,
            st.dirs,
            st.entries,
            st.index_bytes,
            st.total_bytes,
            st.roots.iter().map(|r| format!("\"{}\"", json_escape(r))).collect::<Vec<_>>().join(",")
        );
        write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
        s.write_all(body.as_bytes())?;
        return Ok(());
    }
    let body = "{\"error\":\"not found\"}";
    write!(s, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    s.write_all(body.as_bytes())?;
    Ok(())
}

fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00");
                if let Ok(v) = u8::from_str_radix(h, 16) {
                    out.push(v);
                }
                i += 3;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn params(qs: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.push((urldecode(k), urldecode(v)));
    }
    out
}

fn api_search(ix: &Arc<RwLock<Index>>, qs: &str) -> String {
    let p = params(qs);
    let mut raw = String::new();
    let mut limit = 200usize;
    for (k, v) in &p {
        match k.as_str() {
            "q" => raw = v.clone(),
            "limit" => limit = v.parse().unwrap_or(200),
            _ => {}
        }
    }
    let mut q = Query { limit, ..Default::default() };
    for tok in raw.split_whitespace() {
        if let Some((k, v)) = tok.split_once(':') {
            if query::apply_token(&mut q, k, v) {
                continue;
            }
        }
        q.terms.push(tok.to_ascii_lowercase());
    }
    for (k, v) in &p {
        match k.as_str() {
            "ext" => {
                query::apply_token(&mut q, "ext", v);
            }
            "size" => {
                query::apply_token(&mut q, "size", v);
            }
            "after" => {
                query::apply_token(&mut q, "after", v);
            }
            "before" => {
                query::apply_token(&mut q, "before", v);
            }
            "path" => {
                query::apply_token(&mut q, "path", v);
            }
            "type" => {
                query::apply_token(&mut q, "type", v);
            }
            "regex" => {
                if let Ok(re) = regex::RegexBuilder::new(v).case_insensitive(true).build() {
                    q.regex = Some(re);
                }
            }
            _ => {}
        }
    }
    if q.kind == Kind::Any && p.iter().any(|(k, v)| k == "type" && v == "dir") {
        q.kind = Kind::Dir;
    }
    let _ = now_secs();
    let g = ix.read().unwrap();
    let hits = query::search(&g, &q);
    let mut items = String::new();
    for (n, id) in hits.ids.iter().enumerate() {
        let e = &g.entries[*id as usize];
        if n > 0 {
            items.push(',');
        }
        items.push_str(&format!(
            "{{\"path\":\"{}\",\"name\":\"{}\",\"size\":{},\"dir\":{},\"mtime\":{},\"mtime_str\":\"{}\"}}",
            json_escape(&g.path_of(*id)),
            json_escape(&g.name(*id)),
            e.size,
            e.flags & crate::store::F_DIR != 0,
            e.mtime,
            fmt_time(e.mtime)
        ));
    }
    format!(
        "{{\"query\":\"{}\",\"total\":{},\"shown\":{},\"micros\":{},\"candidates\":{},\"hits\":[{}]}}",
        json_escape(&raw),
        hits.total_matches,
        hits.ids.len(),
        hits.micros,
        hits.candidates,
        items
    )
}
