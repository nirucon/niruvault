//! The NIRUDAW user library: the things a musician builds up in NIRUDAW
//! and wants on every computer (strip and master presets, track and
//! project templates, DRUMMER phrases, quantize presets, saved kits and
//! plugin presets, ASSIST recipes, key bindings, action chains, the media
//! explorer's favourites, strip kits, NIRUSMARTEQ's own styles and the
//! desk settings),
//! kept the same through the vault. Nothing that belongs to one computer
//! ever moves: the audio device, rates, buffers and channel names
//! (`devices.json`), MIDI hardware (`controllers.json`, the MIDI and clock
//! ports), window places, recent lists, caches and measurements.
//!
//! NIRUDAW keeps these in its own folders, some of them in files that also
//! hold per computer settings. So the vault does not sync those folders
//! directly: a **mirror** (`~/.local/state/niruvault/nirudaw-library/`)
//! holds one file per item, and that mirror is an ordinary library in the
//! vault (three-way merge, newest change wins per item, every version in
//! the history). Around every sync of it:
//!
//! 1. **Export**: what changed in NIRUDAW's files since the last agreement
//!    (`Bridge::items`, a hash per item) is written into the mirror. Only
//!    the safe keys of a mixed file are read.
//! 2. The vault syncs the mirror (push, pull or merge).
//! 3. **Import**: what the vault changed in the mirror is written into
//!    NIRUDAW's files, atomically, and only while no NIRUDAW runs (it
//!    rewrites some of those files from memory). Otherwise it waits, and
//!    NIRUDAW asks for it at its next start (`niruvault library apply`).
//!    A whole file that goes is moved to the trash (`~/.local/share/Trash`).
//!
//! Safety: a source folder or file that is not there at all is never read
//! as "everything deleted" (its items come back from the vault); a file
//! that cannot be read or was written in the last seconds is left out of
//! that round; the first time on a computer everything here is backed up
//! (a tar on the server, like `niruvault enable`) and merged with the
//! vault's (union, the newest of each item wins), never replaced.

