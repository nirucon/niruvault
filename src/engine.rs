//! The client side of sync: projects on disk, their bases, the decisions
//! of [`crate::decide`] carried out against the server.

use crate::client::Conn;
use crate::config::{Config, Root, RootKind};
use crate::decide::{decide, Action, Local, Server};
use crate::hash::{Hash, CHUNK};
use crate::ignore::Rules;
use crate::manifest::{self, Diff, Kind, Manifest};
use crate::materialize::{self, Plan};
use crate::proto::{Head, Lock, LogEntry};
use crate::scan::{self, Cache, Scan};
use crate::util::{now, state_dir, write_atomic};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// How long a lock lives without a save renewing it.
pub const LOCK_TTL: i64 = 12 * 3600;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ConflictState {
    /// The server's head when the conflict was found.
    pub head: Option<Hash>,
    /// This computer's version, kept on the server beside the head.
    pub kept: Hash,
    pub since: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjState {
    #[serde(default)]
    pub base: Option<Hash>,
    #[serde(default)]
    pub conflict: Option<ConflictState>,
    /// Open in a DAW here: (app, since).
    #[serde(default)]
    pub open: Option<(String, i64)>,
    #[serde(default)]
    pub last_sync: i64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub detail: String,
    /// Changes wait for the server (offline, paused, busy).
    #[serde(default)]
    pub pending: bool,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    /// Libraries: the paths that were not managed at the last sync. One
    /// that is managed again is merged in once with what the vault has
    /// there (so its files come back, and none count as deleted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmanaged: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub projects: BTreeMap<String, ProjState>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub last_sync: i64,
    /// Roots that need the owner (a vanished folder, many projects gone).
    #[serde(default)]
    pub held_roots: BTreeMap<String, String>,
}

impl State {
    pub fn load() -> State {
        fs::read(state_dir().join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> io::Result<()> {
        fs::create_dir_all(state_dir())?;
        write_atomic(
            &state_dir().join("state.json"),
            &serde_json::to_vec_pretty(self).map_err(io::Error::other)?,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Both,
    PullOnly,
    PushOnly,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Transfer {
    pub project: String,
    /// "up" or "down".
    pub dir: String,
    pub done: u64,
    pub total: u64,
}

/// A project the engine knows of, local or remote.
#[derive(Clone, Debug)]
pub struct Place {
    pub id: String,
    pub root: Root,
    pub path: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OpenAnswer {
    pub project: String,
    /// pulled | newest | offline | not-in-vault | conflict | newer-held | new
    pub action: String,
    #[serde(default)]
    pub locked_by: Option<Lock>,
    #[serde(default)]
    pub message: String,
}

pub struct Engine {
    pub cfg: Config,
    pub host: String,
    pub rules: Rules,
    pub state: State,
    conn: Option<Conn>,
    pub heads: HashMap<String, Head>,
    pub heads_known: bool,
    pub online: bool,
    pub server_note: String,
    pub messages: Vec<String>,
    pub transfer: Arc<Mutex<Option<Transfer>>>,
    pub notify: Arc<dyn Fn() + Send + Sync>,
    /// Quiet period for this run (nanoseconds).
    pub quiet_ns: i64,
    pub skipped_folders: Vec<String>,
    /// The folders `nirux samples` manages here (see `kept`).
    pub sample_dirs: Vec<PathBuf>,
}

fn key(id: &str) -> String {
    crate::store::Store::key(id)
}

fn manifests_dir() -> PathBuf {
    state_dir().join("manifests")
}

fn under_any(path: &str, keep: &[String]) -> bool {
    keep.iter().any(|k| crate::ignore::under(path, k))
}

/// A version without what this library does not manage: what is compared
/// with the folder here and merged.
fn managed(m: &Manifest, keep: &[String]) -> Manifest {
    let mut m = m.clone();
    if !keep.is_empty() {
        m.files.retain(|e| !under_any(&e.path, keep));
    }
    m
}

/// `files` (managed ones) plus what `from` holds under the not managed
/// paths, unchanged: the vault never loses them, so no computer (an older
/// NIRUVAULT included) ever sees them as deleted.
fn with_kept(
    mut files: Vec<manifest::Entry>,
    from: Option<&Manifest>,
    keep: &[String],
) -> Vec<manifest::Entry> {
    if keep.is_empty() {
        return files;
    }
    files.retain(|e| !under_any(&e.path, keep));
    if let Some(f) = from {
        files.extend(f.files.iter().filter(|e| under_any(&e.path, keep)).cloned());
    }
    files
}

/// The not managed paths of a library (see `Engine::kept`).
pub fn kept_paths(root: &Root, sample_dirs: &[PathBuf]) -> Vec<String> {
    if root.kind != RootKind::Library {
        return Vec::new();
    }
    let mut out: Vec<String> = root
        .exclude
        .iter()
        .map(|x| x.trim_matches('/').to_string())
        .filter(|x| !x.is_empty())
        .collect();
    let dir = root.dir();
    for d in sample_dirs {
        if let Some(rel) = rel_inside(d, &dir).filter(|r| !r.is_empty()) {
            out.push(rel);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `dir` relative to `root`, when it is inside it (lexically, or after
/// resolving links on both).
fn rel_inside(dir: &Path, root: &Path) -> Option<String> {
    let lexical = dir.strip_prefix(root).ok().map(|r| r.to_path_buf());
    let rest = lexical.or_else(|| {
        let (d, r) = (dir.canonicalize().ok()?, root.canonicalize().ok()?);
        d.strip_prefix(r).ok().map(|r| r.to_path_buf())
    })?;
    rest.to_str().map(|s| s.trim_matches('/').to_string())
}

impl Engine {
    pub fn new(cfg: Config) -> Engine {
        let rules = Rules::new(cfg.sync_rpp_bak);
        let host = cfg.host();
        let quiet_ns = cfg.quiet_seconds as i64 * 1_000_000_000;
        let cfg = cfg.with_userlib();
        Engine {
            cfg,
            host,
            rules,
            state: State::load(),
            conn: None,
            heads: HashMap::new(),
            heads_known: false,
            online: false,
            server_note: String::new(),
            messages: Vec::new(),
            transfer: Arc::new(Mutex::new(None)),
            notify: Arc::new(|| {}),
            quiet_ns,
            skipped_folders: Vec::new(),
            sample_dirs: Vec::new(),
        }
        .with_sample_dirs()
    }

    fn with_sample_dirs(mut self) -> Engine {
        self.refresh_sample_dirs();
        self
    }

    /// Read again which folders `nirux samples` manages (each sync).
    pub fn refresh_sample_dirs(&mut self) {
        self.sample_dirs = if self.cfg.nirux_samples {
            crate::config::nirux_sample_dirs()
        } else {
            Vec::new()
        };
    }

    /// The paths inside a library NIRUVAULT does not manage: the root's
    /// `exclude` and every `nirux samples` collection folder inside it.
    /// Empty for project roots.
    pub fn kept(&self, root: &Root) -> Vec<String> {
        kept_paths(root, &self.sample_dirs)
    }

    /// A library that is itself a `nirux samples` collection (or inside
    /// one) is not managed at all.
    fn root_unmanaged(&self, root: &Root) -> bool {
        root.kind == RootKind::Library
            && self
                .sample_dirs
                .iter()
                .any(|d| rel_inside(&root.dir(), d).is_some())
    }

    fn rules_for(&self, place: &Place) -> Rules {
        let mut rules = self.rules.clone();
        if place.root.kind != RootKind::Library {
            rules.add_file(&place.root.dir());
        }
        for k in self.kept(&place.root) {
            rules.add_pruned(&k);
        }
        rules
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        crate::log::line(&m);
        self.messages
            .push(format!("{} {m}", crate::util::local_time(now())));
        if self.messages.len() > 30 {
            self.messages.remove(0);
        }
    }

    // ---- the connection ----

    pub fn conn(&mut self) -> io::Result<&mut Conn> {
        if self.conn.is_none() {
            let server = self
                .cfg
                .server()
                .cloned()
                .ok_or_else(|| io::Error::other("no server in the config"))?;
            match Conn::connect(&server, &self.host) {
                Ok(c) => {
                    self.online = true;
                    self.server_note =
                        format!("{} (NIRUVAULT {})", c.server_host, c.server_version);
                    self.conn = Some(c);
                }
                Err(e) => {
                    self.online = false;
                    self.server_note = e.to_string();
                    return Err(e);
                }
            }
        }
        Ok(self.conn.as_mut().expect("connected"))
    }

    /// Forget a broken connection (the next call connects again).
    pub fn drop_conn(&mut self) {
        self.conn = None;
    }

    fn net<T>(&mut self, r: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &r {
            if is_network(e) {
                let why = self
                    .conn
                    .as_ref()
                    .map(|c| c.why(e))
                    .unwrap_or_else(|| e.to_string());
                self.conn = None;
                self.online = false;
                self.server_note = why;
            }
        }
        r
    }

    pub fn refresh_heads(&mut self) -> io::Result<()> {
        let r = self.conn().and_then(|c| c.heads());
        let heads = self.net(r)?;
        self.set_heads(heads);
        Ok(())
    }

    pub fn set_heads(&mut self, heads: Vec<Head>) {
        self.heads = heads.into_iter().map(|h| (h.project.clone(), h)).collect();
        self.heads_known = true;
        self.online = true;
    }

    pub fn set_head(&mut self, h: Head) {
        self.heads.insert(h.project.clone(), h);
    }

    // ---- places ----

    pub fn place(&self, id: &str) -> Option<Place> {
        let (rname, name) = match id.split_once('/') {
            Some((r, n)) => (r, n),
            None => (id, ""),
        };
        let root = self.cfg.root(rname)?.clone();
        if root.kind == RootKind::Library {
            if !name.is_empty() || self.root_unmanaged(&root) {
                return None;
            }
            return Some(Place {
                id: id.into(),
                path: root.dir(),
                name: rname.into(),
                root,
            });
        }
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return None;
        }
        Some(Place {
            id: id.into(),
            path: root.dir().join(name),
            name: name.into(),
            root,
        })
    }

    /// The project a path belongs to (a file or folder inside it).
    pub fn project_of(&self, path: &Path) -> Option<Place> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        let path = path.canonicalize().unwrap_or(path);
        for r in &self.cfg.roots {
            let dir = r.dir();
            let dir = dir.canonicalize().unwrap_or(dir);
            if let Ok(rest) = path.strip_prefix(&dir) {
                if r.kind == RootKind::Library {
                    return self.place(&r.name);
                }
                let first = rest.components().next()?.as_os_str().to_str()?.to_string();
                return self.place(&format!("{}/{first}", r.name));
            }
        }
        None
    }

    fn is_project_dir(kind: RootKind, dir: &Path) -> bool {
        match kind {
            RootKind::Folders | RootKind::Library => true,
            RootKind::Nirudaw => {
                dir.join("project.json").is_file() || dir.join("autosave.json").is_file()
            }
            RootKind::Reaper => fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten().any(|e| {
                        e.file_name()
                            .to_str()
                            .map(|n| n.to_ascii_lowercase().ends_with(".rpp"))
                            .unwrap_or(false)
                            && e.file_type().map(|t| t.is_file()).unwrap_or(false)
                    })
                })
                .unwrap_or(false),
        }
    }

    /// Projects on this computer, by root. Folders that are not projects
    /// are listed in `skipped_folders`.
    pub fn local_places(&mut self) -> Vec<Place> {
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        for r in self.cfg.roots.clone() {
            let dir = r.dir();
            if r.kind == RootKind::Library {
                if dir.is_dir() {
                    if let Some(p) = self.place(&r.name) {
                        out.push(p);
                    }
                }
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
                    continue;
                };
                if name.starts_with('.') || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                if self.rules.ignored(&name, true) {
                    continue;
                }
                if Self::is_project_dir(r.kind, &e.path()) {
                    if let Some(p) = self.place(&format!("{}/{name}", r.name)) {
                        out.push(p);
                    }
                } else {
                    skipped.push(format!("{}/{name}", r.name));
                }
            }
        }
        self.skipped_folders = skipped;
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Every project id known here, on the server or in the state.
    pub fn all_ids(&mut self) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self.local_places().into_iter().map(|p| p.id).collect();
        ids.extend(self.state.projects.keys().cloned());
        ids.extend(self.heads.keys().cloned());
        if self.userlib_on() {
            // Looked at every time: its files are exported before the scan.
            ids.insert(crate::userlib::ID.to_string());
        }
        ids.retain(|id| self.place(id).is_some());
        ids
    }

    // ---- manifests and scans ----

    pub fn manifest(&mut self, v: &Hash) -> io::Result<Manifest> {
        let p = manifests_dir().join(v.hex());
        if let Ok(b) = fs::read(&p) {
            if Hash::of(&b) == *v {
                return Manifest::from_bytes(&b).map_err(io::Error::other);
            }
        }
        let r = self.conn().and_then(|c| c.get_one(v));
        let b = self.net(r)?;
        fs::create_dir_all(manifests_dir())?;
        write_atomic(&p, &b)?;
        Manifest::from_bytes(&b).map_err(io::Error::other)
    }

    fn cache_path(id: &str) -> PathBuf {
        state_dir().join("cache").join(format!("{}.json", key(id)))
    }

    pub fn scan(&mut self, place: &Place, quiet_ns: i64) -> io::Result<Scan> {
        let cp = Self::cache_path(&place.id);
        let mut cache: Cache = fs::read(&cp)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let rules = self.rules_for(place);
        let s = scan::scan(
            &place.path,
            &place.id,
            &self.host,
            &rules,
            &mut cache,
            quiet_ns,
        )?;
        if s.hashed > 0 || !cp.exists() {
            fs::create_dir_all(cp.parent().unwrap_or(Path::new(".")))?;
            write_atomic(&cp, &serde_json::to_vec(&cache).map_err(io::Error::other)?)?;
        }
        Ok(s)
    }

    /// After a version was put on disk, its files' new stat values go into
    /// the cache with the hashes we know, so nothing is hashed again.
    fn prime_cache(&self, place: &Place, m: &Manifest) {
        use std::os::unix::fs::MetadataExt;
        let mut cache = Cache::default();
        for e in &m.files {
            if e.kind != Kind::File {
                continue;
            }
            if let (Ok(md), Some(h)) = (fs::symlink_metadata(place.path.join(&e.path)), e.hash) {
                cache.files.insert(
                    e.path.clone(),
                    scan::Cached {
                        size: md.len(),
                        mtime: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
                        ctime: md.ctime() * 1_000_000_000 + md.ctime_nsec(),
                        ino: md.ino(),
                        hash: h,
                        chunks: e.chunks.clone(),
                    },
                );
            }
        }
        let cp = Self::cache_path(&place.id);
        let _ = fs::create_dir_all(cp.parent().unwrap_or(Path::new(".")));
        let _ = write_atomic(&cp, &serde_json::to_vec(&cache).unwrap_or_default());
    }

    pub(crate) fn ps(&mut self, id: &str) -> &mut ProjState {
        self.state.projects.entry(id.to_string()).or_default()
    }

    pub(crate) fn set_status(&mut self, id: &str, status: &str, detail: impl Into<String>) {
        let p = self.ps(id);
        p.status = status.into();
        p.detail = detail.into();
    }

    fn set_transfer(&self, t: Option<Transfer>) {
        if let Ok(mut g) = self.transfer.lock() {
            *g = t;
        }
        (self.notify)();
    }

    // ---- sync ----

    /// Sync every project. Returns how many need attention.
    pub fn sync_all(&mut self, mode: Mode) -> usize {
        if !self.cfg.enabled {
            return 0;
        }
        if self.state.paused {
            return 0;
        }
        if let Err(e) = self.refresh_heads() {
            self.say(format!("server not reachable: {}", self.server_note_or(&e)));
            for p in self.state.projects.values_mut() {
                if p.status == "in-sync" {
                    continue;
                }
                p.pending = true;
            }
            return 0;
        }
        for r in self.cfg.roots.clone() {
            let d = r.dir();
            if r.kind != RootKind::Library {
                materialize::clean_stages(&d);
            } else if let Some(parent) = d.parent() {
                materialize::clean_stages(parent);
            }
        }
        self.refresh_sample_dirs();
        self.guard_roots();
        let ids = self.all_ids();
        let mut attention = 0;
        for id in ids {
            if let Err(e) = self.sync_one(&id, mode) {
                attention += 1;
                if is_network(&e) {
                    self.say(format!("{id}: the connection broke: {}", self.server_note));
                    break;
                }
            }
            if matches!(
                self.state.projects.get(&id).map(|p| p.status.as_str()),
                Some("conflict" | "error")
            ) {
                attention += 1;
            }
        }
        self.state.last_sync = now();
        let _ = self.state.save();
        attention
    }

    fn server_note_or(&self, e: &io::Error) -> String {
        if self.server_note.is_empty() {
            e.to_string()
        } else {
            self.server_note.clone()
        }
    }

    /// Hold roots whose folder vanished or that lost many projects at once.
    pub fn guard_roots(&mut self) {
        let local: BTreeSet<String> = self.local_places().into_iter().map(|p| p.id).collect();
        let mut held = BTreeMap::new();
        for r in &self.cfg.roots {
            if r.name == crate::userlib::ID {
                // Its mirror is rebuilt from NIRUDAW's files when it goes.
                continue;
            }
            let based: Vec<&String> = self
                .state
                .projects
                .iter()
                .filter(|(id, p)| {
                    p.base.is_some()
                        && (id.as_str() == r.name || id.starts_with(&format!("{}/", r.name)))
                })
                .map(|(id, _)| id)
                .collect();
            if based.is_empty() {
                continue;
            }
            if !r.dir().is_dir() {
                held.insert(
                    r.name.clone(),
                    format!(
                        "{} is missing: nothing is deleted or fetched there until it is back",
                        r.path
                    ),
                );
                continue;
            }
            let gone = based
                .iter()
                .filter(|id| !local.contains(id.as_str()))
                .count();
            if gone >= 2 && gone * 4 > based.len() {
                held.insert(
                    r.name.clone(),
                    format!("{gone} of {} projects vanished from {} at once: nothing is moved to the trash until you confirm (niruvault confirm {})", based.len(), r.path, r.name),
                );
            }
        }
        for (k, v) in &held {
            if !self.state.held_roots.contains_key(k) {
                self.say(v.clone());
            }
        }
        // Confirmed holds are removed by `confirm`; a hold that no longer
        // applies goes away by itself.
        self.state.held_roots = held;
    }

    fn held(&self, place: &Place) -> bool {
        self.state.held_roots.contains_key(&place.root.name)
    }

    pub fn sync_one(&mut self, id: &str, mode: Mode) -> io::Result<()> {
        let Some(place) = self.place(id) else {
            return Ok(());
        };
        let r = if place.id == crate::userlib::ID {
            self.sync_userlib(&place, mode)
        } else {
            self.sync_place(&place, mode)
        };
        let keep = self.kept(&place.root);
        if let Some(p) = self.state.projects.get_mut(id) {
            // Forgotten only once in sync: until then it is merged in.
            if p.status != "in-sync" {
                for k in std::mem::take(&mut p.unmanaged) {
                    if !keep.contains(&k) {
                        p.unmanaged.push(k);
                    }
                }
                p.unmanaged.extend(keep);
                p.unmanaged.sort();
                p.unmanaged.dedup();
            } else {
                p.unmanaged = keep;
            }
        }
        match &r {
            Ok(()) => {
                let p = self.ps(id);
                p.last_sync = now();
            }
            Err(e) => {
                let msg = if is_network(e) {
                    format!("waiting for the server: {}", self.server_note)
                } else {
                    e.to_string()
                };
                let net = is_network(e);
                let p = self.ps(id);
                p.pending = true;
                if net {
                    p.status = "offline".into();
                    p.detail = msg;
                } else {
                    p.status = "error".into();
                    p.detail = msg.clone();
                    self.say(format!("{id}: {msg}"));
                }
            }
        }
        self.set_transfer(None);
        let _ = self.state.save();
        r
    }

    pub(crate) fn sync_place(&mut self, place: &Place, mode: Mode) -> io::Result<()> {
        let id = place.id.clone();
        let library = place.root.kind == RootKind::Library;
        let keep = self.kept(&place.root);
        let exists = place.path.is_dir();
        let head = self.heads.get(&id).cloned();
        let server = Server {
            head: head.as_ref().and_then(|h| h.head),
            trashed: head.as_ref().map(|h| h.trashed).unwrap_or(false),
        };
        let base = self.state.projects.get(&id).and_then(|p| p.base);
        if base.is_none() && !exists && server.head.is_none() {
            self.state.projects.remove(&id);
            return Ok(());
        }
        // Scan.
        // The library's mirror is written by the export just before: its
        // quiet time was NIRUDAW's files'.
        let quiet = if id == crate::userlib::ID {
            0
        } else {
            self.quiet_ns
        };
        let scan = if exists {
            Some(self.scan(place, quiet)?)
        } else {
            None
        };
        if let Some(s) = &scan {
            let p = self.ps(&id);
            p.files = s.manifest.file_count() as u64;
            p.bytes = s.manifest.bytes();
        }
        if let Some(s) = &scan {
            if s.manifest.files.is_empty() && base.is_none() && !library {
                // An empty folder is not worth a version.
                self.set_status(&id, "new", "empty");
                return Ok(());
            }
        }
        // An open conflict is only kept up to date until the owner chooses.
        if self
            .state
            .projects
            .get(&id)
            .and_then(|p| p.conflict.clone())
            .is_some()
        {
            return self.refresh_conflict(place, scan.as_ref(), server);
        }
        // Managed again (an exclude removed): what is missing here under
        // those paths was never deleted, so merge once with a base that
        // leaves them out: the vault's files come back, nothing is removed.
        let was = self
            .state
            .projects
            .get(&id)
            .map(|p| p.unmanaged.clone())
            .unwrap_or_default();
        let reopened: Vec<String> = was.into_iter().filter(|w| !keep.contains(w)).collect();
        if let (true, Some(s), Some(b), Some(h)) = (
            library && !reopened.is_empty() && !server.trashed,
            &scan,
            base,
            server.head,
        ) {
            if !s.busy.is_empty() || mode != Mode::Both {
                self.set_status(
                    &id,
                    "local-changes",
                    "waits to merge with the vault's copy of a folder managed again",
                );
                return Ok(());
            }
            let all: Vec<String> = keep.iter().chain(&reopened).cloned().collect();
            let bm = managed(&self.manifest(&b)?, &all);
            return self.merge(place, s, &bm, h);
        }
        let local = match (&scan, base) {
            (None, _) => Local::Missing,
            (Some(_), None) => Local::Changed,
            (Some(s), Some(b)) => {
                let bm = managed(&self.manifest(&b)?, &keep);
                if s.manifest.same_content(&bm) {
                    Local::Same
                } else {
                    Local::Changed
                }
            }
        };
        let busy = scan.as_ref().map(|s| !s.busy.is_empty()).unwrap_or(false);
        let action = decide(base, local, server, library);
        match action {
            Action::Nothing => {
                let p = self.ps(&id);
                p.pending = false;
                self.set_status(&id, "in-sync", "");
                Ok(())
            }
            Action::Push(expected) => {
                if mode == Mode::PullOnly {
                    self.ps(&id).pending = true;
                    return self.status_local_changes(&id);
                }
                if busy {
                    self.ps(&id).pending = true;
                    self.set_status(
                        &id,
                        "local-changes",
                        "being written: waits for a quiet moment",
                    );
                    return Ok(());
                }
                let s = scan.expect("exists");
                self.push(place, &s.manifest, expected, "commit", None, base)
            }
            Action::Pull(v) => {
                if mode == Mode::PushOnly {
                    self.set_status(&id, "newer", "a newer version is on the server");
                    return Ok(());
                }
                self.pull(place, v, scan.as_ref(), head.as_ref())
            }
            Action::Import => {
                let s = scan.expect("exists");
                self.import(place, &s, server, mode, busy)
            }
            Action::Conflict => {
                if busy {
                    self.set_status(
                        &id,
                        "local-changes",
                        "being written: waits for a quiet moment",
                    );
                    return Ok(());
                }
                let s = scan.expect("exists");
                self.start_conflict(place, &s.manifest, server.head, base)
            }
            Action::Merge => {
                if busy || mode != Mode::Both {
                    self.set_status(
                        &id,
                        "local-changes",
                        "waits to merge with the newer library",
                    );
                    return Ok(());
                }
                let s = scan.expect("exists");
                let bm = match base {
                    Some(b) => self.manifest(&b)?,
                    None => Manifest::new(&id, &self.host, 0, vec![]),
                };
                self.merge(place, &s, &bm, server.head.expect("head"))
            }
            Action::Trash(b) => {
                if self.held(place) || mode == Mode::PullOnly {
                    self.set_status(&id, "missing", "deleted here; held");
                    return Ok(());
                }
                let host = self.host.clone();
                let r = self.conn().and_then(|c| c.trash(&id, Some(b), &host));
                match self.net(r)? {
                    Ok(()) => {
                        self.say(format!("{id}: deleted here, moved to the server's trash (restore with niruvault restore)"));
                        self.state.projects.remove(&id);
                        Ok(())
                    }
                    Err(_) => {
                        self.refresh_heads()?;
                        self.sync_place(place, mode)
                    }
                }
            }
            Action::RemoveLocal => {
                if self.held(place) || mode == Mode::PushOnly || self.is_open_here(&id) {
                    self.set_status(&id, "trashed", "moved to the trash on another computer");
                    return Ok(());
                }
                // A library that holds folders NIRUVAULT does not manage is
                // never removed: they are not the vault's to delete.
                if keep
                    .iter()
                    .any(|k| fs::symlink_metadata(place.path.join(k)).is_ok())
                {
                    self.set_status(&id, "trashed", "moved to the trash on another computer; kept here: it holds folders NIRUVAULT does not manage");
                    return Ok(());
                }
                // Check again just before: still exactly the trashed version.
                let again = self.scan(place, 0)?;
                let bm = managed(&self.manifest(&base.expect("base"))?, &keep);
                if !again.manifest.same_content(&bm) {
                    return Ok(());
                }
                materialize::remove_project(&place.path)?;
                self.say(format!("{id}: removed here (it is in the server's trash)"));
                self.state.projects.remove(&id);
                Ok(())
            }
            Action::Forget => {
                self.state.projects.remove(&id);
                Ok(())
            }
            Action::TrashedElsewhere => {
                self.set_status(&id, "trashed", "moved to the trash on another computer after changes this computer never got; restore it or delete it here");
                Ok(())
            }
        }
    }

    fn status_local_changes(&mut self, id: &str) -> io::Result<()> {
        self.set_status(id, "local-changes", "changes not sent yet");
        Ok(())
    }

    fn is_open_here(&self, id: &str) -> bool {
        self.state
            .projects
            .get(id)
            .and_then(|p| p.open.as_ref())
            .map(|(_, since)| now() - since < LOCK_TTL)
            .unwrap_or(false)
    }

    /// Upload what the server lacks and commit with compare and swap.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        place: &Place,
        m: &Manifest,
        expected: Option<Hash>,
        kind: &str,
        settles: Option<String>,
        parent: Option<Hash>,
    ) -> io::Result<()> {
        let id = place.id.clone();
        let mut m = m.clone();
        let keep = self.kept(&place.root);
        if !keep.is_empty() {
            let from = match expected.or(parent) {
                Some(v) => Some(self.manifest(&v)?),
                None => None,
            };
            m = Manifest::new(
                &m.project,
                &m.host,
                m.time,
                with_kept(m.files, from.as_ref(), &keep),
            );
        }
        m.parent = expected.or(parent);
        m.host = self.host.clone();
        m.time = now();
        self.set_status(&id, "uploading", "");
        self.upload(place, &m)?;
        let host = self.host.clone();
        let bytes = m.to_bytes();
        let r = self
            .conn()
            .and_then(|c| c.commit(&id, expected, kind, &host, "", settles, &bytes));
        match self.net(r)? {
            Ok(v) => {
                fs::create_dir_all(manifests_dir())?;
                write_atomic(&manifests_dir().join(v.hex()), &bytes)?;
                let p = self.ps(&id);
                p.base = Some(v);
                p.pending = false;
                p.conflict = None;
                self.set_status(&id, "in-sync", "");
                self.say(format!(
                    "{id}: sent ({} files, {})",
                    m.file_count(),
                    crate::util::human_bytes(m.bytes())
                ));
                if let Ok(h) = self.conn().and_then(|c| c.heads()) {
                    self.set_heads(h);
                }
                Ok(())
            }
            Err(_) => {
                // Someone else committed first: look again.
                self.refresh_heads()?;
                let base = self.state.projects.get(&id).and_then(|p| p.base);
                let head = self.heads.get(&id).and_then(|h| h.head);
                if let Some(hv) = head.filter(|h| Some(*h) != base) {
                    let hm = managed(&self.manifest(&hv)?, &keep);
                    if hm.same_content(&managed(&m, &keep)) {
                        self.ps(&id).base = head;
                        self.set_status(&id, "in-sync", "");
                        return Ok(());
                    }
                    if place.root.kind == RootKind::Library {
                        let bm = match base {
                            Some(b) => self.manifest(&b)?,
                            None => Manifest::new(&id, &self.host, 0, vec![]),
                        };
                        let s = self.scan(place, 0)?;
                        return self.merge(place, &s, &bm, hv);
                    }
                    return self.start_conflict(place, &m, head, base);
                }
                Err(io::Error::other(
                    "the server refused the version; trying again later",
                ))
            }
        }
    }

    fn upload(&mut self, place: &Place, m: &Manifest) -> io::Result<()> {
        let all = m.all_chunks();
        let r = self.conn().and_then(|c| c.lacking(&all));
        let lacking: BTreeSet<Hash> = self.net(r)?.into_iter().collect();
        if lacking.is_empty() {
            return Ok(());
        }
        // Where each lacking chunk is: (file, offset, length).
        let mut todo: Vec<(PathBuf, u64, usize, Hash)> = Vec::new();
        let mut planned: BTreeSet<Hash> = BTreeSet::new();
        for e in &m.files {
            for (i, c) in e.content_chunks().iter().enumerate() {
                if lacking.contains(c) && planned.insert(*c) {
                    let off = i as u64 * CHUNK as u64;
                    let len = (e.size - off).min(CHUNK as u64) as usize;
                    todo.push((place.path.join(&e.path), off, len, *c));
                }
            }
        }
        let total: u64 = todo.iter().map(|t| t.2 as u64).sum();
        let tr = Transfer {
            project: place.id.clone(),
            dir: "up".into(),
            done: 0,
            total,
        };
        self.set_transfer(Some(tr.clone()));
        let shared = self.transfer.clone();
        let notify = self.notify.clone();
        let mut it = todo.into_iter();
        let mut last = std::time::Instant::now();
        let mut next = move || -> io::Result<Option<(Hash, Vec<u8>)>> {
            let Some((path, off, len, h)) = it.next() else {
                return Ok(None);
            };
            let mut f = fs::File::open(&path)?;
            f.seek(SeekFrom::Start(off))?;
            let mut buf = vec![0u8; len];
            f.read_exact(&mut buf)?;
            if Hash::of(&buf) != h {
                return Err(io::Error::other(format!(
                    "{} changed while it was sent; it is sent again later",
                    path.display()
                )));
            }
            Ok(Some((h, buf)))
        };
        let mut done = move |n: u64| {
            if let Ok(mut g) = shared.lock() {
                if let Some(t) = g.as_mut() {
                    t.done += n;
                }
            }
            if last.elapsed().as_millis() > 400 {
                last = std::time::Instant::now();
                notify();
            }
        };
        let r = self.conn().and_then(|c| c.put_all(&mut next, &mut done));
        self.net(r)
    }

    fn local_copy_index(&self) -> HashMap<Hash, PathBuf> {
        // Whole-file hashes of every scanned file here, from the caches.
        let mut idx = HashMap::new();
        for id in self.state.projects.keys() {
            let Some(place) = self.place(id) else {
                continue;
            };
            if let Ok(b) = fs::read(Self::cache_path(id)) {
                if let Ok(c) = serde_json::from_slice::<Cache>(&b) {
                    for (rel, f) in c.files {
                        idx.entry(f.hash).or_insert_with(|| place.path.join(rel));
                    }
                }
            }
        }
        idx
    }

    /// Put version `v` on disk (atomic swap), unless the project is open here.
    fn pull(
        &mut self,
        place: &Place,
        v: Hash,
        scan: Option<&Scan>,
        head: Option<&Head>,
    ) -> io::Result<()> {
        let id = place.id.clone();
        if self.is_open_here(&id) {
            let from = head.map(|h| h.host.clone()).unwrap_or_default();
            self.set_status(
                &id,
                "newer",
                format!("a newer version from {from} waits until the project is closed here"),
            );
            return Ok(());
        }
        if self.held(place) {
            self.set_status(&id, "newer", "held: the folder needs the owner");
            return Ok(());
        }
        if scan.is_none()
            && !self.cfg.pull_new
            && self.state.projects.get(&id).and_then(|p| p.base).is_none()
        {
            self.set_status(&id, "remote", "only on the server");
            return Ok(());
        }
        let m = self.manifest(&v)?;
        self.set_status(&id, "downloading", "");
        let tr = Transfer {
            project: id.clone(),
            dir: "down".into(),
            done: 0,
            total: m.bytes(),
        };
        self.set_transfer(Some(tr));
        let idx = self.local_copy_index();
        let local_copy = |h: &Hash| idx.get(h).filter(|p| p.is_file()).cloned();
        let carry: Vec<String> = scan.map(|s| s.ignored.clone()).unwrap_or_default();
        let current = scan.map(|s| s.manifest.clone());
        let keep = self.kept(&place.root);
        let plan = Plan {
            target: place.path.clone(),
            version: &m,
            current: current.as_ref(),
            carry: &carry,
            keep: &keep,
            local_copy: &local_copy,
        };
        let mut conn = self.conn.take();
        if conn.is_none() {
            self.conn()?;
            conn = self.conn.take();
        }
        let shared = self.transfer.clone();
        let notify = self.notify.clone();
        let mut last = std::time::Instant::now();
        let mut progress = |n: u64| {
            if let Ok(mut g) = shared.lock() {
                if let Some(t) = g.as_mut() {
                    t.done += n;
                }
            }
            if last.elapsed().as_millis() > 400 {
                last = std::time::Instant::now();
                notify();
            }
        };
        // Check again just before the swap: the folder is still what we
        // scanned (nobody saved in the meantime).
        let rules = self.rules_for(place);
        let (host, quiet) = (self.host.clone(), 0);
        let before = current.clone();
        let place2 = place.clone();
        let mut still_same = || match &before {
            None => !place2.path.exists(),
            Some(b) => {
                let mut cache = Cache::default();
                let cp = Self::cache_path(&place2.id);
                if let Ok(bytes) = fs::read(&cp) {
                    cache = serde_json::from_slice(&bytes).unwrap_or_default();
                }
                scan::scan(&place2.path, &place2.id, &host, &rules, &mut cache, quiet)
                    .map(|s| s.manifest.same_content(b))
                    .unwrap_or(false)
            }
        };
        let c = conn.as_mut().expect("connected");
        let mut fetch = |hs: &[Hash], each: &mut dyn FnMut(Hash, Vec<u8>) -> io::Result<()>| {
            c.get_all(hs, each)
        };
        let r = materialize::materialize(&plan, &mut fetch, &mut still_same, &mut progress);
        self.conn = conn;
        let out = self.net(r)?;
        self.prime_cache(place, &m);
        let p = self.ps(&id);
        p.base = Some(v);
        p.pending = false;
        p.files = m.file_count() as u64;
        p.bytes = m.bytes();
        self.set_status(&id, "in-sync", "");
        let from = head
            .map(|h| format!(" from {}", h.host))
            .unwrap_or_default();
        self.say(format!(
            "{id}: fetched{from} ({} files, {} downloaded)",
            m.file_count(),
            out.downloaded
        ));
        Ok(())
    }

    /// No base, both sides exist: same content is adopted; content equal to
    /// an older version is adopted as base (and then updated); anything
    /// else is a conflict (or a merge for libraries). Nothing is lost.
    fn import(
        &mut self,
        place: &Place,
        s: &Scan,
        server: Server,
        mode: Mode,
        busy: bool,
    ) -> io::Result<()> {
        let id = place.id.clone();
        let head = server.head.expect("head");
        let keep = self.kept(&place.root);
        let hm = managed(&self.manifest(&head)?, &keep);
        if s.manifest.same_content(&hm) {
            self.ps(&id).base = Some(head);
            self.set_status(&id, "in-sync", "");
            self.say(format!("{id}: already the same as the vault"));
            return Ok(());
        }
        let r = self.conn().and_then(|c| c.log(&id));
        let log = self.net(r)?;
        for e in log
            .iter()
            .rev()
            .filter(|e| crate::store::has_version(&e.kind))
            .take(50)
        {
            let Some(v) = e.v else { continue };
            if v == head {
                continue;
            }
            let m = managed(&self.manifest(&v)?, &keep);
            if s.manifest.same_content(&m) {
                self.ps(&id).base = Some(v);
                self.say(format!("{id}: an older version of the vault's; updating"));
                if mode == Mode::PushOnly {
                    self.set_status(&id, "newer", "a newer version is on the server");
                    return Ok(());
                }
                let h = self.heads.get(&id).cloned();
                return self.pull(place, head, Some(s), h.as_ref());
            }
        }
        if busy {
            self.set_status(
                &id,
                "local-changes",
                "being written: waits for a quiet moment",
            );
            return Ok(());
        }
        if place.root.kind == RootKind::Library {
            let empty = Manifest::new(&id, &self.host, 0, vec![]);
            return self.merge(place, s, &empty, head);
        }
        self.start_conflict(place, &s.manifest, Some(head), None)
    }

    /// Keep the local version on the server beside the head; the owner
    /// chooses later. The folder is not touched.
    fn start_conflict(
        &mut self,
        place: &Place,
        m: &Manifest,
        head: Option<Hash>,
        base: Option<Hash>,
    ) -> io::Result<()> {
        let id = place.id.clone();
        let mut m = m.clone();
        m.parent = base;
        m.host = self.host.clone();
        m.time = now();
        self.upload(place, &m)?;
        let host = self.host.clone();
        let bytes = m.to_bytes();
        let r = self.conn().and_then(|c| c.keep(&id, base, &host, &bytes));
        let kept = self.net(r)?;
        fs::create_dir_all(manifests_dir())?;
        write_atomic(&manifests_dir().join(kept.hex()), &bytes)?;
        let other = self
            .heads
            .get(&id)
            .map(|h| h.host.clone())
            .unwrap_or_default();
        let p = self.ps(&id);
        p.conflict = Some(ConflictState {
            head,
            kept,
            since: now(),
        });
        p.pending = false;
        self.set_status(
            &id,
            "conflict",
            format!("changed here and on {other}: both are kept; choose in NIRUVAULT"),
        );
        self.say(format!(
            "{id}: changed here and on {other}; both versions are kept, choose which to use"
        ));
        if let Ok(h) = self.conn().and_then(|c| c.heads()) {
            self.set_heads(h);
        }
        Ok(())
    }

    fn refresh_conflict(
        &mut self,
        place: &Place,
        scan: Option<&Scan>,
        server: Server,
    ) -> io::Result<()> {
        let id = place.id.clone();
        let c = self
            .state
            .projects
            .get(&id)
            .and_then(|p| p.conflict.clone())
            .expect("conflict");
        let Some(s) = scan else {
            self.set_status(
                &id,
                "conflict",
                "the folder is gone here; choose in NIRUVAULT",
            );
            return Ok(());
        };
        // Same as the server's head now (copied by hand): settled.
        if let Some(h) = server.head {
            let hm = managed(&self.manifest(&h)?, &self.kept(&place.root));
            if hm.same_content(&s.manifest) {
                let host = self.host.clone();
                let r = self.conn().and_then(|cn| cn.settle(&id, &host));
                self.net(r)?;
                let p = self.ps(&id);
                p.conflict = None;
                p.base = Some(h);
                self.set_status(&id, "in-sync", "");
                return Ok(());
            }
        }
        let km = self.manifest(&c.kept)?;
        if !km.same_content(&s.manifest) && s.busy.is_empty() {
            // More work here since: keep the newer local version instead.
            self.start_conflict(
                place,
                &s.manifest,
                server.head,
                self.state.projects.get(&id).and_then(|p| p.base),
            )?;
            return Ok(());
        }
        if server.head != c.head {
            if let Some(cs) = self.ps(&id).conflict.as_mut() {
                cs.head = server.head;
            }
        }
        let other = self
            .heads
            .get(&id)
            .map(|h| h.host.clone())
            .unwrap_or_default();
        self.set_status(
            &id,
            "conflict",
            format!("changed here and on {other}: both are kept; choose in NIRUVAULT"),
        );
        Ok(())
    }

    /// Libraries: combine both sides' changes file by file (mine wins on
    /// the same file; theirs stays in the history), then fetch the result.
    /// The base moves only once the result is on disk here.
    fn merge(&mut self, place: &Place, s: &Scan, base: &Manifest, head: Hash) -> io::Result<()> {
        let id = place.id.clone();
        let keep = self.kept(&place.root);
        let theirs = self.manifest(&head)?;
        // What is not managed here is left out of the merge (so it is never
        // a deletion) and comes back from the head as it is.
        let (bm, tm) = (managed(base, &keep), managed(&theirs, &keep));
        let files = manifest::merge(&bm, &s.manifest, &tm);
        let files = with_kept(files, Some(&theirs), &keep);
        let mut m = Manifest::new(&id, &self.host, now(), files);
        let mut v = if m.same_content(&theirs) {
            head
        } else {
            m.parent = Some(head);
            // Only my files need uploading; theirs are on the server.
            self.upload(place, &s.manifest)?;
            let v = self.commit_merge(&id, head, &m, "merge")?;
            self.say(format!("{id}: merged with the vault's newer files"));
            v
        };
        // The NIRUDAW library: where both sides changed an item, the newer
        // change wins. Mine went in first (above), so it is in the history.
        if id == crate::userlib::ID {
            let files = with_kept(
                manifest::merge_newest(&bm, &s.manifest, &tm),
                Some(&theirs),
                &keep,
            );
            let mut n = Manifest::new(&id, &self.host, now(), files);
            if !n.same_content(&m) {
                n.parent = Some(v);
                v = self.commit_merge(&id, v, &n, "merge: the newest change of each item")?;
                m = n;
            }
        }
        if managed(&m, &keep).same_content(&s.manifest) {
            self.ps(&id).base = Some(v);
            self.set_status(&id, "in-sync", "");
            return Ok(());
        }
        let h = self.heads.get(&id).cloned();
        self.pull(place, v, Some(s), h.as_ref())
    }

    /// Commit a merged version on `expected`; the new head.
    fn commit_merge(
        &mut self,
        id: &str,
        expected: Hash,
        m: &Manifest,
        msg: &str,
    ) -> io::Result<Hash> {
        let host = self.host.clone();
        let bytes = m.to_bytes();
        let r = self
            .conn()
            .and_then(|c| c.commit(id, Some(expected), "commit", &host, msg, None, &bytes));
        match self.net(r)? {
            Ok(v) => {
                fs::create_dir_all(manifests_dir())?;
                write_atomic(&manifests_dir().join(v.hex()), &bytes)?;
                if let Ok(h) = self.conn().and_then(|c| c.heads()) {
                    self.set_heads(h);
                }
                Ok(v)
            }
            Err(_) => Err(io::Error::other(
                "the library changed again during the merge; trying again",
            )),
        }
    }

    // ---- what the owner does ----

    pub fn resolve(&mut self, id: &str, choice: &str) -> io::Result<String> {
        let r = self.resolve_inner(id, choice);
        self.set_transfer(None);
        let _ = self.state.save();
        r
    }

    fn resolve_inner(&mut self, id: &str, choice: &str) -> io::Result<String> {
        let place = self
            .place(id)
            .ok_or_else(|| io::Error::other("no such project"))?;
        let c = self
            .state
            .projects
            .get(id)
            .and_then(|p| p.conflict.clone())
            .ok_or_else(|| io::Error::other("no conflict to resolve"))?;
        self.refresh_heads()?;
        let head = self.heads.get(id).cloned();
        let server_head = head.as_ref().and_then(|h| h.head);
        let host = self.host.clone();
        match choice {
            "mine" => {
                let s = self.scan(&place, 0)?;
                if !s.busy.is_empty() {
                    return Err(io::Error::other(
                        "files are still being written; try again in a moment",
                    ));
                }
                self.ps(id).conflict = None;
                let base = self.state.projects.get(id).and_then(|p| p.base);
                self.push(
                    &place,
                    &s.manifest,
                    server_head,
                    "resolve",
                    Some(host),
                    base,
                )?;
                Ok(
                    "This computer's version is now the newest; the other stays in the history."
                        .into(),
                )
            }
            "theirs" => {
                let v = server_head.ok_or_else(|| io::Error::other("the server has no version"))?;
                let s = if place.path.exists() {
                    Some(self.scan(&place, 0)?)
                } else {
                    None
                };
                if let Some(s) = &s {
                    let km = self.manifest(&c.kept)?;
                    if !km.same_content(&s.manifest) {
                        // Keep the latest local work first.
                        self.start_conflict(
                            &place,
                            &s.manifest,
                            server_head,
                            self.state.projects.get(id).and_then(|p| p.base),
                        )?;
                    }
                }
                self.ps(id).conflict = None;
                self.pull(&place, v, s.as_ref(), head.as_ref())?;
                let r = self.conn().and_then(|cn| cn.settle(id, &host));
                self.net(r)?;
                Ok("The vault's version is here now; this computer's stays in the history.".into())
            }
            "both" => {
                let v = server_head.ok_or_else(|| io::Error::other("the server has no version"))?;
                if place.root.kind == RootKind::Library {
                    return Err(io::Error::other(
                        "libraries merge; there is nothing to keep twice",
                    ));
                }
                let h = head.clone().unwrap_or_default();
                let when = crate::util::local_time(h.time).replace(':', ".");
                let sib_name = format!(
                    "{} ({} {when})",
                    place.name,
                    if h.host.is_empty() { "vault" } else { &h.host }
                );
                let sib_id = format!("{}/{sib_name}", place.root.name);
                let sib = self
                    .place(&sib_id)
                    .ok_or_else(|| io::Error::other("bad name"))?;
                if sib.path.exists() {
                    return Err(io::Error::other(format!(
                        "{} exists already",
                        sib.path.display()
                    )));
                }
                let hm = self.manifest(&v)?;
                let mut copy = Manifest::new(&sib_id, &h.host, hm.time, hm.files.clone());
                copy.parent = None;
                // The copy is a new project in the vault (its content is there).
                let bytes = copy.to_bytes();
                let r = self.conn().and_then(|cn| {
                    cn.commit(
                        &sib_id,
                        None,
                        "commit",
                        &host,
                        &format!("copy of {id}"),
                        None,
                        &bytes,
                    )
                });
                let nv = match self.net(r)? {
                    Ok(nv) => nv,
                    Err(_) => {
                        return Err(io::Error::other(format!(
                            "{sib_id} exists in the vault already"
                        )))
                    }
                };
                fs::create_dir_all(manifests_dir())?;
                write_atomic(&manifests_dir().join(nv.hex()), &bytes)?;
                self.refresh_heads()?;
                let sh = self.heads.get(&sib_id).cloned();
                self.pull(&sib, nv, None, sh.as_ref())?;
                // Then mine becomes the head of the original.
                let s = self.scan(&place, 0)?;
                self.ps(id).conflict = None;
                let base = self.state.projects.get(id).and_then(|p| p.base);
                self.push(
                    &place,
                    &s.manifest,
                    server_head,
                    "resolve",
                    Some(host),
                    base,
                )?;
                Ok(format!(
                    "Both kept: the other version is now \"{sib_name}\"."
                ))
            }
            _ => Err(io::Error::other("choose mine, theirs or both")),
        }
    }

    /// Make an old version the newest again, and fetch it here when this
    /// computer has no unsent changes.
    pub fn restore(&mut self, id: &str, version: &str) -> io::Result<String> {
        self.restore_path(id, version, None)
    }

    /// Restore `version`, or only the files under `only` in it (a library:
    /// one item, the rest stays as the newest version has it).
    pub fn restore_path(
        &mut self,
        id: &str,
        version: &str,
        only: Option<&str>,
    ) -> io::Result<String> {
        let lib = id == crate::userlib::ID;
        if lib {
            // What changed in NIRUDAW here goes in first, so nothing is lost.
            self.refresh_heads()?;
            self.sync_one(id, Mode::Both)?;
        }
        let r = self.restore_inner(id, version, only);
        if lib && r.is_ok() {
            self.userlib_apply(None);
        }
        self.set_transfer(None);
        let _ = self.state.save();
        r
    }

    fn restore_inner(&mut self, id: &str, version: &str, only: Option<&str>) -> io::Result<String> {
        let place = self
            .place(id)
            .ok_or_else(|| io::Error::other("no such project"))?;
        let only = only
            .map(|o| o.trim_matches('/').to_string())
            .filter(|o| !o.is_empty());
        if only.is_some() && place.root.kind != RootKind::Library {
            return Err(io::Error::other(
                "one file at a time works for libraries; a project comes back whole",
            ));
        }
        let r = self.conn().and_then(|c| c.log(id));
        let log = self.net(r)?;
        let v = log
            .iter()
            .filter_map(|e| e.v)
            .find(|v| v.hex().starts_with(&version.to_ascii_lowercase()))
            .ok_or_else(|| io::Error::other(format!("no version {version} of {id}")))?;
        self.refresh_heads()?;
        let head = self.heads.get(id).cloned();
        let server_head = head.as_ref().and_then(|h| h.head);
        let base = self.state.projects.get(id).and_then(|p| p.base);
        if place.path.exists() {
            if let Some(b) = base {
                let s = self.scan(&place, 0)?;
                let bm = managed(&self.manifest(&b)?, &self.kept(&place.root));
                if !s.manifest.same_content(&bm) {
                    return Err(io::Error::other(
                        "this computer has changes that are not sent yet: sync first",
                    ));
                }
            }
        }
        let old = self.manifest(&v)?;
        // What is not managed stays as the head has it, whatever the old
        // version held there.
        let keep = self.kept(&place.root);
        let current = match server_head {
            Some(h) if !keep.is_empty() => Some(self.manifest(&h)?),
            _ => None,
        };
        let mut files = with_kept(old.files.clone(), current.as_ref().or(Some(&old)), &keep);
        if let Some(o) = &only {
            // The newest version, with only these files as `version` had them.
            let head = match server_head {
                Some(h) => self.manifest(&h)?,
                None => old.clone(),
            };
            let inside = |p: &str| crate::ignore::under(p, o);
            if !old
                .files
                .iter()
                .chain(head.files.iter())
                .any(|e| inside(&e.path))
            {
                return Err(io::Error::other(format!("{o} is in neither version")));
            }
            files = head
                .files
                .iter()
                .filter(|e| !inside(&e.path))
                .chain(old.files.iter().filter(|e| inside(&e.path)))
                .cloned()
                .collect();
        }
        let mut m = Manifest::new(id, &self.host, now(), files);
        m.parent = server_head;
        let bytes = m.to_bytes();
        let host = self.host.clone();
        let r = self.conn().and_then(|c| {
            c.commit(
                id,
                server_head,
                "restore",
                &host,
                &match &only {
                    Some(o) => format!("restore {o} from {}", v.short()),
                    None => format!("restore {}", v.short()),
                },
                None,
                &bytes,
            )
        });
        match self.net(r)? {
            Ok(nv) => {
                fs::create_dir_all(manifests_dir())?;
                write_atomic(&manifests_dir().join(nv.hex()), &bytes)?;
                self.refresh_heads()?;
                if base.is_none() && place.path.exists() {
                    return Ok(format!("Version {} is the newest in the vault; this computer's copy is unknown to the vault, so sync decides.", v.short()));
                }
                let h = self.heads.get(id).cloned();
                let s = if place.path.exists() {
                    Some(self.scan(&place, 0)?)
                } else {
                    None
                };
                self.pull(&place, nv, s.as_ref(), h.as_ref())?;
                Ok(format!("Version {} is back (as a new version).", v.short()))
            }
            Err(_) => Err(io::Error::other("the project changed meanwhile; try again")),
        }
    }

    pub fn log(&mut self, id: &str) -> io::Result<Vec<LogEntry>> {
        let r = self.conn().and_then(|c| c.log(id));
        self.net(r)
    }

    /// What changed from version `a` to `b` (None: this computer's folder).
    pub fn diff(&mut self, id: &str, a: &str, b: Option<&str>) -> io::Result<Diff> {
        let log = self.log(id)?;
        let find = |q: &str| {
            log.iter()
                .filter_map(|e| e.v)
                .find(|v| v.hex().starts_with(&q.to_ascii_lowercase()))
        };
        let va = find(a).ok_or_else(|| io::Error::other(format!("no version {a}")))?;
        let ma = self.manifest(&va)?;
        let mb = match b {
            Some(q) => {
                let vb = find(q).ok_or_else(|| io::Error::other(format!("no version {q}")))?;
                self.manifest(&vb)?
            }
            None => {
                let place = self
                    .place(id)
                    .ok_or_else(|| io::Error::other("no such project"))?;
                self.scan(&place, 0)?.manifest
            }
        };
        Ok(manifest::diff(&ma, &mb))
    }

    /// A DAW opened a project: lock it, fetch the newest when nothing here
    /// is unsent, and say who else has it open.
    pub fn open(&mut self, path: &Path, app: &str) -> OpenAnswer {
        let Some(place) = self.project_of(path) else {
            return OpenAnswer {
                project: String::new(),
                action: "not-in-vault".into(),
                locked_by: None,
                message: String::new(),
            };
        };
        let id = place.id.clone();
        if !self.cfg.enabled {
            return OpenAnswer {
                project: id,
                action: "not-in-vault".into(),
                locked_by: None,
                message: "NIRUVAULT is off on this computer".into(),
            };
        }
        self.ps(&id).open = Some((app.to_string(), now()));
        let _ = self.state.save();
        if self.refresh_heads().is_err() {
            return OpenAnswer {
                project: id,
                action: "offline".into(),
                locked_by: None,
                message: format!("the vault is not reachable ({})", self.server_note),
            };
        }
        let mut locked_by = None;
        if self.heads.contains_key(&id) {
            let host = self.host.clone();
            if let Ok((_, prev)) = self.conn().and_then(|c| c.lock(&id, &host, app, LOCK_TTL)) {
                locked_by = prev;
            }
        }
        // Fetch first if that is safe: let sync decide, but with the open
        // mark lifted for this one pass.
        let base_before = self.state.projects.get(&id).and_then(|p| p.base);
        let mark = self.ps(&id).open.take();
        let r = if self.state.paused {
            Ok(())
        } else {
            self.sync_one(&id, Mode::PullOnly)
        };
        self.ps(&id).open = mark;
        let _ = self.state.save();
        let p = self.state.projects.get(&id).cloned().unwrap_or_default();
        let action = if r.is_err() {
            "offline"
        } else if p.conflict.is_some() {
            "conflict"
        } else if p.base != base_before && base_before.is_some() {
            "pulled"
        } else if p.base.is_none() {
            "new"
        } else {
            "newest"
        };
        let message = match (&locked_by, action) {
            (Some(l), _) => format!(
                "open on {} ({}) since {}",
                l.host,
                l.app,
                crate::util::local_time(l.since)
            ),
            (None, "pulled") => "fetched the newest version".into(),
            (None, "conflict") => {
                "changed here and elsewhere: both are kept, choose in NIRUVAULT".into()
            }
            _ => String::new(),
        };
        OpenAnswer {
            project: id,
            action: action.into(),
            locked_by,
            message,
        }
    }

    pub fn close(&mut self, path: &Path) -> io::Result<()> {
        let Some(place) = self.project_of(path) else {
            return Ok(());
        };
        let id = place.id.clone();
        self.ps(&id).open = None;
        let _ = self.state.save();
        if self.heads.contains_key(&id) {
            let host = self.host.clone();
            let r = self.conn().and_then(|c| c.unlock(&id, &host));
            let _ = self.net(r);
        }
        Ok(())
    }

    /// Renew our lock after a save (the push itself follows the quiet time).
    pub fn renew(&mut self, id: &str) {
        let app = self.state.projects.get(id).and_then(|p| p.open.clone());
        if let Some((app, _)) = app {
            if let Some(p) = self.state.projects.get_mut(id) {
                if let Some(o) = p.open.as_mut() {
                    o.1 = now();
                }
            }
            if self.heads.contains_key(id) {
                let host = self.host.clone();
                let r = self.conn().and_then(|c| c.lock(id, &host, &app, LOCK_TTL));
                let _ = self.net(r);
            }
        }
    }

    // ---- the picture for the bar, the window and `status` ----

    pub fn view(&mut self) -> View {
        let ids = self.all_ids();
        let mut projects = Vec::new();
        for id in ids {
            let Some(place) = self.place(&id) else {
                continue;
            };
            if id == crate::userlib::ID && !place.path.exists() && !self.heads.contains_key(&id) {
                // No NIRUDAW library anywhere yet.
                continue;
            }
            let p = self.state.projects.get(&id).cloned().unwrap_or_default();
            let h = self.heads.get(&id).cloned();
            let mut status = if p.status.is_empty() {
                if place.path.exists() {
                    "new".to_string()
                } else {
                    "remote".to_string()
                }
            } else {
                p.status.clone()
            };
            if status == "in-sync" && !place.path.exists() {
                status = "missing".into();
            }
            if status == "in-sync" {
                if let (Some(h), Some(b)) = (&h, p.base) {
                    if h.head != Some(b) && !h.trashed {
                        status = "newer".into();
                    }
                }
            }
            let lock = h
                .as_ref()
                .and_then(|h| h.lock.clone())
                .filter(|l| l.expires > now())
                .map(|l| ViewLock {
                    mine: l.host == self.host,
                    host: l.host,
                    app: l.app,
                    since: l.since,
                });
            projects.push(ViewProject {
                id: id.clone(),
                root: place.root.name.clone(),
                name: if id == crate::userlib::ID {
                    crate::userlib::NAME.into()
                } else {
                    place.name.clone()
                },
                kind: if place.root.kind == RootKind::Library {
                    "library".into()
                } else {
                    "project".into()
                },
                path: place.path.to_string_lossy().to_string(),
                status,
                detail: p.detail.clone(),
                version: p.base.map(|b| b.short()).unwrap_or_default(),
                head: h
                    .as_ref()
                    .and_then(|h| h.head)
                    .map(|v| v.short())
                    .unwrap_or_default(),
                head_host: h.as_ref().map(|h| h.host.clone()).unwrap_or_default(),
                head_time: h.as_ref().map(|h| h.time).unwrap_or(0),
                files: if p.files > 0 {
                    p.files
                } else {
                    h.as_ref().map(|h| h.files).unwrap_or(0)
                },
                bytes: if p.bytes > 0 {
                    p.bytes
                } else {
                    h.as_ref().map(|h| h.bytes).unwrap_or(0)
                },
                last_sync: p.last_sync,
                lock,
                open_here: p.open.as_ref().map(|o| o.0.clone()),
                conflicts: h
                    .as_ref()
                    .map(|h| h.conflicts.iter().map(|c| c.host.clone()).collect())
                    .unwrap_or_default(),
            });
        }
        let transfer = self.transfer.lock().ok().and_then(|g| g.clone());
        let attention = projects
            .iter()
            .any(|p| matches!(p.status.as_str(), "conflict" | "error" | "trashed"))
            || !self.state.held_roots.is_empty();
        let summary = if !self.cfg.enabled {
            "off"
        } else if self.state.paused {
            "paused"
        } else if attention {
            "attention"
        } else if transfer.is_some()
            || projects
                .iter()
                .any(|p| matches!(p.status.as_str(), "uploading" | "downloading"))
        {
            "syncing"
        } else if !self.online {
            "offline"
        } else {
            "ok"
        };
        View {
            agent: env!("CARGO_PKG_VERSION").into(),
            host: self.host.clone(),
            server: self
                .cfg
                .server()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            server_note: self.server_note.clone(),
            enabled: self.cfg.enabled,
            online: self.online,
            paused: self.state.paused,
            summary: summary.into(),
            last_sync: self.state.last_sync,
            transfer,
            held: self.state.held_roots.values().cloned().collect(),
            skipped: self.skipped_folders.clone(),
            messages: self.messages.clone(),
            projects,
            library: self.userlib_view(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ViewLock {
    pub host: String,
    pub app: String,
    pub since: i64,
    pub mine: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ViewProject {
    pub id: String,
    pub root: String,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub status: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub head_host: String,
    #[serde(default)]
    pub head_time: i64,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub last_sync: i64,
    #[serde(default)]
    pub lock: Option<ViewLock>,
    #[serde(default)]
    pub open_here: Option<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct View {
    pub agent: String,
    pub host: String,
    pub server: String,
    #[serde(default)]
    pub server_note: String,
    pub enabled: bool,
    pub online: bool,
    pub paused: bool,
    /// ok | syncing | attention | offline | paused | off
    pub summary: String,
    pub last_sync: i64,
    #[serde(default)]
    pub transfer: Option<Transfer>,
    #[serde(default)]
    pub held: Vec<String>,
    #[serde(default)]
    pub skipped: Vec<String>,
    #[serde(default)]
    pub messages: Vec<String>,
    pub projects: Vec<ViewProject>,
    /// The NIRUDAW library (None while NIRUVAULT is off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<crate::userlib::LibraryView>,
}

pub fn is_network(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
    ) || e.to_string().starts_with("cannot start ssh")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Entry;

    fn f(p: &str, c: &str) -> Entry {
        Entry::file(p, c.len() as u64, 1, false, Hash::of(c.as_bytes()), vec![])
    }

    #[test]
    fn not_managed_entries_are_compared_without_and_kept_from_the_vault() {
        let keep = vec!["NIRU Drum Samples".to_string()];
        let head = Manifest::new(
            "drum-machines",
            "a",
            1,
            vec![f("NIRU Drum Samples/P/k.wav", "k"), f("Other/t.wav", "t")],
        );
        assert_eq!(managed(&head, &keep).files.len(), 1);
        assert_eq!(managed(&head, &[]).files.len(), 2);
        let mine = vec![
            f("Other/t.wav", "t"),
            f("Other/h.wav", "h"),
            f("NIRU Drum Samples/x", "x"),
        ];
        let out = with_kept(mine, Some(&head), &keep);
        let paths: Vec<&str> = out.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"NIRU Drum Samples/P/k.wav"));
        assert!(!paths.contains(&"NIRU Drum Samples/x"));
        assert_eq!(out.len(), 3);
        assert_eq!(
            rel_inside(
                Path::new("/h/Music/Drum-machines/NIRU Drum Samples"),
                Path::new("/h/Music/Drum-machines")
            ),
            Some("NIRU Drum Samples".into())
        );
        assert_eq!(
            rel_inside(
                Path::new("/h/Music/Instruments/X"),
                Path::new("/h/Music/Drum-machines")
            ),
            None
        );
    }
}
