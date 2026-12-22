//! Live index updates from filesystem events (inotify on Linux, ReadDirectoryChangesW on Windows).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::scan::upsert_path;
use crate::store::Index;

pub fn build_map(ix: &Index) -> HashMap<String, u32> {
    let mut m = HashMap::with_capacity(ix.entries.len() * 2);
    for i in 0..ix.entries.len() as u32 {
        m.insert(ix.path_of(i), i);
    }
    m
}

/// Start watching the index roots. The returned watcher must be kept alive.
pub fn start(
    db: PathBuf,
    ix: Arc<RwLock<Index>>,
    flush_secs: u64,
    verbose: bool,
) -> io::Result<notify::RecommendedWatcher> {
    let roots: Vec<String> = ix.read().unwrap().roots.clone();
    let map = {
        let g = ix.read().unwrap();
        build_map(&g)
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let mut w = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    for r in &roots {
        w.watch(Path::new(r), RecursiveMode::Recursive)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    }

    std::thread::spawn(move || {
        let mut map = map;
        let mut dirty = false;
        let mut changed = 0u64;
        let mut last_flush = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(Ok(ev)) => {
                    for p in ev.paths {
                        let mut g = ix.write().unwrap();
                        if upsert_path(&mut g, &p, &mut map) {
                            dirty = true;
                            changed += 1;
                            if verbose {
                                println!("[barq] changed: {}", p.to_string_lossy());
                            }
                        }
                    }
                }
                Ok(Err(_)) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if dirty && last_flush.elapsed() >= Duration::from_secs(flush_secs) {
                let mut g = ix.write().unwrap();
                match g.save(&db) {
                    Ok(bytes) => {
                        if verbose {
                            println!("[barq] flushed {} entries -> {} bytes", g.len(), bytes);
                        }
                    }
                    Err(e) => eprintln!("[barq] flush failed: {}", e),
                }
                drop(g);
                dirty = false;
                changed = 0;
                last_flush = Instant::now();
            }
        }
        let _ = changed;
    });

    Ok(w)
}
