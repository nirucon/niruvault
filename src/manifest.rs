//! A manifest: one version of one project (its files, links and empty
//! folders). Its BLAKE3 hash is the version id.

use crate::hash::Hash;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const FORMAT: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Kind {
    #[default]
    #[serde(rename = "f")]
    File,
    #[serde(rename = "l")]
    Link,
    #[serde(rename = "d")]
    Dir,
}

fn is_file(k: &Kind) -> bool {
    *k == Kind::File
}
fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the project folder, '/' between parts.
    #[serde(rename = "p")]
    pub path: String,
    #[serde(rename = "k", default, skip_serializing_if = "is_file")]
    pub kind: Kind,
    #[serde(rename = "s", default, skip_serializing_if = "is_zero")]
    pub size: u64,
    /// Modification time in nanoseconds since 1970 (shown and restored,
    /// never used to decide anything).
    #[serde(rename = "m", default)]
    pub mtime: i64,
    #[serde(rename = "x", default, skip_serializing_if = "is_false")]
    pub exec: bool,
    #[serde(rename = "h", default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<Hash>,
    #[serde(rename = "c", default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<Hash>,
    #[serde(rename = "t", default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl Entry {
    pub fn file(
        path: &str,
        size: u64,
        mtime: i64,
        exec: bool,
        hash: Hash,
        chunks: Vec<Hash>,
    ) -> Self {
        Entry {
            path: path.into(),
            kind: Kind::File,
            size,
            mtime,
            exec,
            hash: Some(hash),
            chunks,
            target: None,
        }
    }

    pub fn dir(path: &str) -> Self {
        Entry {
            path: path.into(),
            kind: Kind::Dir,
            size: 0,
            mtime: 0,
            exec: false,
            hash: None,
            chunks: Vec::new(),
            target: None,
        }
    }

    pub fn link(path: &str, target: &str) -> Self {
        Entry {
            path: path.into(),
            kind: Kind::Link,
            size: 0,
            mtime: 0,
            exec: false,
            hash: None,
            chunks: Vec::new(),
            target: Some(target.into()),
        }
    }

    /// The chunks that hold this file's bytes, in order.
    pub fn content_chunks(&self) -> Vec<Hash> {
        if self.kind != Kind::File || self.size == 0 {
            return Vec::new();
        }
        if self.chunks.is_empty() {
            self.hash.into_iter().collect()
        } else {
            self.chunks.clone()
        }
    }

    /// Same content, ignoring the time.
    pub fn same_content(&self, o: &Entry) -> bool {
        self.path == o.path
            && self.kind == o.kind
            && self.size == o.size
            && self.exec == o.exec
            && self.hash == o.hash
            && self.target == o.target
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub format: u32,
    /// The project id, e.g. "reaper/TFO 2027".
    pub project: String,
    #[serde(default)]
    pub parent: Option<Hash>,
    #[serde(default)]
    pub host: String,
    /// The client's clock, seconds; shown only.
    #[serde(default)]
    pub time: i64,
    pub files: Vec<Entry>,
}

impl Manifest {
    pub fn new(project: &str, host: &str, time: i64, mut files: Vec<Entry>) -> Self {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        Manifest {
            format: FORMAT,
            project: project.into(),
            parent: None,
            host: host.into(),
            time,
            files,
        }
    }

    /// The bytes that are stored and hashed (files sorted by path).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = self.clone();
        m.files.sort_by(|a, b| a.path.cmp(&b.path));
        serde_json::to_vec(&m).unwrap_or_default()
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self, String> {
        let mut m: Manifest = serde_json::from_slice(b).map_err(|e| format!("manifest: {e}"))?;
        m.files.sort_by(|a, b| a.path.cmp(&b.path));
        if m.format > FORMAT {
            return Err(format!(
                "manifest format {} is newer than this NIRUVAULT",
                m.format
            ));
        }
        for f in &m.files {
            if !safe_rel(&f.path) {
                return Err(format!("manifest: unsafe path {:?}", f.path));
            }
        }
        Ok(m)
    }

    pub fn id(&self) -> Hash {
        Hash::of(&self.to_bytes())
    }