use crate::engine::{Engine, Mode, Place};
use crate::hash::Hash;
use crate::util::{home, now, state_dir, write_atomic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The library's id in the vault (and its root name).
pub const ID: &str = "nirudaw-library";
/// NIRUDAW's reference songs (`<config>/references/`, the songs and their
/// `library.json`): a library of its own, synced as the folder it is, as
/// big as the songs are (no `MAX_ITEM`, no copy in the mirror).
pub const REFS_ID: &str = "nirudaw-references";
/// What people read.
pub const NAME: &str = "NIRUDAW library";

/// A file of one item is never bigger than this.
pub const MAX_ITEM: u64 = 8 << 20;

/// A file written less than this long ago (ns) may still be being
/// written: it waits for the next round.
const SETTLE_NS: i64 = 2_000_000_000;

/// `SETTLE_NS`, or `NIRUVAULT_LIBRARY_SETTLE_MS` (tests).
fn settle_ns() -> i64 {
    std::env::var("NIRUVAULT_LIBRARY_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .map(|ms| ms * 1_000_000)
        .unwrap_or(SETTLE_NS)
}

/// The desk settings of `ui.json` that follow the owner. Everything else
/// in it is this computer's: detached view places per screen (`setups`)
/// and the recent commands.
pub const DESK_KEYS: &[&str] = &[
    "lcd_time",
    "split",
    "hide_time_row",
    "no_follow",
    "hints_seen",
    "snap",
    "no_zero",
    // NIRUDAW 1.19: the CONSOLE's returns (right of the master or plate
    // only), RIPPLE and the COLOUR RULES.
    "returns_plate",
    "ripple",
    "colour_rules",
];
/// Objects of `ui.json` synced entry by entry: the Mix view's look is kept
/// per screen setup, so each computer uses the entries of its own screens.
pub const DESK_MAPS: &[&str] = &["mix_modes"];
/// The keys of `settings.json` that follow the owner. The rest is this
/// computer's: MIDI clock and ports, pads, plugin window places, worker
/// threads, the CPU wake limit, ASSIST (its keys stay on each computer)
/// and the machine measurement.
pub const SETTINGS_KEYS: &[&str] = &["artist", "retro_secs"];

/// NIRUDAW's files that never move, with why (shown by `library status`).
pub const MACHINE_FILES: &[(&str, &str)] = &[
    (
        "devices.json",
        "audio devices, rates, buffers, channel names and I/O",
    ),
    (
        "controllers.json",
        "MIDI controllers learned on this computer",
    ),
    ("setlist.json", "the stage setlist of this computer"),
    ("part-clipboard.json", "the part clipboard"),
    ("assist/models.toml and keys", "ASSIST models and API keys"),
    (
        "settings.json (other keys)",
        "MIDI clock and ports, pads, window places, threads, CPU wake, ASSIST, the machine profile",
    ),
    (
        "ui.json (other keys)",
        "detached view places per screen, recent commands",
    ),
    (
        "~/.local/share/nirudaw",
        "captures, NAM input, loopback reports",
    ),
    (
        "settings.json second_copy",
        "the folder takes are also written to while recording (a disk of this computer)",
    ),
    (
        "recjournal.json in a project",
        "the record journal (paths of takes on this computer; never in a project's sync)",
    ),
];

/// Where NIRUDAW keeps things, resolved as NIRUDAW does (crate nirudaw:
/// `devices::config_dir`, `ui::config::dir`, `niruaudio::preset::user_dir`;
/// its `userlib` module tests the same rules).
#[derive(Clone, Debug, PartialEq)]
pub struct Dirs {
    /// `$NIRUDAW_CONFIG`, else `~/.config/nirudaw`.
    pub config: PathBuf,
    /// `ui.json`'s folder: `$NIRUDAW_CONFIG`, else
    /// `$XDG_CONFIG_HOME/nirudaw`, else `~/.config/nirudaw`.
    pub ui: PathBuf,
    /// Plugin presets (saved kits among them): `$XDG_DATA_HOME` (when
    /// absolute) or `~/.local/share`, then `nirux-audio/presets`.
    pub presets: PathBuf,
    /// The desktop's trash (`$XDG_DATA_HOME/Trash`), where a library file
    /// deleted on another computer goes.
    pub trash: PathBuf,
    /// NIRUSMARTEQ's own styles (crate nirusmarteq `styles::dir`):
    /// `$XDG_CONFIG_HOME` (when absolute) or `~/.config`, then
    /// `nirux-audio/nirusmarteq/styles`.
    pub smarteq_styles: PathBuf,
}

impl Dirs {
    pub fn here() -> Dirs {
        Dirs::from(&home(), |k| std::env::var_os(k))
    }

    /// The rules, with `home` and the environment `var`.
    pub fn from(home: &Path, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Dirs {
        let env = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let over = env("NIRUDAW_CONFIG");
        let config = over.clone().unwrap_or_else(|| home.join(".config/nirudaw"));
        let ui = over.unwrap_or_else(|| {
            env("XDG_CONFIG_HOME")
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("nirudaw")
        });
        let data = env("XDG_DATA_HOME")
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        let xdg = env("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Dirs {
            config,
            ui,
            presets: data.join("nirux-audio/presets"),
            trash: data.join("Trash"),
            smarteq_styles: xdg.join("nirux-audio/nirusmarteq/styles"),
        }
    }

    /// The reference songs' folder (crate nirudaw `refs::library_dir`).
    pub fn references(&self) -> PathBuf {
        self.config.join("references")
    }
}

/// How a source holds its items.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    /// Every file with this extension in the folder (four levels down),
    /// one item each.
    Files(&'static str),
    /// A JSON array of objects with a `name`: one item per entry.
    Named,
    /// A TOML table: one item per key.
    Table,
    /// A text file of lines (the media explorer's favourites): one item
    /// per line. Lines too long for an item's name stay on this computer.
    Lines,
    /// Some keys of a JSON object (the rest is this computer's): one item
    /// per key, and per entry of the `maps` keys.
    Keys {
        keys: &'static [&'static str],
        maps: &'static [&'static str],
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The folder in the mirror (and the first part of its items' names).
    pub mirror: &'static str,
    /// NIRUDAW's folder or file.
    pub live: PathBuf,
    pub shape: Shape,
    /// What it is, for people.
    pub what: &'static str,
}

/// Everything that syncs, where NIRUDAW keeps it.
pub fn sources(d: &Dirs) -> Vec<Source> {
    use Shape::*;
    let s = |mirror, live, shape, what| Source {
        mirror,
        live,
        shape,
        what,
    };
    vec![
        s(
            "strips",
            d.config.join("strips"),
            Files("json"),
            "strip presets",
        ),
        s(
            "templates",
            d.config.join("templates"),
            Files("json"),
            "track templates",
        ),
        s(
            "project-templates",
            d.config.join("project-templates"),
            Files("json"),
            "project templates",
        ),
        s(
            "recipes",
            d.config.join("assist/recipes"),
            Files("recipe"),
            "ASSIST recipes",
        ),
        s(
            "presets",
            d.presets.clone(),
            Files("toml"),
            "saved kits, master presets and other plugin presets",
        ),
        // NIRUDAW 1.20: STRIP KITS saved with SAVE KIT, and NIRUSMARTEQ's
        // own styles (SAVE STYLE).
        s(
            "kits",
            d.config.join("kits"),
            Files("json"),
            "strip kits",
        ),
        s(
            "smarteq-styles",
            d.smarteq_styles.clone(),
            Files("toml"),
            "NIRUSMARTEQ own styles",
        ),
        s(
            "phrases",
            d.config.join("drum-phrases.json"),
            Named,
            "DRUMMER phrases",
        ),
        s(
            "quantize",
            d.config.join("quantize-presets.json"),
            Named,
            "quantize presets",
        ),
        s("keys", d.config.join("keys.toml"), Table, "key bindings"),
        s(
            "chains",
            d.config.join("action-chains.json"),
            Named,
            "action chains",
        ),
        s(
            "stars",
            d.ui.join("media-stars.txt"),
            Lines,
            "favourites in the media explorer",
        ),
        s(
            "desk",
            d.ui.join("ui.json"),
            Keys {
                keys: DESK_KEYS,
                maps: DESK_MAPS,
            },
            "desk settings (time display, snap, split, follow, Mix view look, returns, ripple, colour rules)",
        ),
        s(
            "settings",
            d.config.join("settings.json"),
            Keys {
                keys: SETTINGS_KEYS,
                maps: &[],
            },
            "export artist, retro capture length",
        ),
    ]
}

/// One item: its bytes as the mirror holds them, their hash, and the time
/// of its last change (ns).
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub bytes: Vec<u8>,
    pub hash: Hash,
    pub mtime: i64,
}

impl Item {
    pub fn new(bytes: Vec<u8>, mtime: i64) -> Item {
        Item {
            hash: Hash::of(&bytes),
            bytes,
            mtime,
        }
    }
}

/// NIRUDAW's library as it is on this computer now.
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub items: BTreeMap<String, Item>,
    /// Sources whose folder or file is not there at all.
    pub absent: BTreeSet<&'static str>,
    /// Sources that could not be read this time (broken, being written).
    pub unknown: BTreeSet<&'static str>,
    /// Of those, the ones left out only because they were just written
    /// (they are read again after a quiet moment).
    pub fresh: BTreeSet<&'static str>,
}

fn top(rel: &str) -> &str {
    rel.split('/').next().unwrap_or("")
}

impl Live {
    pub fn is_unknown(&self, rel: &str) -> bool {
        self.unknown.contains(top(rel))
    }
    pub fn is_absent(&self, rel: &str) -> bool {
        self.absent.contains(top(rel))
    }
    fn hash(&self, rel: &str) -> Option<Hash> {
        self.items.get(rel).map(|i| i.hash)
    }
}

/// A name as a file name: letters, digits, space, `-` and `_` stay, every
/// other byte is `%XX` (so any name works and none is hidden or ignored).
pub fn enc(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    if out.is_empty() {
        out.push_str("%00");
    }
    out
}

/// The name back from `enc` (None: not one of ours).
pub fn dec(s: &str) -> Option<String> {
    if s == "%00" {
        return Some(String::new());
    }
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn mtime_ns(md: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        md.mtime() * 1_000_000_000 + md.mtime_nsec(),
        md.ctime() * 1_000_000_000 + md.ctime_nsec(),
    )
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).unwrap_or_default();
    b.push(b'\n');
    b
}

/// A file of a source: its text and change time, or why not.
enum Read {
    Absent,
    Unknown,
    Fresh,
    Text(String, i64),
}

fn read_file(p: &Path, now: i64) -> Read {
    let Ok(md) = fs::metadata(p) else {
        return Read::Absent;
    };
    let (m, c) = mtime_ns(&md);
    if !md.is_file() || md.len() > MAX_ITEM {
        return Read::Unknown;
    }
    if now - c < settle_ns() {
        return Read::Fresh;
    }
    match fs::read_to_string(p) {
        Ok(t) => Read::Text(t, m),
        Err(_) => Read::Unknown,
    }
}

