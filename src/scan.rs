//! Reading a project folder into a manifest. A cache of size, mtime,
//! ctime and inode per file means only changed files are hashed again.

use crate::hash::{Hash, Hasher};
use crate::ignore::Rules;
use crate::manifest::{Entry, Manifest};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cached {
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub ino: u64,
    pub hash: Hash,
    #[serde(default)]
    pub chunks: Vec<Hash>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    pub files: HashMap<String, Cached>,
}

#[derive(Clone, Debug, Default)]
pub struct Scan {
    pub manifest: Manifest,
    /// Written within the quiet period or while being read: not settled.
    pub busy: Vec<String>,
    /// Could not be read (permissions, odd names); left out.
    pub skipped: Vec<String>,
    /// Ignored files (caches) that exist here, relative paths.
    pub ignored: Vec<String>,
    /// Files hashed this time (not from the cache).
    pub hashed: u64,
    pub hashed_bytes: u64,
}

fn nanos(secs: i64, nsec: i64) -> i64 {
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

pub fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Hash a file in one pass (whole and per chunk), reading it with
/// sequential read-ahead and dropping it from the page cache afterwards.
pub fn hash_file(path: &Path) -> io::Result<(Hash, Vec<Hash>, u64)> {
    use std::os::fd::AsRawFd;
    let mut f = File::open(path)?;
    // SAFETY: valid fd; advice only.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
    let mut h = Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let size = h.size;
    // SAFETY: as above.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    let (whole, chunks) = h.finish();
    Ok((whole, chunks, size))
}

/// Read `dir` as project `project`. `quiet_ns`: a file written less than
/// this long ago counts as busy.
pub fn scan(
    dir: &Path,
    project: &str,
    host: &str,
    rules: &Rules,
    cache: &mut Cache,
    quiet_ns: i64,
) -> io::Result<Scan> {
    let mut rules = rules.clone();
    rules.add_file(dir);
    let mut s = Scan::default();
    let mut files = Vec::new();
    let mut seen: HashMap<String, Cached> = HashMap::new();
    let now = now_nanos();
    walk(
        dir, "", &rules, cache, &mut seen, &mut files, &mut s, now, quiet_ns,
    )?;
    cache.files = seen;
    s.manifest = Manifest::new(project, host, crate::util::now(), files);
    Ok(s)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    dir: &Path,
    rel: &str,
    rules: &Rules,
    cache: &Cache,
    seen: &mut HashMap<String, Cached>,
    out: &mut Vec<Entry>,
    s: &mut Scan,
    now: i64,
    quiet_ns: i64,
) -> io::Result<bool> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if rel.is_empty() => return Err(e),
        Err(_) => {
            s.skipped.push(rel.to_string());
            return Ok(true);
        }
    };
    let mut any = false;
    let mut names: Vec<_> = rd.flatten().collect();
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
            s.skipped
                .push(format!("{rel}/{}", e.file_name().to_string_lossy()));
            any = true;
            continue;
        };
        let path = e.path();
        let r = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = md.file_type();
        // Not managed here at all: not walked, not synced, not carried.
        if rules.pruned(&r) {
            any = true;
            continue;
        }
        if rules.ignored(&r, ft.is_dir()) {
            if ft.is_file() {
                s.ignored.push(r);
            } else if ft.is_dir() {
                collect_ignored(&path, &r, &mut s.ignored);
            }
            any = true;
            continue;
        }
        any = true;
        if ft.is_dir() {
            let had = walk(&path, &r, rules, cache, seen, out, s, now, quiet_ns)?;
            if !had {
                out.push(Entry::dir(&r));
            }
        } else if ft.is_symlink() {
            match fs::read_link(&path) {
                Ok(t) => out.push(Entry::link(&r, &t.to_string_lossy())),
                Err(_) => s.skipped.push(r),
            }
        } else if ft.is_file() {
            let mtime = nanos(md.mtime(), md.mtime_nsec());
            let ctime = nanos(md.ctime(), md.ctime_nsec());
            let exec = md.permissions().mode() & 0o111 != 0;
            if now - mtime.max(ctime) < quiet_ns {
                s.busy.push(r.clone());
            }
            let hit = cache.files.get(&r).filter(|c| {
                c.size == md.len() && c.mtime == mtime && c.ctime == ctime && c.ino == md.ino()
            });
            let c = match hit {
                Some(c) => c.clone(),
                None => match hash_file(&path) {
                    Ok((hash, chunks, size)) => {
                        s.hashed += 1;
                        s.hashed_bytes += size;
                        // Changed while it was read: not settled.
                        let after = fs::symlink_metadata(&path).ok();
                        let stable = after
                            .map(|a| {
                                a.len() == size
                                    && nanos(a.mtime(), a.mtime_nsec()) == mtime
                                    && a.ino() == md.ino()
                            })
                            .unwrap_or(false);
                        if !stable {
                            s.busy.push(r.clone());
                        }
                        Cached {
                            size,
                            mtime,
                            ctime,
                            ino: md.ino(),
                            hash,
                            chunks,
                        }
                    }
                    Err(_) => {
                        s.skipped.push(r);
                        continue;
                    }
                },
            };
            out.push(Entry::file(
                &r,
                c.size,
                mtime,
                exec,
                c.hash,
                c.chunks.clone(),
            ));
            seen.insert(r, c);
        }
        // Sockets, pipes and devices are left out silently.
    }
    s.busy.dedup();
    Ok(any)
}

fn collect_ignored(dir: &Path, rel: &str, out: &mut Vec<String>) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            let r = format!("{rel}/{name}");
            match e.file_type() {
                Ok(t) if t.is_dir() => collect_ignored(&e.path(), &r, out),
                Ok(t) if t.is_file() => out.push(r),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_hashes_once_skips_caches_and_marks_fresh_files_busy() {
        let d = crate::util::test_dir("scan");
        let p = d.join("TFO 2027");
        fs::create_dir_all(p.join("Media/Åkerö")).unwrap();
        fs::create_dir_all(p.join("empty")).unwrap();
        fs::write(p.join("TFO 2027.RPP"), b"<REAPER_PROJECT").unwrap();
        fs::write(p.join("Media/Åkerö/take 1.wav"), vec![7u8; 1000]).unwrap();
        fs::write(p.join("Media/Åkerö/take 1.wav.reapeaks"), b"peaks").unwrap();
        fs::write(p.join("TFO 2027.RPP-bak"), b"old").unwrap();
        std::os::unix::fs::symlink("Media", p.join("link")).unwrap();
        let rules = Rules::new(false);
        let mut cache = Cache::default();
        let s = scan(&p, "reaper/TFO 2027", "othala", &rules, &mut cache, 0).unwrap();
        let names: Vec<&str> = s.manifest.files.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            names,
            vec!["Media/Åkerö/take 1.wav", "TFO 2027.RPP", "empty", "link"]
        );
        assert_eq!(s.hashed, 2);
        assert_eq!(s.ignored.len(), 2);
        let again = scan(&p, "reaper/TFO 2027", "othala", &rules, &mut cache, 0).unwrap();
        assert_eq!(again.hashed, 0);
        assert!(again.manifest.same_content(&s.manifest));
        // A file written just now is busy for a quiet period.
        let busy = scan(
            &p,
            "reaper/TFO 2027",
            "othala",
            &rules,
            &mut cache,
            60_000_000_000,
        )
        .unwrap();
        assert_eq!(busy.busy.len(), 2);
        let _ = fs::remove_dir_all(d);
    }
}
