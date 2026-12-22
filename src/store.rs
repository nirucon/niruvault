//! The server's store: content-addressed objects, one append-only log per
//! project, soft locks. See docs/DESIGN.md.

use crate::hash::Hash;
use crate::manifest::Manifest;
use crate::proto::{Conflict, DuInfo, Head, Lock, LogEntry};
use crate::util::{fsync_dir, now, write_atomic};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const STORE_FORMAT: &str = "niruvault-store 1";
/// Objects younger than this are never collected (a push may be uploading).
pub const GC_GRACE: i64 = 24 * 3600;

/// The log kinds that make a version the head.
pub fn sets_head(kind: &str) -> bool {
    matches!(kind, "commit" | "restore" | "import" | "resolve")
}

/// The log kinds that carry a version.
pub fn has_version(kind: &str) -> bool {
    sets_head(kind) || kind == "keep"
}

pub struct Store {
    pub root: PathBuf,
}

/// An exclusive flock on the store, released on drop.
pub struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: valid descriptor owned by self.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

pub enum CommitResult {
    Done(u64, Hash),
    Moved(Option<Hash>, bool),
}

impl Store {
    /// Open the store, creating it when the folder is empty or missing.
    pub fn open(root: &Path) -> io::Result<Store> {
        fs::create_dir_all(root)?;
        let marker = root.join("VAULT");
        match fs::read_to_string(&marker) {
            Ok(s) if s.trim() == STORE_FORMAT => {}
            Ok(s) => {
                return Err(io::Error::other(format!(
                    "{} is a store of another format ({})",
                    root.display(),
                    s.trim()
                )))
            }
            Err(_) => {
                let has_other = fs::read_dir(root)?.flatten().any(|e| {
                    let n = e.file_name();
                    !matches!(
                        n.to_str(),
                        Some("objects" | "projects" | "tmp" | "lock" | "VAULT")
                    )
                });
                if has_other {
                    return Err(io::Error::other(format!(
                        "{} is not empty and not a NIRUVAULT store",
                        root.display()
                    )));
                }
                write_atomic(&marker, format!("{STORE_FORMAT}\n").as_bytes())?;
            }
        }
        for d in ["objects", "projects", "tmp"] {
            fs::create_dir_all(root.join(d))?;
        }
        Ok(Store {
            root: root.to_path_buf(),
        })
    }