/// Read NIRUDAW's library here. `now` (ns) decides what is too fresh.
pub fn read_live(srcs: &[Source], now: i64) -> Live {
    let mut live = Live::default();
    for s in srcs {
        let mut fresh = false;
        let ok = match s.shape {
            Shape::Files(ext) => {
                if !s.live.is_dir() {
                    live.absent.insert(s.mirror);
                    continue;
                }
                read_files(s, ext, now, &mut fresh, &mut live.items)
            }
            Shape::Named => match read_file(&s.live, now) {
                Read::Absent => {
                    live.absent.insert(s.mirror);
                    continue;
                }
                Read::Unknown => false,
                Read::Fresh => {
                    fresh = true;
                    false
                }
                Read::Text(t, m) => named_items(s.mirror, &t, m, &mut live.items),
            },
            Shape::Table => match read_file(&s.live, now) {
                Read::Absent => {
                    live.absent.insert(s.mirror);
                    continue;
                }
                Read::Unknown => false,
                Read::Fresh => {
                    fresh = true;
                    false
                }
                Read::Text(t, m) => table_items(s.mirror, &t, m, &mut live.items),
            },
            Shape::Lines => match read_file(&s.live, now) {
                Read::Absent => {
                    live.absent.insert(s.mirror);
                    continue;
                }
                Read::Unknown => false,
                Read::Fresh => {
                    fresh = true;
                    false
                }
                Read::Text(t, m) => line_items(s.mirror, &t, m, &mut live.items),
            },
            Shape::Keys { keys, maps } => match read_file(&s.live, now) {
                Read::Absent => {
                    live.absent.insert(s.mirror);
                    continue;
                }
                Read::Unknown => false,
                Read::Fresh => {
                    fresh = true;
                    false
                }
                Read::Text(t, m) => key_items(s.mirror, keys, maps, &t, m, &mut live.items),
            },
        };
        if !ok {
            live.unknown.insert(s.mirror);
            if fresh {
                live.fresh.insert(s.mirror);
            }
            let p = format!("{}/", s.mirror);
            live.items.retain(|k, _| !k.starts_with(&p));
        }
    }
    live
}

fn read_files(
    s: &Source,
    ext: &str,
    now: i64,
    fresh: &mut bool,
    out: &mut BTreeMap<String, Item>,
) -> bool {
    #[allow(clippy::too_many_arguments)]
    fn walk(
        base: &Path,
        dir: &Path,
        ext: &str,
        depth: usize,
        now: i64,
        mirror: &str,
        fresh: &mut bool,
        out: &mut BTreeMap<String, Item>,
    ) -> bool {
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        let mut ok = true;
        for e in rd.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let p = e.path();
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                if depth < 4 {
                    ok &= walk(base, &p, ext, depth + 1, now, mirror, fresh, out);
                }
                continue;
            }
            if !md.is_file() || p.extension().and_then(|x| x.to_str()) != Some(ext) {
                continue;
            }
            let (m, c) = mtime_ns(&md);
            if md.len() > MAX_ITEM {
                continue;
            }
            if now - c < settle_ns() {
                ok = false;
                *fresh = true;
                continue;
            }
            let Ok(rel) = p.strip_prefix(base) else {
                continue;
            };
            let rel = format!("{mirror}/{}", rel.to_string_lossy());
            if !crate::manifest::safe_rel(&rel) {
                continue;
            }
            match fs::read(&p) {
                Ok(b) => {
                    out.insert(rel, Item::new(b, m));
                }
                Err(_) => ok = false,
            }
        }
        ok
    }
    walk(&s.live, &s.live, ext, 0, now, s.mirror, fresh, out)
}

fn named_items(mirror: &str, text: &str, m: i64, out: &mut BTreeMap<String, Item>) -> bool {
    let Ok(Value::Array(a)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    for e in a {
        let Some(name) = e.get("name").and_then(Value::as_str) else {
            continue;
        };
        let rel = format!("{mirror}/{}.json", enc(name));
        out.entry(rel).or_insert_with(|| Item::new(pretty(&e), m));
    }
    true
}

fn table_items(mirror: &str, text: &str, m: i64, out: &mut BTreeMap<String, Item>) -> bool {
    let Ok(t) = text.parse::<toml::Table>() else {
        return false;
    };
    for (k, v) in t {
        let Ok(j) = serde_json::to_value(&v) else {
            continue;
        };
        out.insert(
            format!("{mirror}/{}.json", enc(&k)),
            Item::new(pretty(&j), m),
        );
    }
    true
}

/// The longest encoded line that is an item (a file name in the mirror).
const MAX_LINE_NAME: usize = 200;

/// The lines of a text file that can be items (not empty, not too long).
fn item_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| !l.trim().is_empty() && enc(l).len() <= MAX_LINE_NAME)
}

fn line_items(mirror: &str, text: &str, m: i64, out: &mut BTreeMap<String, Item>) -> bool {
    for l in item_lines(text) {
        let v = Value::String(l.to_string());
        out.entry(format!("{mirror}/{}.json", enc(l)))
            .or_insert_with(|| Item::new(pretty(&v), m));
    }
    true
}

fn key_items(
    mirror: &str,
    keys: &[&str],
    maps: &[&str],
    text: &str,
    m: i64,
    out: &mut BTreeMap<String, Item>,
) -> bool {
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    for k in keys {
        if let Some(v) = o.get(*k) {
            out.insert(format!("{mirror}/{}.json", enc(k)), Item::new(pretty(v), m));
        }
    }
    for k in maps {
        if let Some(Value::Object(mo)) = o.get(*k) {
            for (ek, v) in mo {
                out.insert(
                    format!("{mirror}/{}/{}.json", enc(k), enc(ek)),
                    Item::new(pretty(v), m),
                );
            }
        }
    }
    true
}

// ---- the mirror ----

/// The mirror: one file per item, a library in the vault.
pub fn mirror_dir() -> PathBuf {
    state_dir().join(ID)
}

/// Every item in the mirror.
pub fn read_mirror(dir: &Path) -> BTreeMap<String, Item> {
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut BTreeMap<String, Item>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let p = e.path();
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                if depth < 6 {
                    walk(base, &p, depth + 1, out);
                }
            } else if md.is_file() {
                if let (Ok(rel), Ok(b)) = (p.strip_prefix(base), fs::read(&p)) {
                    out.insert(
                        rel.to_string_lossy().to_string(),
                        Item::new(b, mtime_ns(&md).0),
                    );
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, 0, &mut out);
    out
}

fn set_mtime(p: &Path, ns: i64) {
    if ns <= 0 {
        return;
    }
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let t = libc::timespec {
        tv_sec: ns / 1_000_000_000,
        tv_nsec: ns % 1_000_000_000,
    };
    let times = [t, t];
    // SAFETY: valid path and times.
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
}

/// Put `item` in the mirror as `rel` (None: take it out).
pub fn write_mirror(dir: &Path, rel: &str, item: Option<&Item>) -> io::Result<()> {
    if !crate::manifest::safe_rel(rel) {
        return Err(io::Error::other(format!("not a library item: {rel}")));
    }
    let p = dir.join(rel);
    match item {
        Some(it) => {
            if let Some(d) = p.parent() {
                fs::create_dir_all(d)?;
            }
            write_atomic(&p, &it.bytes)?;
            set_mtime(&p, it.mtime);
        }
        None => {
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            // Empty folders left behind go too (not the mirror itself).
            let mut d = p.parent().map(Path::to_path_buf);
            while let Some(x) = d {
                if x == dir || fs::remove_dir(&x).is_err() {
                    break;
                }
                d = x.parent().map(Path::to_path_buf);
            }
        }
    }
    Ok(())
}