    /// The same files with the same content (times, host and parent aside).
    pub fn same_content(&self, o: &Manifest) -> bool {
        self.files.len() == o.files.len()
            && self
                .files
                .iter()
                .zip(&o.files)
                .all(|(a, b)| a.same_content(b))
    }

    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn file_count(&self) -> usize {
        self.files.iter().filter(|f| f.kind == Kind::File).count()
    }

    /// Every chunk this version needs (each once).
    pub fn all_chunks(&self) -> Vec<Hash> {
        let mut v: Vec<Hash> = self.files.iter().flat_map(|f| f.content_chunks()).collect();
        v.sort();
        v.dedup();
        v
    }

    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.files
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.files[i])
    }
}

/// A relative path that stays inside its folder.
pub fn safe_rel(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\0')
        && p.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub added: Vec<(String, u64)>,
    pub removed: Vec<(String, u64)>,
    pub changed: Vec<(String, u64)>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// What changed from `a` to `b`.
pub fn diff(a: &Manifest, b: &Manifest) -> Diff {
    let mut d = Diff::default();
    let am: BTreeMap<&str, &Entry> = a.files.iter().map(|e| (e.path.as_str(), e)).collect();
    let bm: BTreeMap<&str, &Entry> = b.files.iter().map(|e| (e.path.as_str(), e)).collect();
    for (p, e) in &bm {
        match am.get(p) {
            None => d.added.push((p.to_string(), e.size)),
            Some(o) if !o.same_content(e) => d.changed.push((p.to_string(), e.size)),
            _ => {}
        }
    }
    for (p, e) in &am {
        if !bm.contains_key(p) {
            d.removed.push((p.to_string(), e.size));
        }
    }
    d
}

/// Three-way merge of a library: start from `theirs`, apply what `mine`
/// changed since `base`. When both changed one file, mine wins (the other
/// stays in the history).
pub fn merge(base: &Manifest, mine: &Manifest, theirs: &Manifest) -> Vec<Entry> {
    let mut out: BTreeMap<String, Entry> = theirs
        .files
        .iter()
        .map(|e| (e.path.clone(), e.clone()))
        .collect();
    let d = diff(base, mine);
    for (p, _) in d.added.iter().chain(d.changed.iter()) {
        if let Some(e) = mine.get(p) {
            out.insert(p.clone(), e.clone());
        }
    }
    for (p, _) in &d.removed {
        // Removed on my side: remove only if theirs still has the base's
        // content (otherwise they changed it, keep theirs).
        let unchanged_there = match (base.get(p), theirs.get(p)) {
            (Some(b), Some(t)) => b.same_content(t),
            _ => false,
        };
        if unchanged_there {
            out.remove(p);
        }
    }
    tidy(out)
}

/// A folder entry is only needed for empty folders: drop dir entries that
/// now hold something.
fn tidy(mut out: BTreeMap<String, Entry>) -> Vec<Entry> {
    let paths: Vec<String> = out.keys().cloned().collect();
    out.retain(|p, e| {
        e.kind != Kind::Dir
            || !paths.iter().any(|q| {
                q.len() > p.len() && q.starts_with(p.as_str()) && q.as_bytes()[p.len()] == b'/'
            })
    });
    out.into_values().collect()
}

/// As [`merge`], but when both sides changed one file, the one changed
/// last (its time) wins. The NIRUDAW library merges this way; the engine
/// commits `merge`'s result first, so the losing side is in the history.
pub fn merge_newest(base: &Manifest, mine: &Manifest, theirs: &Manifest) -> Vec<Entry> {
    let mut out: BTreeMap<String, Entry> = merge(base, mine, theirs)
        .into_iter()
        .map(|e| (e.path.clone(), e))
        .collect();
    let d = diff(base, mine);
    for (p, _) in d.added.iter().chain(d.changed.iter()) {
        let (Some(me), Some(t)) = (mine.get(p), theirs.get(p)) else {
            continue;
        };
        let changed_there = base.get(p).map(|b| !b.same_content(t)).unwrap_or(true);
        if changed_there && !me.same_content(t) && t.mtime > me.mtime {
            out.insert(p.clone(), t.clone());
        }
    }
    tidy(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &str, c: &str) -> Entry {
        Entry::file(p, c.len() as u64, 1, false, Hash::of(c.as_bytes()), vec![])
    }

    #[test]
    fn the_id_ignores_file_order_and_the_content_check_ignores_time() {
        let a = Manifest::new("reaper/A", "othala", 5, vec![f("b", "2"), f("a", "1")]);
        let mut b = Manifest::new("reaper/A", "othala", 5, vec![f("a", "1"), f("b", "2")]);
        assert_eq!(a.id(), b.id());
        b.files[0].mtime = 99;
        b.host = "void3".into();
        assert_ne!(a.id(), b.id());
        assert!(a.same_content(&b));
        let back = Manifest::from_bytes(&a.to_bytes()).unwrap();
        assert_eq!(back.id(), a.id());
    }

    #[test]
    fn unsafe_paths_are_refused() {
        for p in ["", "/etc/passwd", "../x", "a/../../x", "a//b", "./a"] {
            assert!(!safe_rel(p), "{p}");
        }
        assert!(safe_rel("Media/ÅÄÖ take 1.wav"));
        let mut m = Manifest::new("x", "h", 0, vec![f("ok", "1")]);
        m.files[0].path = "../evil".into();
        assert!(Manifest::from_bytes(&serde_json::to_vec(&m).unwrap()).is_err());
    }

    #[test]
    fn diff_and_library_merge() {
        let base = Manifest::new(
            "lib/S",
            "a",
            0,
            vec![f("k.wav", "1"), f("s.wav", "2"), f("x.wav", "3")],
        );
        // Mine: add m.wav, change k.wav, remove s.wav.
        let mine = Manifest::new(
            "lib/S",
            "a",
            0,
            vec![f("k.wav", "1b"), f("m.wav", "4"), f("x.wav", "3")],
        );
        // Theirs: add t.wav, change x.wav, change s.wav.
        let theirs = Manifest::new(
            "lib/S",
            "b",
            0,
            vec![
                f("k.wav", "1"),
                f("s.wav", "2c"),
                f("t.wav", "5"),
                f("x.wav", "3d"),
            ],
        );
        let d = diff(&base, &mine);
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.removed.len(), 1);
        let m = Manifest::new("lib/S", "a", 0, merge(&base, &mine, &theirs));
        let names: Vec<&str> = m.files.iter().map(|e| e.path.as_str()).collect();
        // s.wav was changed there, so my removal does not take it away.
        assert_eq!(names, vec!["k.wav", "m.wav", "s.wav", "t.wav", "x.wav"]);
        assert_eq!(m.get("k.wav").unwrap().hash, Some(Hash::of(b"1b")));
        assert_eq!(m.get("x.wav").unwrap().hash, Some(Hash::of(b"3d")));
    }

    #[test]
    fn the_newest_change_of_a_file_wins_in_merge_newest() {
        let at = |p: &str, c: &str, t: i64| {
            Entry::file(p, c.len() as u64, t, false, Hash::of(c.as_bytes()), vec![])
        };
        let base = Manifest::new("l", "a", 0, vec![at("a", "1", 1), at("b", "1", 1)]);
        let mine = Manifest::new("l", "a", 0, vec![at("a", "mine", 50), at("b", "mine", 50)]);
        let theirs = Manifest::new(
            "l",
            "b",
            0,
            vec![
                at("a", "theirs", 90),
                at("b", "theirs", 10),
                at("c", "new", 5),
            ],
        );
        let m = Manifest::new("l", "a", 0, merge_newest(&base, &mine, &theirs));
        assert_eq!(
            m.get("a").unwrap().hash,
            Some(Hash::of(b"theirs")),
            "theirs is newer"
        );
        assert_eq!(
            m.get("b").unwrap().hash,
            Some(Hash::of(b"mine")),
            "mine is newer"
        );
        assert!(m.get("c").is_some());
        // Plain merge: mine wins both.
        let p = Manifest::new("l", "a", 0, merge(&base, &mine, &theirs));
        assert_eq!(p.get("a").unwrap().hash, Some(Hash::of(b"mine")));
        // First time (no base): the same rule per file.
        let none = Manifest::new("l", "a", 0, vec![]);
        let f = Manifest::new("l", "a", 0, merge_newest(&none, &mine, &theirs));
        assert_eq!(f.get("a").unwrap().hash, Some(Hash::of(b"theirs")));
        assert_eq!(f.get("b").unwrap().hash, Some(Hash::of(b"mine")));
    }
}