    pub fn lock(&self) -> io::Result<Guard> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        // SAFETY: valid descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Guard(f))
    }

    pub fn obj_path(&self, h: &Hash) -> PathBuf {
        let x = h.hex();
        self.root.join("objects").join(&x[..2]).join(&x[2..])
    }

    pub fn has(&self, h: &Hash) -> bool {
        self.obj_path(h).exists()
    }

    /// Store one object after checking its hash. Already there: nothing to do.
    pub fn put(&self, h: &Hash, data: &[u8]) -> io::Result<()> {
        if Hash::of(data) != *h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {} does not match its hash", h.short()),
            ));
        }
        let path = self.obj_path(h);
        if path.exists() {
            return Ok(());
        }
        let dir = path.parent().unwrap_or(&self.root);
        if !dir.exists() {
            fs::create_dir_all(dir)?;
            fsync_dir(&self.root.join("objects"))?;
        }
        let tmp = self
            .root
            .join("tmp")
            .join(format!("{}.{}", h.hex(), std::process::id()));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        fsync_dir(dir)
    }

    pub fn get(&self, h: &Hash) -> io::Result<Vec<u8>> {
        let data = fs::read(self.obj_path(h))?;
        if Hash::of(&data) != *h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {} is damaged on the server", h.short()),
            ));
        }
        Ok(data)
    }

    pub fn key(project: &str) -> String {
        Hash::of(project.as_bytes()).hex()[..32].to_string()
    }

    fn pdir(&self, project: &str) -> PathBuf {
        self.root.join("projects").join(Self::key(project))
    }

    pub fn read_log(&self, project: &str) -> Vec<LogEntry> {
        read_log_file(&self.pdir(project).join("log"))
    }

    /// Append one entry under the store lock (the caller holds it). Gives
    /// the entry its sequence number.
    fn append(&self, project: &str, mut e: LogEntry) -> io::Result<u64> {
        let dir = self.pdir(project);
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            write_atomic(&dir.join("name"), project.as_bytes())?;
            fsync_dir(&self.root.join("projects"))?;
        }
        let path = dir.join("log");
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        // Cut a torn last line (a crash mid-append).
        let len = f.metadata()?.len();
        if len > 0 {
            let mut last = [0u8; 1];
            f.seek(SeekFrom::Start(len - 1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                let mut all = String::new();
                f.seek(SeekFrom::Start(0))?;
                f.read_to_string(&mut all)?;
                let keep = all.rfind('\n').map(|i| i + 1).unwrap_or(0);
                f.set_len(keep as u64)?;
            }
        }
        let last_seq = read_log_file(&path).last().map(|e| e.seq).unwrap_or(0);
        e.seq = last_seq + 1;
        if e.time == 0 {
            e.time = now();
        }
        let mut line = serde_json::to_vec(&e).map_err(io::Error::other)?;
        line.push(b'\n');
        f.write_all(&line)?;
        f.sync_all()?;
        Ok(e.seq)
    }

    pub fn head(&self, project: &str) -> Head {
        let mut h = head_from_log(project, &self.read_log(project));
        h.lock = self.lock_of(project);
        h
    }

    pub fn projects(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Ok(rd) = fs::read_dir(self.root.join("projects")) {
            for e in rd.flatten() {
                if let Ok(name) = fs::read_to_string(e.path().join("name")) {
                    if e.path().join("log").exists() {
                        v.push(name);
                    }
                }
            }
        }
        v.sort();
        v
    }

    pub fn heads(&self) -> Vec<Head> {
        self.projects().iter().map(|p| self.head(p)).collect()
    }

    /// A project's name from its folder key (for the watcher).
    pub fn name_of_key(&self, key: &str) -> Option<String> {
        fs::read_to_string(self.root.join("projects").join(key).join("name")).ok()
    }

    fn check_manifest(&self, project: &str, data: &[u8]) -> io::Result<Manifest> {
        let m = Manifest::from_bytes(data).map_err(io::Error::other)?;
        if m.to_bytes() != data {
            return Err(io::Error::other("manifest is not in canonical form"));
        }
        if m.project != project {
            return Err(io::Error::other(format!(
                "manifest is for {:?}, not {project:?}",
                m.project
            )));
        }
        let missing = m.all_chunks().iter().filter(|c| !self.has(c)).count();
        if missing > 0 {
            return Err(io::Error::other(format!(
                "missing {missing} chunks: upload them first"
            )));
        }
        Ok(m)
    }

    /// A new head, if the head is still `expected`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &self,
        project: &str,
        expected: Option<Hash>,
        kind: &str,
        host: &str,
        message: &str,
        settles: Option<String>,
        data: &[u8],
    ) -> io::Result<CommitResult> {
        if !sets_head(kind) {
            return Err(io::Error::other(format!("{kind} is not a commit kind")));
        }
        let m = self.check_manifest(project, data)?;
        let id = Hash::of(data);
        let _g = self.lock()?;
        let head = head_from_log(project, &self.read_log(project));
        if head.head != expected {
            return Ok(CommitResult::Moved(head.head, head.trashed));
        }
        self.put(&id, data)?;
        let seq = self.append(
            project,
            LogEntry {
                kind: kind.into(),
                v: Some(id),
                parent: m.parent,
                host: host.into(),
                ctime: m.time,
                files: m.file_count() as u64,
                bytes: m.bytes(),
                msg: message.into(),
                settles,
                ..LogEntry::default()
            },
        )?;
        Ok(CommitResult::Done(seq, id))
    }

    /// Keep a version beside the head (a conflict of `host`).
    pub fn keep(
        &self,
        project: &str,
        base: Option<Hash>,
        host: &str,
        data: &[u8],
    ) -> io::Result<(u64, Hash)> {
        let m = self.check_manifest(project, data)?;
        let id = Hash::of(data);
        let _g = self.lock()?;
        self.put(&id, data)?;
        let seq = self.append(
            project,
            LogEntry {
                kind: "keep".into(),
                v: Some(id),
                parent: base,
                host: host.into(),
                ctime: m.time,
                files: m.file_count() as u64,
                bytes: m.bytes(),
                ..LogEntry::default()
            },
        )?;
        Ok((seq, id))
    }

    pub fn settle(&self, project: &str, host: &str) -> io::Result<u64> {
        let _g = self.lock()?;
        self.append(
            project,
            LogEntry {
                kind: "settle".into(),
                host: host.into(),
                settles: Some(host.into()),
                ..LogEntry::default()
            },
        )
    }

    pub fn trash(
        &self,
        project: &str,
        expected: Option<Hash>,
        host: &str,
    ) -> io::Result<CommitResult> {
        let _g = self.lock()?;
        let head = head_from_log(project, &self.read_log(project));
        if head.head != expected || head.head.is_none() {
            return Ok(CommitResult::Moved(head.head, head.trashed));
        }
        if head.trashed {
            return Ok(CommitResult::Done(
                head.seq,
                head.head.unwrap_or(Hash([0; 32])),
            ));
        }
        let seq = self.append(
            project,
            LogEntry {
                kind: "trash".into(),
                v: head.head,
                host: host.into(),
                ..LogEntry::default()
            },
        )?;
        let _ = fs::remove_file(self.pdir(project).join("lock"));
        Ok(CommitResult::Done(seq, head.head.unwrap_or(Hash([0; 32]))))
    }

    pub fn lock_of(&self, project: &str) -> Option<Lock> {
        let s = fs::read_to_string(self.pdir(project).join("lock")).ok()?;
        let l: Lock = serde_json::from_str(&s).ok()?;
        (l.expires > now()).then_some(l)
    }

    /// Set the soft lock (the latest opener holds it); returns the lock
    /// another host held before, if any.
    pub fn set_lock(
        &self,
        project: &str,
        host: &str,
        app: &str,
        ttl: i64,
    ) -> io::Result<(Lock, Option<Lock>)> {
        let _g = self.lock()?;
        let dir = self.pdir(project);
        if !dir.join("log").exists() {
            return Err(io::Error::other("no such project in the vault"));
        }
        let prev = self.lock_of(project);
        let t = now();
        let since = match &prev {
            Some(p) if p.host == host && p.app == app => p.since,
            _ => t,
        };
        let l = Lock {
            host: host.into(),
            app: app.into(),
            since,
            expires: t + ttl.clamp(60, 7 * 86400),
        };
        write_atomic(
            &dir.join("lock"),
            &serde_json::to_vec(&l).map_err(io::Error::other)?,
        )?;
        Ok((l, prev.filter(|p| p.host != host)))
    }

    pub fn unlock(&self, project: &str, host: &str) -> io::Result<()> {
        let _g = self.lock()?;
        let path = self.pdir(project).join("lock");
        if let Ok(s) = fs::read_to_string(&path) {
            if let Ok(l) = serde_json::from_str::<Lock>(&s) {
                if l.host == host {
                    fs::remove_file(&path)?;
                }
            }
        }
        Ok(())
    }

    /// Thin old versions: all of the last 30 days, one per day to 90 days,
    /// then one per week. Heads, open conflicts and trashed projects' last
    /// versions stay.
    pub fn prune(&self, dry: bool) -> io::Result<(u64, u64)> {
        let _g = self.lock()?;
        let t = now();
        let (mut pruned, mut kept) = (0u64, 0u64);
        for p in self.projects() {
            let log = self.read_log(&p);
            let head = head_from_log(&p, &log);
            let protect: HashSet<Hash> = head
                .head
                .into_iter()
                .chain(head.conflicts.iter().map(|c| c.v))
                .collect();
            let mut buckets: HashSet<(u8, i64)> = HashSet::new();
            let mut keep_line = vec![true; log.len()];
            // Newest first, so each bucket keeps its newest version.
            for (i, e) in log.iter().enumerate().rev() {
                let Some(v) = e.v else { continue };
                if !has_version(&e.kind) || protect.contains(&v) {
                    continue;
                }
                let age = t - e.time;
                let bucket = if age <= 30 * 86400 {
                    continue;
                } else if age <= 90 * 86400 {
                    (1u8, e.time.div_euclid(86400))
                } else {
                    (2u8, e.time.div_euclid(7 * 86400))
                };
                if !buckets.insert(bucket) {
                    keep_line[i] = false;
                }
            }
            let n = keep_line.iter().filter(|k| !**k).count() as u64;
            pruned += n;
            kept += log.iter().filter(|e| has_version(&e.kind)).count() as u64 - n;
            if n > 0 && !dry {
                let mut text = Vec::new();
                for (e, k) in log.iter().zip(&keep_line) {
                    if *k {
                        text.extend(serde_json::to_vec(e).map_err(io::Error::other)?);
                        text.push(b'\n');
                    }
                }
                write_atomic(&self.pdir(&p).join("log"), &text)?;
            }
        }
        Ok((pruned, kept))
    }

    /// Delete objects no logged version needs (older than the grace time).
    pub fn gc(&self, dry: bool) -> io::Result<(u64, u64)> {
        let _g = self.lock()?;
        let mut live: HashSet<Hash> = HashSet::new();
        for p in self.projects() {
            for e in self.read_log(&p) {
                if let Some(v) = e.v {
                    if live.insert(v) {
                        if let Ok(data) = self.get(&v) {
                            if let Ok(m) = Manifest::from_bytes(&data) {
                                live.extend(m.all_chunks());
                            }
                        } else {
                            // A version we cannot read: be safe, collect nothing.
                            return Err(io::Error::other(format!(
                                "version {} unreadable; nothing collected",
                                v.short()
                            )));
                        }
                    }
                }
            }
        }
        let t = now();
        let (mut n, mut bytes) = (0u64, 0u64);
        let old = |m: &fs::Metadata| {
            let mt = m
                .modified()
                .ok()
                .and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok());
            mt.map(|d| t - d.as_secs() as i64 > GC_GRACE)
                .unwrap_or(false)
        };
        for fan in fs::read_dir(self.root.join("objects"))?.flatten() {
            let Ok(rd) = fs::read_dir(fan.path()) else {
                continue;
            };
            let prefix = fan.file_name().to_string_lossy().to_string();
            for o in rd.flatten() {
                let name = format!("{prefix}{}", o.file_name().to_string_lossy());
                let Some(h) = Hash::parse(&name) else {
                    continue;
                };
                if live.contains(&h) {
                    continue;
                }
                let Ok(md) = o.metadata() else { continue };
                if old(&md) {
                    n += 1;
                    bytes += md.len();
                    if !dry {
                        fs::remove_file(o.path())?;
                    }
                }
            }
        }
        for o in fs::read_dir(self.root.join("tmp"))?.flatten() {
            if let Ok(md) = o.metadata() {
                if old(&md) && !dry {
                    let _ = fs::remove_file(o.path());
                }
            }
        }
        Ok((n, bytes))
    }

    pub fn du(&self) -> io::Result<DuInfo> {
        let mut info = DuInfo::default();
        for fan in fs::read_dir(self.root.join("objects"))?.flatten() {
            if let Ok(rd) = fs::read_dir(fan.path()) {
                for o in rd.flatten() {
                    if let Ok(md) = o.metadata() {
                        info.objects += 1;
                        info.bytes += md.len();
                    }
                }
            }
        }
        for p in self.projects() {
            info.projects += 1;
            info.versions += self
                .read_log(&p)
                .iter()
                .filter(|e| has_version(&e.kind))
                .count() as u64;
        }
        let (free, total) = crate::util::disk_space(&self.root);
        info.free = free;
        info.total = total;
        Ok(info)
    }
}