// ---- NIRUDAW's files ----

/// Is a NIRUDAW of this user running (other than `except`)? It rewrites
/// some library files from memory, so nothing is put in place meanwhile.
pub fn nirudaw_running(except: Option<u32>) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let own = std::process::id();
    // Tests name their stand-in process.
    let name = std::env::var("NIRUVAULT_NIRUDAW_COMM").unwrap_or_else(|_| "nirudaw".into());
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == own || Some(pid) == except {
            continue;
        }
        if fs::metadata(e.path()).map(|m| m.uid()).ok() != Some(me) {
            continue;
        }
        if fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim_end() == name) {
            return true;
        }
    }
    false
}

/// Move `p` to the desktop's trash `trash` (as file managers do, with a
/// `.trashinfo`), so a library file deleted on another computer can be
/// taken back here too.
pub fn to_trash(p: &Path, trash: &Path) -> io::Result<()> {
    let files = trash.join("files");
    let info = trash.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    let base = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "item".into());
    let mut name = base.clone();
    let mut n = 1;
    while files.join(&name).exists() || info.join(format!("{name}.trashinfo")).exists() {
        n += 1;
        name = format!("{base}.{n}");
    }
    let mut url = String::new();
    for b in p.to_string_lossy().bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "/-_.~".contains(c) {
            url.push(c);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    let when = crate::util::local_time(now()).replace(' ', "T");
    write_atomic(
        &info.join(format!("{name}.trashinfo")),
        format!("[Trash Info]\nPath={url}\nDeletionDate={when}:00\n").as_bytes(),
    )?;
    if fs::rename(p, files.join(&name)).is_err() {
        fs::copy(p, files.join(&name))?;
        fs::remove_file(p)?;
    }
    Ok(())
}

fn source_of<'a>(srcs: &'a [Source], rel: &str) -> Option<&'a Source> {
    srcs.iter().find(|s| s.mirror == top(rel))
}

fn item_name(rest: &str) -> Option<String> {
    dec(rest.strip_suffix(".json")?)
}

/// Put `changes` (item -> new content, None: gone) into NIRUDAW's files.
/// Returns the items done; a file that cannot be read leaves its items
/// for later.
pub fn apply(d: &Dirs, changes: &BTreeMap<String, Option<Item>>) -> Vec<String> {
    let srcs = &sources(d)[..];
    let mut done = Vec::new();
    let mut by: BTreeMap<&'static str, Vec<(&String, &Option<Item>)>> = BTreeMap::new();
    for (rel, it) in changes {
        if let Some(s) = source_of(srcs, rel) {
            by.entry(s.mirror).or_default().push((rel, it));
        }
    }
    for (m, list) in by {
        let Some(s) = srcs.iter().find(|s| s.mirror == m) else {
            continue;
        };
        let rest = |rel: &str| rel[m.len() + 1..].to_string();
        match s.shape {
            Shape::Files(ext) => {
                for (rel, it) in list {
                    let r = rest(rel);
                    let ours = Path::new(&r).extension().and_then(|x| x.to_str()) == Some(ext);
                    if !crate::manifest::safe_rel(&r) || !ours {
                        continue;
                    }
                    let p = s.live.join(&r);
                    let ok = match it {
                        Some(it) => p
                            .parent()
                            .map(fs::create_dir_all)
                            .unwrap_or(Ok(()))
                            .and_then(|_| write_atomic(&p, &it.bytes))
                            .map(|_| set_mtime(&p, it.mtime))
                            .is_ok(),
                        None => !p.exists() || to_trash(&p, &d.trash).is_ok(),
                    };
                    if ok {
                        done.push(rel.clone());
                    }
                }
            }
            Shape::Named => {
                let mut a: Vec<Value> = match fs::read_to_string(&s.live) {
                    Ok(t) => match serde_json::from_str(&t) {
                        Ok(Value::Array(a)) => a,
                        _ => continue,
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                    Err(_) => continue,
                };
                let mut these = Vec::new();
                for (rel, it) in list {
                    let Some(name) = item_name(&rest(rel)) else {
                        continue;
                    };
                    let at = a
                        .iter()
                        .position(|e| e.get("name").and_then(Value::as_str) == Some(&name));
                    match it {
                        Some(it) => {
                            let Ok(v) = serde_json::from_slice::<Value>(&it.bytes) else {
                                continue;
                            };
                            if v.get("name").and_then(Value::as_str) != Some(&name) {
                                continue;
                            }
                            match at {
                                Some(i) => a[i] = v,
                                None => a.push(v),
                            }
                        }
                        None => {
                            if let Some(i) = at {
                                a.remove(i);
                            }
                        }
                    }
                    these.push(rel.clone());
                }
                if write_live(&s.live, &pretty(&Value::Array(a))).is_ok() {
                    done.extend(these);
                }
            }
            Shape::Table => {
                let mut t: toml::Table = match fs::read_to_string(&s.live) {
                    Ok(x) => match x.parse() {
                        Ok(t) => t,
                        Err(_) => continue,
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => toml::Table::new(),
                    Err(_) => continue,
                };
                let mut these = Vec::new();
                for (rel, it) in list {
                    let Some(key) = item_name(&rest(rel)) else {
                        continue;
                    };
                    match it {
                        Some(it) => {
                            let Ok(v) = serde_json::from_slice::<toml::Value>(&it.bytes) else {
                                continue;
                            };
                            t.insert(key, v);
                        }
                        None => {
                            t.remove(&key);
                        }
                    }
                    these.push(rel.clone());
                }
                let text = format!(
                    "# NIRUDAW keys: action = [\"Key\", ...]; [] takes the key away.\n{}",
                    toml::to_string(&t).unwrap_or_default()
                );
                if write_live(&s.live, text.as_bytes()).is_ok() {
                    done.extend(these);
                }
            }
            Shape::Lines => {
                let mut lines: Vec<String> = match fs::read_to_string(&s.live) {
                    Ok(t) => t
                        .lines()
                        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                        .filter(|l| !l.trim().is_empty())
                        .collect(),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                    Err(_) => continue,
                };
                let mut these = Vec::new();
                for (rel, it) in list {
                    let Some(line) = item_name(&rest(rel)) else {
                        continue;
                    };
                    if line.trim().is_empty() || line.contains('\n') {
                        continue;
                    }
                    match it {
                        Some(it) => {
                            let ok = serde_json::from_slice::<Value>(&it.bytes)
                                .ok()
                                .is_some_and(|v| v.as_str() == Some(line.as_str()));
                            if !ok {
                                continue;
                            }
                            if !lines.contains(&line) {
                                lines.push(line);
                            }
                        }
                        None => lines.retain(|l| *l != line),
                    }
                    these.push(rel.clone());
                }
                let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                if write_live(&s.live, text.as_bytes()).is_ok() {
                    done.extend(these);
                }
            }
            Shape::Keys { keys, maps } => {
                let mut o = match fs::read_to_string(&s.live) {
                    Ok(t) => match serde_json::from_str(&t) {
                        Ok(Value::Object(o)) => o,
                        _ => continue,
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::Map::new(),
                    Err(_) => continue,
                };
                let mut these = Vec::new();
                for (rel, it) in list {
                    let r = rest(rel);
                    let v = match it {
                        Some(it) => match serde_json::from_slice::<Value>(&it.bytes) {
                            Ok(v) => Some(v),
                            Err(_) => continue,
                        },
                        None => None,
                    };
                    match r.split_once('/') {
                        None => {
                            let Some(k) = item_name(&r) else { continue };
                            if !keys.contains(&k.as_str()) {
                                continue;
                            }
                            match v {
                                Some(v) => {
                                    o.insert(k, v);
                                }
                                None => {
                                    o.remove(&k);
                                }
                            }
                        }
                        Some((mk, ek)) => {
                            let (Some(mk), Some(ek)) = (dec(mk), item_name(ek)) else {
                                continue;
                            };
                            if !maps.contains(&mk.as_str()) {
                                continue;
                            }
                            let slot = o
                                .entry(mk)
                                .or_insert_with(|| Value::Object(Default::default()));
                            if !slot.is_object() {
                                *slot = Value::Object(Default::default());
                            }
                            if let Some(mo) = slot.as_object_mut() {
                                match v {
                                    Some(v) => {
                                        mo.insert(ek, v);
                                    }
                                    None => {
                                        mo.remove(&ek);
                                    }
                                }
                            }
                        }
                    }
                    these.push(rel.clone());
                }
                if write_live(&s.live, &pretty(&Value::Object(o))).is_ok() {
                    done.extend(these);
                }
            }
        }
    }
    done
}

fn write_live(p: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    write_atomic(p, bytes)
}

// ---- the bridge's memory ----

/// What this computer's NIRUDAW files and the mirror last agreed on.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Bridge {
    /// Item -> (hash, time of its last change in ns).
    #[serde(default)]
    pub items: BTreeMap<String, (Hash, i64)>,
    /// The first merge with the vault is done.
    #[serde(default)]
    pub active: bool,
    /// Where the first backup of this computer's library went ("" none).
    #[serde(default)]
    pub backup: String,
    /// The library was backed up (or there was nothing to back up).
    #[serde(default)]
    pub backed_up: bool,
    /// Changes from the vault that wait until NIRUDAW is closed.
    #[serde(default)]
    pub waiting: usize,
}

impl Bridge {
    pub fn path() -> PathBuf {
        state_dir().join(format!("{ID}.json"))
    }
    pub fn load() -> Bridge {
        fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) -> io::Result<()> {
        fs::create_dir_all(state_dir())?;
        write_atomic(
            &Self::path(),
            &serde_json::to_vec_pretty(self).map_err(io::Error::other)?,
        )
    }
    /// The time of `it`'s change: an entry of a shared file takes the time
    /// it was first seen with this content, not the file's.
    fn stamp(&self, rel: &str, it: &Item) -> i64 {
        match self.items.get(rel) {
            Some((h, m)) if *h == it.hash => *m,
            _ => it.mtime,
        }
    }
}

/// The library's line in the status.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LibraryView {
    pub on: bool,
    #[serde(default)]
    pub items: usize,
    #[serde(default)]
    pub waiting: usize,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub detail: String,
}

fn union<'a>(
    a: impl Iterator<Item = &'a String>,
    b: impl Iterator<Item = &'a String>,
    c: impl Iterator<Item = &'a String>,
) -> BTreeSet<String> {
    a.chain(b).chain(c).cloned().collect()
}