pub fn read_log_file(path: &Path) -> Vec<LogEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The head, trash state and open conflicts of a project from its log.
pub fn head_from_log(project: &str, log: &[LogEntry]) -> Head {
    let mut h = Head {
        project: project.into(),
        ..Head::default()
    };
    let mut conflicts: BTreeMap<String, Conflict> = BTreeMap::new();
    for e in log {
        h.seq = e.seq;
        if sets_head(&e.kind) {
            h.head = e.v;
            h.trashed = false;
            h.host = e.host.clone();
            h.time = e.time;
            h.files = e.files;
            h.bytes = e.bytes;
        } else if e.kind == "trash" {
            h.trashed = true;
            h.time = e.time;
        } else if e.kind == "keep" {
            if let Some(v) = e.v {
                conflicts.insert(
                    e.host.clone(),
                    Conflict {
                        host: e.host.clone(),
                        v,
                        base: e.parent,
                        time: e.time,
                    },
                );
            }
        }
        if let Some(s) = &e.settles {
            conflicts.remove(s);
        }
    }
    h.conflicts = conflicts.into_values().collect();
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Entry;

    fn tmp() -> PathBuf {
        crate::util::test_dir("store")
    }

    fn man(project: &str, content: &[(&str, &[u8])], store: &Store) -> Vec<u8> {
        let files = content
            .iter()
            .map(|(p, c)| {
                let h = Hash::of(c);
                store.put(&h, c).unwrap();
                Entry::file(p, c.len() as u64, 0, false, h, vec![])
            })
            .collect();
        Manifest::new(project, "test", 0, files).to_bytes()
    }

    #[test]
    fn compare_and_swap_lets_one_of_two_pushes_win() {
        let d = tmp();
        let s = Store::open(&d).unwrap();
        let a = man("reaper/A", &[("a.RPP", b"one")], &s);
        let CommitResult::Done(1, v1) = s
            .commit("reaper/A", None, "commit", "othala", "", None, &a)
            .unwrap()
        else {
            panic!()
        };
        let b = man("reaper/A", &[("a.RPP", b"two")], &s);
        let c = man("reaper/A", &[("a.RPP", b"three")], &s);
        assert!(matches!(
            s.commit("reaper/A", Some(v1), "commit", "void3", "", None, &b)
                .unwrap(),
            CommitResult::Done(2, _)
        ));
        // The second push was built on v1 too: refused.
        match s
            .commit("reaper/A", Some(v1), "commit", "niruxwork", "", None, &c)
            .unwrap()
        {
            CommitResult::Moved(Some(h), false) => assert_eq!(h, Hash::of(&b)),
            _ => panic!("must be refused"),
        }
        assert_eq!(s.head("reaper/A").head, Some(Hash::of(&b)));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_commit_with_missing_chunks_or_a_wrong_object_is_refused() {
        let d = tmp();
        let s = Store::open(&d).unwrap();
        let m = Manifest::new(
            "p",
            "h",
            0,
            vec![Entry::file("x", 3, 0, false, Hash::of(b"abc"), vec![])],
        );
        assert!(s
            .commit("p", None, "commit", "h", "", None, &m.to_bytes())
            .is_err());
        assert!(s.put(&Hash::of(b"abc"), b"abd").is_err());
        assert!(s.read_log("p").is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_torn_last_line_is_cut_on_the_next_append() {
        let d = tmp();
        let s = Store::open(&d).unwrap();
        let a = man("p", &[("f", b"1")], &s);
        s.commit("p", None, "commit", "h", "", None, &a).unwrap();
        let log = d.join("projects").join(Store::key("p")).join("log");
        let mut f = OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(b"{\"seq\":2,\"kind\":\"comm").unwrap();
        assert_eq!(s.read_log("p").len(), 1);
        let b = man("p", &[("f", b"2")], &s);
        assert!(matches!(
            s.commit("p", Some(Hash::of(&a)), "commit", "h", "", None, &b)
                .unwrap(),
            CommitResult::Done(2, _)
        ));
        assert_eq!(s.read_log("p").len(), 2);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn conflicts_trash_and_locks() {
        let d = tmp();
        let s = Store::open(&d).unwrap();
        let a = man("p", &[("f", b"1")], &s);
        let va = Hash::of(&a);
        s.commit("p", None, "commit", "othala", "", None, &a)
            .unwrap();
        let k = man("p", &[("f", b"mine")], &s);
        s.keep("p", Some(va), "void3", &k).unwrap();
        assert_eq!(s.head("p").conflicts.len(), 1);
        s.settle("p", "void3").unwrap();
        assert!(s.head("p").conflicts.is_empty());
        let (_, prev) = s.set_lock("p", "othala", "reaper", 3600).unwrap();
        assert!(prev.is_none());
        let (l, prev) = s.set_lock("p", "void3", "nirudaw", 3600).unwrap();
        assert_eq!(prev.unwrap().host, "othala");
        assert_eq!(l.host, "void3");
        s.unlock("p", "othala").unwrap();
        assert_eq!(s.head("p").lock.unwrap().host, "void3");
        assert!(matches!(
            s.trash("p", Some(va), "void3").unwrap(),
            CommitResult::Done(..)
        ));
        let h = s.head("p");
        assert!(h.trashed && h.head == Some(va) && h.lock.is_none());
        // Reviving: a commit on the trashed head.
        let b = man("p", &[("f", b"2")], &s);
        assert!(matches!(
            s.commit("p", Some(va), "commit", "othala", "", None, &b)
                .unwrap(),
            CommitResult::Done(..)
        ));
        assert!(!s.head("p").trashed);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn prune_keeps_recent_heads_and_thins_old_versions_and_gc_spares_live_objects() {
        let d = tmp();
        let s = Store::open(&d).unwrap();
        let mut prev = None;
        for i in 0..5u8 {
            let m = man("p", &[("f", &[i])], &s);
            let CommitResult::Done(_, v) =
                s.commit("p", prev, "commit", "h", "", None, &m).unwrap()
            else {
                panic!()
            };
            prev = Some(v);
        }
        // Age the first four: two of them on one old day, two in one old week.
        let logp = d.join("projects").join(Store::key("p")).join("log");
        let mut log = s.read_log("p");
        let t = now();
        let week = (t - 200 * 86400).div_euclid(7 * 86400) * 7 * 86400 + 100;
        let day = (t - 40 * 86400).div_euclid(86400) * 86400 + 100;
        log[0].time = week;
        log[1].time = week + 10;
        log[2].time = day;
        log[3].time = day + 5;
        let text: String = log
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        fs::write(&logp, text).unwrap();
        let (pruned, kept) = s.prune(false).unwrap();
        assert_eq!((pruned, kept), (2, 3));
        assert_eq!(s.head("p").head, prev);
        // Nothing is old enough to collect.
        assert_eq!(s.gc(false).unwrap().0, 0);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_folder_with_other_things_is_not_taken_over() {
        let d = tmp();
        fs::write(d.join("photo.jpg"), b"x").unwrap();
        assert!(Store::open(&d).is_err());
        let _ = fs::remove_dir_all(d);
    }
}