// ---- in the engine ----

impl Engine {
    /// The library is part of this computer's vault.
    pub fn userlib_on(&self) -> bool {
        self.cfg.root(ID).is_some()
    }

    /// Sync the library: export what changed here into the mirror, sync
    /// the mirror with the vault, put what came from the vault in place.
    pub(crate) fn sync_userlib(&mut self, place: &Place, mode: Mode) -> io::Result<()> {
        let dirs = Dirs::here();
        let srcs = sources(&dirs);
        let mut br = Bridge::load();
        let dir = mirror_dir();
        let live0 = read_live(&srcs, now_ns());
        let m0 = read_mirror(&dir);
        let mut reapply: Vec<(String, Item)> = Vec::new();
        if mode != Mode::PullOnly {
            if !br.active {
                if !br.backed_up {
                    if live0.items.is_empty() {
                        br.backed_up = true;
                    } else {
                        match self.userlib_backup(&srcs) {
                            Ok(w) => {
                                br.backup = w;
                                br.backed_up = true;
                                if !br.backup.is_empty() {
                                    self.say(format!(
                                        "{NAME}: this computer's library backed up to {}",
                                        br.backup
                                    ));
                                }
                            }
                            Err(e) => {
                                // Tried again later (the server may be
                                // away); nothing moves until it is there.
                                br.save()?;
                                self.ps(ID).pending = true;
                                self.set_status(
                                    ID,
                                    "local-changes",
                                    format!("waits for the first backup to the server: {e}"),
                                );
                                return Ok(());
                            }
                        }
                    }
                    br.save()?;
                }
                // Everything here goes into the mirror; the first sync
                // merges it with the vault's (union, newest of each wins).
                for (rel, it) in &live0.items {
                    if m0.get(rel).map(|m| m.hash) != Some(it.hash) {
                        write_mirror(&dir, rel, Some(it))?;
                    }
                }
            } else if !dir.is_dir() && !br.items.is_empty() {
                // The mirror went away: build it again from here.
                for (rel, it) in &live0.items {
                    let it = Item {
                        mtime: br.stamp(rel, it),
                        ..it.clone()
                    };
                    write_mirror(&dir, rel, Some(&it))?;
                }
            } else {
                let rels = union(live0.items.keys(), m0.keys(), br.items.keys());
                for rel in rels {
                    if live0.is_unknown(&rel) {
                        continue;
                    }
                    let l = live0.hash(&rel);
                    let m = m0.get(&rel).map(|i| i.hash);
                    let b = br.items.get(&rel).map(|x| x.0);
                    if l == m || l == b {
                        // The same, or only the vault changed it: import.
                        continue;
                    }
                    if l.is_none() && live0.is_absent(&rel) {
                        // A whole folder or file gone is not a deletion:
                        // its items come back from the vault.
                        continue;
                    }
                    let li = live0.items.get(&rel).map(|it| Item {
                        mtime: br.stamp(&rel, it),
                        ..it.clone()
                    });
                    if m != b {
                        // Changed here and in the vault: the newer wins.
                        // A newer vault change is put back after this
                        // one is sent, so both are in the history.
                        if let Some(mi) = m0.get(&rel) {
                            let lt = li.as_ref().map(|i| i.mtime).unwrap_or(0);
                            if mi.mtime > lt {
                                if !self.online {
                                    continue;
                                }
                                reapply.push((rel.clone(), mi.clone()));
                            }
                        }
                    }
                    write_mirror(&dir, &rel, li.as_ref())?;
                }
            }
        }
        let mut r = if dir.is_dir() || self.heads.contains_key(ID) {
            self.sync_place(place, mode)
        } else {
            Ok(())
        };
        if r.is_ok() && !reapply.is_empty() {
            for (rel, it) in &reapply {
                write_mirror(&dir, rel, Some(it))?;
            }
            self.say(format!(
                "{NAME}: {} item(s) changed here and on another computer; the newer change is used, this computer's is in the history",
                reapply.len()
            ));
            r = self.sync_place(place, mode);
        }
        if r.is_ok() && mode != Mode::PullOnly {
            // This computer's library is in the vault now.
            br.active = true;
        }
        if mode != Mode::PushOnly && br.active {
            self.userlib_import(&dirs, Some(&live0), &mut br, None);
        }
        br.save()?;
        if r.is_ok() && mode != Mode::PullOnly && !live0.fresh.is_empty() {
            // Just written in NIRUDAW: read again after a quiet moment.
            self.ps(ID).pending = true;
            self.set_status(
                ID,
                "local-changes",
                "being written: waits for a quiet moment",
            );
            return r;
        }
        let broken: Vec<&str> = live0
            .unknown
            .iter()
            .filter(|u| !live0.fresh.contains(*u))
            .filter_map(|u| srcs.iter().find(|s| s.mirror == *u))
            .filter_map(|s| s.live.file_name().and_then(|n| n.to_str()))
            .collect();
        if r.is_ok() && !broken.is_empty() {
            let note = format!("cannot read {}: left as it is", broken.join(", "));
            let p = self.ps(ID);
            if p.status == "in-sync" {
                p.detail = note;
            }
        }
        if r.is_ok() && br.waiting > 0 {
            self.set_status(
                ID,
                "newer",
                format!(
                    "{} change(s) from other computers wait until NIRUDAW is closed",
                    br.waiting
                ),
            );
        }
        r
    }

    /// Put what the vault changed in the mirror into NIRUDAW's files,
    /// unless a NIRUDAW runs. `live0`: how they were before this round
    /// (an item changed since is left for the next round). Returns what
    /// was put in place.
    fn userlib_import(
        &mut self,
        dirs: &Dirs,
        live0: Option<&Live>,
        br: &mut Bridge,
        except: Option<u32>,
    ) -> usize {
        let srcs = &sources(dirs)[..];
        let dir = mirror_dir();
        let m1 = read_mirror(&dir);
        let live1 = read_live(srcs, now_ns());
        let mut changes: BTreeMap<String, Option<Item>> = BTreeMap::new();
        for rel in union(m1.keys(), live1.items.keys(), br.items.keys()) {
            if live1.is_unknown(&rel) || source_of(srcs, &rel).is_none() {
                continue;
            }
            let l1 = live1.hash(&rel);
            let m = m1.get(&rel);
            if l1 == m.map(|i| i.hash) {
                match (l1, m) {
                    (Some(h), Some(it)) => {
                        let t = match br.items.get(&rel) {
                            Some((bh, bt)) if *bh == h => *bt,
                            _ => it.mtime,
                        };
                        br.items.insert(rel.clone(), (h, t));
                    }
                    _ => {
                        br.items.remove(&rel);
                    }
                }
                continue;
            }
            if let Some(l0) = live0 {
                if l0.is_unknown(&rel) || l0.hash(&rel) != l1 {
                    continue;
                }
            }
            if m.is_none() && !dir.is_dir() {
                continue;
            }
            changes.insert(rel, m.cloned());
        }
        if changes.is_empty() {
            br.waiting = 0;
            return 0;
        }
        if nirudaw_running(except) {
            br.waiting = changes.len();
            return 0;
        }
        let done = apply(dirs, &changes);
        for rel in &done {
            match changes.get(rel).and_then(|x| x.as_ref()) {
                Some(it) => {
                    br.items.insert(rel.clone(), (it.hash, it.mtime));
                }
                None => {
                    br.items.remove(rel);
                }
            }
        }
        br.waiting = changes.len() - done.len();
        if !done.is_empty() {
            self.say(format!(
                "{NAME}: {} change(s) from other computers put in place",
                done.len()
            ));
        }
        done.len()
    }

    /// `niruvault library apply`: put waiting changes in place now (NIRUDAW
    /// asks for it as it starts, before it reads its settings; `except` is
    /// that NIRUDAW). Returns (put in place, still waiting).
    pub fn userlib_apply(&mut self, except: Option<u32>) -> (usize, usize) {
        if !self.userlib_on() {
            return (0, 0);
        }
        let mut br = Bridge::load();
        if !br.active {
            return (0, 0);
        }
        let n = self.userlib_import(&Dirs::here(), None, &mut br, except);
        let _ = br.save();
        if br.waiting == 0 {
            if let Some(p) = self.state.projects.get(ID) {
                if p.status == "newer" && p.base.is_some() {
                    let base = p.base;
                    let head = self.heads.get(ID).and_then(|h| h.head);
                    if head.is_none() || head == base {
                        self.set_status(ID, "in-sync", "");
                    }
                }
            }
        }
        (n, br.waiting)
    }

    /// The first time on this computer: a tar of the library's files (the
    /// whole files, mixed ones too) on the server, verified. Returns where
    /// it went ("" when the vault is on this computer and no `backup` is
    /// set: then the vault's history is the copy).
    fn userlib_backup(&mut self, srcs: &[Source]) -> Result<String, String> {
        let dest = if !self.cfg.backup.is_empty() {
            self.cfg.backup.clone()
        } else {
            match self.cfg.server() {
                Some(s) if s.ssh != "local" => format!("{}:{}", s.ssh, crate::cli::ARCHIVE_DIR),
                _ => return Ok(String::new()),
            }
        };
        let names: Vec<String> = srcs
            .iter()
            .filter(|s| s.live.exists())
            .map(|s| s.live.to_string_lossy().trim_start_matches('/').to_string())
            .collect();
        if names.is_empty() {
            return Ok(String::new());
        }
        let host = self.host.clone();
        crate::cli::archive(&dest, Path::new("/"), &names, &format!("{host}-{ID}"))
    }

    /// The library's line in the status.
    pub fn userlib_view(&self) -> Option<LibraryView> {
        if !self.cfg.enabled {
            return None;
        }
        if !self.userlib_on() {
            return Some(LibraryView {
                on: false,
                status: "off".into(),
                detail: "off on this computer (niruvault library on)".into(),
                ..LibraryView::default()
            });
        }
        let br = Bridge::load();
        let p = self.state.projects.get(ID);
        let status = p.map(|p| p.status.clone()).unwrap_or_default();
        let detail = match p.map(|p| p.detail.clone()).unwrap_or_default() {
            _ if br.waiting > 0 => format!(
                "{} change(s) from other computers wait until NIRUDAW is closed",
                br.waiting
            ),
            d if d.is_empty() && !br.active && !br.backed_up => "waits for the first backup".into(),
            d => d,
        };
        Some(LibraryView {
            on: true,
            items: br.items.len(),
            waiting: br.waiting,
            status: if status.is_empty() {
                "new".into()
            } else {
                status
            },
            detail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nv-ul-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn dirs(d: &Path) -> Dirs {
        Dirs {
            config: d.join("cfg"),
            ui: d.join("cfg"),
            presets: d.join("presets"),
            trash: d.join("Trash"),
            smarteq_styles: d.join("styles"),
        }
    }

    /// The same rules as NIRUDAW's (its tests/userlib_paths.rs).
    #[test]
    fn nirudaw_folders_resolve_as_nirudaw_does() {
        let h = Path::new("/h");
        let d = Dirs::from(h, |_| None);
        assert_eq!(d.config, h.join(".config/nirudaw"));
        assert_eq!(d.ui, h.join(".config/nirudaw"));
        assert_eq!(d.presets, h.join(".local/share/nirux-audio/presets"));
        assert_eq!(d.trash, h.join(".local/share/Trash"));
        let d = Dirs::from(h, |k| match k {
            "NIRUDAW_CONFIG" => Some("/over".into()),
            "XDG_DATA_HOME" => Some("/data".into()),
            "XDG_CONFIG_HOME" => Some("/xdg".into()),
            _ => None,
        });
        assert_eq!(d.config, Path::new("/over"));
        assert_eq!(d.ui, Path::new("/over"));
        assert_eq!(d.presets, Path::new("/data/nirux-audio/presets"));
        let d = Dirs::from(h, |k| (k == "XDG_CONFIG_HOME").then(|| "/xdg".into()));
        assert_eq!(
            d.ui,
            Path::new("/xdg/nirudaw"),
            "only ui.json follows XDG_CONFIG_HOME"
        );
        assert_eq!(d.config, h.join(".config/nirudaw"));
        let d = Dirs::from(h, |k| (k == "XDG_DATA_HOME").then(|| "relative".into()));
        assert_eq!(d.presets, h.join(".local/share/nirux-audio/presets"));
        assert_eq!(
            Dirs::from(h, |_| None).smarteq_styles,
            h.join(".config/nirux-audio/nirusmarteq/styles")
        );
        assert_eq!(
            Dirs::from(h, |k| (k == "XDG_CONFIG_HOME").then(|| "/xdg".into())).smarteq_styles,
            Path::new("/xdg/nirux-audio/nirusmarteq/styles")
        );
        assert_eq!(
            Dirs::from(h, |_| None).references(),
            h.join(".config/nirudaw/references")
        );
        let srcs = sources(&Dirs::from(h, |_| None));
        let live = |m: &str| srcs.iter().find(|s| s.mirror == m).unwrap().live.clone();
        assert_eq!(live("kits"), h.join(".config/nirudaw/kits"));
        assert_eq!(
            live("smarteq-styles"),
            h.join(".config/nirux-audio/nirusmarteq/styles")
        );
        // NIRUEQ and NIRUSMARTEQ user presets are plugin presets.
        assert_eq!(live("presets"), h.join(".local/share/nirux-audio/presets"));
        // The references are their own library, never in the mirror.
        assert!(srcs.iter().all(|s| !s.live.ends_with("references")));
        assert_eq!(live("recipes"), h.join(".config/nirudaw/assist/recipes"));
        assert_eq!(live("phrases"), h.join(".config/nirudaw/drum-phrases.json"));
        assert_eq!(live("desk"), h.join(".config/nirudaw/ui.json"));
        assert!(srcs
            .iter()
            .all(|s| !s.live.ends_with("devices.json") && !s.live.ends_with("controllers.json")));
    }

    #[test]
    fn names_survive_as_file_names() {
        for n in [
            "PHRASE 1",
            "a/b",
            ".hidden",
            "ÅÄÖ fill~",
            "",
            "x.tmp",
            "100%",
        ] {
            let e = enc(n);
            assert!(!e.contains('/') && !e.starts_with('.') && !e.contains('~'));
            assert_eq!(dec(&e).as_deref(), Some(n), "{n}");
        }
        assert_eq!(enc("PHRASE 1"), "PHRASE 1");
    }

    #[test]
    fn items_are_read_and_written_back() {
        let d = tmp("rw");
        let ds = dirs(&d);
        let srcs = sources(&ds);
        fs::create_dir_all(ds.config.join("strips")).unwrap();
        fs::write(ds.config.join("strips/LEAD.json"), b"{\"name\":\"LEAD\"}").unwrap();
        fs::write(
            ds.config.join("drum-phrases.json"),
            br#"[{"name":"PHRASE 1","beats":4.0,"hits":[]},{"beats":1.0}]"#,
        )
        .unwrap();
        fs::write(ds.config.join("keys.toml"), "record = [\"E\"]\n").unwrap();
        fs::write(
            ds.config.join("ui.json"),
            r#"{"lcd_time":true,"setups":{"eDP-1":[]},"mix_modes":{"DP-5":"Full"},"recent_cmds":["x"]}"#,
        )
        .unwrap();
        fs::write(
            ds.config.join("settings.json"),
            r#"{"artist":"ENSAMVERK","midi_in":"all","clock":"off"}"#,
        )
        .unwrap();
        fs::write(ds.config.join("devices.json"), "{}").unwrap();
        // 1.20: a strip kit and a NIRUSMARTEQ own style; the references
        // folder and the second copy's folder are not in the mirror.
        fs::create_dir_all(ds.config.join("kits")).unwrap();
        fs::write(
            ds.config.join("kits/TFO DRUMS.json"),
            b"{\"name\":\"TFO DRUMS\"}",
        )
        .unwrap();
        fs::create_dir_all(&ds.smarteq_styles).unwrap();
        fs::write(ds.smarteq_styles.join("tfo.toml"), "base = \"doom\"\n").unwrap();
        fs::create_dir_all(ds.config.join("references")).unwrap();
        fs::write(ds.config.join("references/library.json"), "{}").unwrap();
        let later = now_ns() + 3 * SETTLE_NS;
        assert!(
            read_live(&srcs, now_ns()).items.is_empty(),
            "just written: not yet"
        );
        let live = read_live(&srcs, later);
        let names: Vec<&str> = live.items.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            vec![
                "desk/lcd_time.json",
                "desk/mix_modes/DP-5.json",
                "keys/record.json",
                "kits/TFO DRUMS.json",
                "phrases/PHRASE 1.json",
                "settings/artist.json",
                "smarteq-styles/tfo.toml",
                "strips/LEAD.json"
            ]
        );
        assert!(live.absent.contains("presets") && live.absent.contains("quantize"));
        // Changes back: a phrase changed, one added, a key gone, a desk key
        // and a Mix look changed; the machine's keys stay as they are.
        let mut ch = BTreeMap::new();
        ch.insert(
            "phrases/PHRASE 1.json".to_string(),
            Some(Item::new(
                br#"{"name":"PHRASE 1","beats":8.0,"hits":[]}"#.to_vec(),
                5,
            )),
        );
        ch.insert(
            "phrases/FILL%2FA.json".to_string(),
            Some(Item::new(
                br#"{"name":"FILL/A","beats":1.0,"hits":[]}"#.to_vec(),
                5,
            )),
        );
        ch.insert("keys/record.json".to_string(), None);
        ch.insert(
            "keys/zoom_in.json".to_string(),
            Some(Item::new(b"[\"Ctrl+Up\"]".to_vec(), 5)),
        );
        ch.insert(
            "desk/lcd_time.json".to_string(),
            Some(Item::new(b"false".to_vec(), 5)),
        );
        ch.insert(
            "desk/mix_modes/DP-5.json".to_string(),
            Some(Item::new(b"\"Compact\"".to_vec(), 5)),
        );
        ch.insert(
            "desk/setups.json".to_string(),
            Some(Item::new(b"{}".to_vec(), 5)),
        );
        ch.insert(
            "settings/midi_in.json".to_string(),
            Some(Item::new(b"\"none\"".to_vec(), 5)),
        );
        ch.insert("strips/LEAD.json".to_string(), None);
        let done = apply(&ds, &ch);
        assert_eq!(done.len(), 7, "{done:?}");
        let ph: Value =
            serde_json::from_str(&fs::read_to_string(ds.config.join("drum-phrases.json")).unwrap())
                .unwrap();
        assert_eq!(ph[0]["beats"], 8.0);
        assert!(ph[1].get("name").is_none(), "an entry without a name stays");
        assert_eq!(ph[2]["name"], "FILL/A");
        let keys = fs::read_to_string(ds.config.join("keys.toml")).unwrap();
        assert!(keys.contains("zoom_in") && !keys.contains("record"));
        let ui: Value =
            serde_json::from_str(&fs::read_to_string(ds.config.join("ui.json")).unwrap()).unwrap();
        assert_eq!(ui["lcd_time"], false);
        assert_eq!(ui["mix_modes"]["DP-5"], "Compact");
        assert_eq!(ui["setups"]["eDP-1"], serde_json::json!([]));
        assert_eq!(ui["recent_cmds"][0], "x");
        let st: Value =
            serde_json::from_str(&fs::read_to_string(ds.config.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(st["midi_in"], "all", "a machine key is never written");
        assert!(!ds.config.join("strips/LEAD.json").exists());
        assert!(d.join("Trash/files/LEAD.json").exists());
        assert!(d.join("Trash/info/LEAD.json.trashinfo").exists());
        let _ = fs::remove_dir_all(&d);
    }

    /// NIRUDAW 1.19: the action chains one entry each, the media
    /// explorer's favourites one line each, and the new desk keys.
    #[test]
    fn chains_stars_and_the_new_desk_keys_sync() {
        let d = tmp("v119");
        let ds = dirs(&d);
        let srcs = sources(&ds);
        fs::create_dir_all(&ds.config).unwrap();
        fs::write(
            ds.config.join("action-chains.json"),
            br#"[{"name":"NEW VOCAL TAKE","steps":["key:stop_keep","key:record"],"builtin":true}]"#,
        )
        .unwrap();
        let long = format!("~/{}.wav", "x".repeat(300));
        fs::write(
            ds.ui.join("media-stars.txt"),
            format!("~/Music/Drum-machines/Kick 01.wav\n\n{long}\n/srv/s/Bell.flac\r\n"),
        )
        .unwrap();
        fs::write(
            ds.ui.join("ui.json"),
            r#"{"returns_plate":true,"ripple":"All","colour_rules":[],"setups":{}}"#,
        )
        .unwrap();
        let live = read_live(&srcs, now_ns() + 3 * SETTLE_NS);
        let names: Vec<&str> = live.items.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            vec![
                "chains/NEW VOCAL TAKE.json",
                "desk/colour_rules.json",
                "desk/returns_plate.json",
                "desk/ripple.json",
                "stars/%2Fsrv%2Fs%2FBell%2Eflac.json",
                "stars/%7E%2FMusic%2FDrum-machines%2FKick 01%2Ewav.json",
            ],
            "a line too long for a name stays here"
        );
        let mut ch = BTreeMap::new();
        ch.insert(
            "stars/%2Fsrv%2Fs%2FBell%2Eflac.json".to_string(),
            None::<Item>,
        );
        ch.insert(
            format!("stars/{}.json", enc("~/Music/Pad.wav")),
            Some(Item::new(br#""~/Music/Pad.wav""#.to_vec(), 5)),
        );
        ch.insert(
            format!("stars/{}.json", enc("~/Music/Wrong.wav")),
            Some(Item::new(br#""~/Music/Other.wav""#.to_vec(), 5)),
        );
        ch.insert(
            "chains/DOUBLE.json".to_string(),
            Some(Item::new(
                br#"{"name":"DOUBLE","steps":["key:record"],"cycle":true}"#.to_vec(),
                5,
            )),
        );
        let done = apply(&ds, &ch);
        assert_eq!(done.len(), 3, "{done:?}");
        let stars = fs::read_to_string(ds.ui.join("media-stars.txt")).unwrap();
        assert_eq!(
            stars,
            format!("~/Music/Drum-machines/Kick 01.wav\n{long}\n~/Music/Pad.wav\n")
        );
        let ch: Value = serde_json::from_str(
            &fs::read_to_string(ds.config.join("action-chains.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(ch[0]["name"], "NEW VOCAL TAKE");
        assert_eq!(ch[1]["name"], "DOUBLE");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_or_fresh_files_are_left_out_not_emptied() {
        let d = tmp("broken");
        let ds = dirs(&d);
        let srcs = sources(&ds);
        fs::create_dir_all(&ds.config).unwrap();
        fs::write(ds.config.join("drum-phrases.json"), b"[{\"name\":").unwrap();
        fs::write(ds.config.join("keys.toml"), "record = [\"E\"]\n").unwrap();
        let live = read_live(&srcs, now_ns());
        assert!(live.is_unknown("keys/record.json"), "written just now");
        assert!(live.fresh.contains("keys"));
        let live = read_live(&srcs, now_ns() + 3 * SETTLE_NS);
        assert!(live.is_unknown("phrases/X.json"), "broken");
        assert!(!live.fresh.contains("phrases"));
        assert!(!live.is_unknown("keys/record.json"));
        assert_eq!(live.items.len(), 1);
        let mut ch = BTreeMap::new();
        ch.insert(
            "phrases/X.json".to_string(),
            Some(Item::new(br#"{"name":"X"}"#.to_vec(), 1)),
        );
        assert!(apply(&ds, &ch).is_empty(), "a broken file is not replaced");
        let _ = fs::remove_dir_all(&d);
    }
}
