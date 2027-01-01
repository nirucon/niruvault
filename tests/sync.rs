//! End to end: real `niruvault serve` processes over pipes, computers as
//! separate homes, the command line as the owner would use it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_niruvault");

fn tmp(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("NIRUVAULT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join(format!(
        "nv-it-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct Vault {
    dir: PathBuf,
}

impl Vault {
    fn new(tag: &str) -> Vault {
        Vault { dir: tmp(tag) }
    }
    fn store(&self) -> PathBuf {
        self.dir.join("store")
    }
    fn host(&self, name: &str) -> Host {
        let h = Host {
            name: name.into(),
            home: self.dir.join(name),
        };
        fs::create_dir_all(h.home.join("Music/Reaper-projects")).unwrap();
        h.configure(
            &format!("{BIN} serve --store '{}'", self.store().display()),
            1,
        );
        h
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

struct Host {
    name: String,
    home: PathBuf,
}

impl Host {
    fn configure(&self, command: &str, quiet: u64) {
        let cfg = format!(
            "enabled = true\nserver = \"test\"\nquiet_seconds = {quiet}\nhost = \"{}\"\n\n[[servers]]\nname = \"test\"\nssh = \"local\"\ncommand = \"{}\"\n\n[[roots]]\nname = \"reaper\"\npath = \"{}\"\nkind = \"reaper\"\n\n[[roots]]\nname = \"nirudaw\"\npath = \"{}\"\nkind = \"nirudaw\"\n\n[[roots]]\nname = \"samples\"\npath = \"{}\"\nkind = \"library\"\n",
            self.name,
            command.replace('\\', "\\\\").replace('"', "\\\""),
            self.home.join("Music/Reaper-projects").display(),
            self.home.join("Music/NIRUDAW").display(),
            self.home.join("Music/Samples").display(),
        );
        fs::create_dir_all(self.home.join("config")).unwrap();
        fs::write(self.home.join("config/config.toml"), cfg).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("HOME", &self.home)
            .env("NIRUVAULT_CONFIG", self.home.join("config"))
            .env("NIRUVAULT_STATE", self.home.join("state"))
            .env("NIRUVAULT_RUNTIME", self.home.join("run"))
            .env("NIRUVAULT_HOST", &self.name)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env_remove("NIRUDAW_CONFIG")
            .env_remove("DISPLAY")
            .env_remove("XDG_CONFIG_HOME");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.status.success(), "{} {args:?} failed:\n{text}", self.name);
        text
    }

    fn sync(&self) -> String {
        self.ok(&["sync"])
    }

    fn status(&self) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["status", "--json"])).unwrap()
    }

    fn project_status(&self, id: &str) -> String {
        let s = self.status();
        s["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .map(|p| p["status"].as_str().unwrap().to_string())
            .unwrap_or_else(|| "absent".into())
    }

    fn reaper(&self, name: &str) -> PathBuf {
        self.home.join("Music/Reaper-projects").join(name)
    }
}

fn write(dir: &Path, files: &[(&str, &[u8])]) {
    for (p, c) in files {
        let f = dir.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, c).unwrap();
    }
}

fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, d: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
            if rel.contains(".niruvault") {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(base, &p, out);
            } else {
                out.insert(rel, fs::read(&p).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut out);
    }
    out
}

/// Let files age past the quiet time the command line uses (2 s).
fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(2300));
}

#[test]
fn a_project_travels_both_ways_and_whole() {
    let v = Vault::new("travel");
    let a = v.host("othala");
    let b = v.host("void3");
    let song = "TFO 2027";
    write(
        &a.reaper(song),
        &[
            ("TFO 2027.RPP", b"<REAPER_PROJECT v1"),
            ("Media/Åkerö take 1.wav", &[1u8; 300_000]),
            ("Media/x.wav.reapeaks", b"pk"),
        ],
    );
    settle();
    a.sync();
    assert_eq!(a.project_status("reaper/TFO 2027"), "in-sync");
    b.sync();
    let tb = tree(&b.reaper(song));
    assert_eq!(
        tb.get("TFO 2027.RPP").map(|v| v.as_slice()),
        Some(&b"<REAPER_PROJECT v1"[..])
    );
    assert!(tb.contains_key("Media/Åkerö take 1.wav"));
    assert!(
        !tb.contains_key("Media/x.wav.reapeaks"),
        "caches never travel"
    );
    // Changed on void3, comes back to othala.
    write(&b.reaper(song), &[("TFO 2027.RPP", b"<REAPER_PROJECT v2")]);
    fs::remove_file(b.reaper(song).join("Media/Åkerö take 1.wav")).unwrap();
    settle();
    b.sync();
    a.sync();
    let ta = tree(&a.reaper(song));
    assert_eq!(
        ta.get("TFO 2027.RPP").map(|v| v.as_slice()),
        Some(&b"<REAPER_PROJECT v2"[..])
    );
    assert!(!ta.contains_key("Media/Åkerö take 1.wav"));
    assert!(ta.contains_key("Media/x.wav.reapeaks"), "local caches stay");
    // The history has both versions.
    let log = a.ok(&["log", "reaper/TFO 2027"]);
    assert_eq!(
        log.lines().filter(|l| l.contains("saved")).count(),
        2,
        "{log}"
    );
}

#[test]
fn changes_on_both_sides_keep_both_and_resolve_three_ways() {
    let v = Vault::new("conflict");
    let a = v.host("othala");
    let b = v.host("niruxwork");
    write(&a.reaper("Song"), &[("Song.RPP", b"base")]);
    settle();
    a.sync();
    b.sync();
    write(&a.reaper("Song"), &[("Song.RPP", b"othala's edit")]);
    write(&b.reaper("Song"), &[("Song.RPP", b"niruxwork's edit")]);
    settle();
    a.sync();
    b.sync();
    assert_eq!(b.project_status("reaper/Song"), "conflict");
    // Nothing was touched on either side.
    assert_eq!(
        fs::read(b.reaper("Song/Song.RPP")).unwrap(),
        b"niruxwork's edit"
    );
    assert!(b.ok(&["conflicts"]).contains("reaper/Song"));
    // Both: the other version beside it, mine the newest.
    let msg = b.ok(&["resolve", "reaper/Song", "both"]);
    assert!(msg.contains("othala"), "{msg}");
    let sib: Vec<_> = fs::read_dir(b.home.join("Music/Reaper-projects"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("Song (othala "))
        .collect();
    assert_eq!(sib.len(), 1);
    assert_eq!(
        fs::read(b.reaper(&sib[0]).join("Song.RPP")).unwrap(),
        b"othala's edit"
    );
    a.sync();
    assert_eq!(
        fs::read(a.reaper("Song/Song.RPP")).unwrap(),
        b"niruxwork's edit"
    );
    assert!(a.reaper(&sib[0]).join("Song.RPP").exists());
    // Theirs: the vault's version replaces mine, mine stays a version.
    write(&a.reaper("Song"), &[("Song.RPP", b"A2")]);
    write(&b.reaper("Song"), &[("Song.RPP", b"B2")]);
    settle();
    a.sync();
    b.sync();
    assert_eq!(b.project_status("reaper/Song"), "conflict");
    b.ok(&["resolve", "Song", "theirs"]);
    assert_eq!(fs::read(b.reaper("Song/Song.RPP")).unwrap(), b"A2");
    let log = b.ok(&["log", "reaper/Song"]);
    assert!(log.contains("kept (conflict)"), "{log}");
    // Mine.
    write(&a.reaper("Song"), &[("Song.RPP", b"A3")]);
    write(&b.reaper("Song"), &[("Song.RPP", b"B3")]);
    settle();
    a.sync();
    b.sync();
    b.ok(&["resolve", "reaper/Song", "mine"]);
    a.sync();
    assert_eq!(fs::read(a.reaper("Song/Song.RPP")).unwrap(), b"B3");
    assert_eq!(a.project_status("reaper/Song"), "in-sync");
    assert_eq!(b.project_status("reaper/Song"), "in-sync");
}

#[test]
fn the_first_import_never_overwrites_and_dedupes_identical_projects() {
    let v = Vault::new("import");
    let a = v.host("othala");
    let b = v.host("void3");
    let c = v.host("niruxwork");
    // The same project on two computers, a different one of the same name
    // on the third, and projects only one computer has.
    for h in [&a, &b] {
        write(
            &h.reaper("Shared"),
            &[("Shared.RPP", b"same"), ("a.wav", &[3u8; 5000])],
        );
    }
    write(&c.reaper("Shared"), &[("Shared.RPP", b"different")]);
    write(&a.reaper("Only A"), &[("Only A.RPP", b"a")]);
    write(&c.reaper("Only C"), &[("Only C.RPP", b"c")]);
    write(&b.reaper("_Unsaved"), &[("x.wav", b"no project file")]);
    settle();
    a.sync();
    b.sync();
    c.sync();
    assert_eq!(b.project_status("reaper/Shared"), "in-sync");
    assert_eq!(c.project_status("reaper/Shared"), "conflict");
    assert_eq!(
        fs::read(c.reaper("Shared/Shared.RPP")).unwrap(),
        b"different"
    );
    assert!(c.reaper("Only A/Only A.RPP").exists());
    a.sync();
    assert!(a.reaper("Only C/Only C.RPP").exists());
    // A folder without a project file is left alone and not sent.
    assert!(!a.reaper("_Unsaved").exists());
    assert!(b.ok(&["status"]).contains("reaper/_Unsaved"));
    // The conflict copy is on the server: a fourth computer sees it in the log.
    let log = a.ok(&["log", "reaper/Shared"]);
    assert!(
        log.contains("niruxwork") && log.contains("kept (conflict)"),
        "{log}"
    );
}

#[test]
fn a_deleted_project_goes_to_the_trash_and_comes_back() {
    let v = Vault::new("trash");
    let a = v.host("othala");
    let b = v.host("void3");
    write(&a.reaper("Gone"), &[("Gone.RPP", b"x")]);
    write(&a.reaper("Stays"), &[("Stays.RPP", b"y")]);
    write(&a.reaper("Stays too"), &[("Stays too.RPP", b"z")]);
    write(&a.reaper("And this"), &[("And this.RPP", b"w")]);
    settle();
    a.sync();
    b.sync();
    fs::remove_dir_all(a.reaper("Gone")).unwrap();
    a.sync();
    b.sync();
    assert!(!b.reaper("Gone").exists(), "removed where it was unchanged");
    assert!(b.reaper("Stays").exists());
    // Restore the last version.
    let log = a.ok(&["log", "reaper/Gone"]);
    let v1 = log
        .lines()
        .find(|l| l.contains("saved"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    a.ok(&["restore", "reaper/Gone", &v1]);
    assert_eq!(fs::read(a.reaper("Gone/Gone.RPP")).unwrap(), b"x");
    b.sync();
    assert!(b.reaper("Gone/Gone.RPP").exists());
}

#[test]
fn a_vanished_root_or_many_missing_projects_trash_nothing() {
    let v = Vault::new("guard");
    let a = v.host("othala");
    let b = v.host("void3");
    for n in ["One", "Two", "Three", "Four"] {
        write(&a.reaper(n), &[(&format!("{n}.RPP"), n.as_bytes())]);
    }
    settle();
    a.sync();
    b.sync();
    // Three of four vanish at once (an unmounted disk, a bad move).
    for n in ["One", "Two", "Three"] {
        fs::remove_dir_all(a.reaper(n)).unwrap();
    }
    let out = a.sync();
    assert!(out.contains("HELD"), "{out}");
    b.sync();
    assert!(b.reaper("One").exists() && b.reaper("Two").exists());
    // The whole root gone: nothing happens either.
    fs::remove_dir_all(a.home.join("Music/Reaper-projects")).unwrap();
    a.sync();
    b.sync();
    assert!(b.reaper("Four").exists());
}

#[test]
fn libraries_merge_instead_of_conflicting() {
    let v = Vault::new("library");
    let a = v.host("othala");
    let b = v.host("niruxwork");
    let lib = |h: &Host| h.home.join("Music/Samples");
    write(
        &lib(&a),
        &[("Kicks/k1.wav", b"k1"), ("Snares/s1.wav", b"s1")],
    );
    settle();
    a.sync();
    b.sync();
    assert!(lib(&b).join("Kicks/k1.wav").exists());
    write(&lib(&a), &[("Kicks/k2.wav", b"k2")]);
    write(&lib(&b), &[("Pads/p1.wav", b"p1")]);
    fs::write(lib(&b).join("Snares/s1.wav"), b"s1 edited").unwrap();
    settle();
    a.sync();
    b.sync();
    a.sync();
    for h in [&a, &b] {
        let t = tree(&lib(h));
        assert_eq!(
            t.get("Kicks/k2.wav").map(|v| v.as_slice()),
            Some(&b"k2"[..]),
            "{}",
            h.name
        );
        assert_eq!(
            t.get("Pads/p1.wav").map(|v| v.as_slice()),
            Some(&b"p1"[..]),
            "{}",
            h.name
        );
        assert_eq!(
            t.get("Snares/s1.wav").map(|v| v.as_slice()),
            Some(&b"s1 edited"[..]),
            "{}",
            h.name
        );
        assert_eq!(h.project_status("samples"), "in-sync");
    }
}

#[test]
fn a_file_being_written_waits_for_a_quiet_moment() {
    let v = Vault::new("busy");
    let a = v.host("othala");
    let b = v.host("void3");
    write(
        &a.reaper("Rec"),
        &[("Rec.RPP", b"r"), ("take.wav", &[0u8; 1000])],
    );
    a.sync();
    assert_eq!(a.project_status("reaper/Rec"), "local-changes");
    b.sync();
    assert!(!b.reaper("Rec").exists());
    settle();
    a.sync();
    assert_eq!(a.project_status("reaper/Rec"), "in-sync");
}

#[test]
fn nirudaw_projects_and_odd_names() {
    let v = Vault::new("nirudaw");
    let a = v.host("othala");
    let b = v.host("void3");
    let p = a.home.join("Music/NIRUDAW/Mörk natt — 2");
    write(
        &p,
        &[
            ("project.json", b"{}"),
            ("media/VOC 1.wav", b"voc"),
            ("media/VOC 1.wav.peaks", b"pk"),
            ("versions/project-1.json", b"{}"),
        ],
    );
    write(&a.home.join("Music/NIRUDAW/not a project"), &[("x", b"x")]);
    settle();
    a.sync();
    b.sync();
    let t = tree(&b.home.join("Music/NIRUDAW/Mörk natt — 2"));
    assert_eq!(
        t.keys().cloned().collect::<Vec<_>>(),
        vec!["media/VOC 1.wav", "project.json", "versions/project-1.json"]
    );
}

#[test]
fn a_broken_connection_mid_push_or_mid_pull_changes_nothing_and_resumes() {
    let v = Vault::new("faults");
    let a = v.host("othala");
    let b = v.host("void3");
    let big: Vec<u8> = (0..12_000_000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    write(
        &a.reaper("Big"),
        &[("Big.RPP", b"v1"), ("long take.wav", &big)],
    );
    settle();
    // The server sees only the first 6 MB of what is sent.
    let serve = format!("{BIN} serve --store '{}'", v.store().display());
    a.configure(&format!("NIRUVAULT_FAULT_READ=6000000 {serve}"), 1);
    let o = a.run(&["sync"]);
    let _ = o;
    assert_ne!(a.project_status("reaper/Big"), "in-sync");
    b.sync();
    assert!(!b.reaper("Big").exists(), "nothing half there");
    a.configure(&serve, 1);
    a.sync();
    assert_eq!(a.project_status("reaper/Big"), "in-sync");
    // void3 gets only 5 MB of the answer: its old copy stays.
    b.sync();
    write(
        &a.reaper("Big"),
        &[("Big.RPP", b"v2"), ("long take.wav", &big[..11_000_000])],
    );
    settle();
    a.sync();
    b.configure(&format!("NIRUVAULT_FAULT_WRITE=5000000 {serve}"), 1);
    let _ = b.run(&["sync"]);
    assert_eq!(fs::read(b.reaper("Big/Big.RPP")).unwrap(), b"v1");
    assert_eq!(
        fs::read(b.reaper("Big/long take.wav")).unwrap().len(),
        12_000_000
    );
    b.configure(&serve, 1);
    b.sync();
    assert_eq!(fs::read(b.reaper("Big/Big.RPP")).unwrap(), b"v2");
    assert_eq!(
        fs::read(b.reaper("Big/long take.wav")).unwrap(),
        &big[..11_000_000]
    );
}

#[test]
fn a_full_disk_mid_pull_leaves_the_old_version() {
    let v = Vault::new("full");
    let a = v.host("othala");
    let b = v.host("void3");
    write(&a.reaper("Song"), &[("Song.RPP", b"v1")]);
    settle();
    a.sync();
    b.sync();
    write(
        &a.reaper("Song"),
        &[("Song.RPP", b"v2"), ("big.wav", &vec![9u8; 3_000_000])],
    );
    settle();
    a.sync();
    // Files may not grow past 1 MB for this run: the write fails like a
    // full disk would (SIGXFSZ ignored so the write returns an error).
    let mut c = b.cmd(&["sync"]);
    let o = Command::new("sh")
        .arg("-c")
        .arg(format!("trap '' XFSZ; ulimit -f 1024; exec {BIN} sync"))
        .envs(
            c.get_envs()
                .filter_map(|(k, v)| v.map(|v| (k.to_owned(), v.to_owned()))),
        )
        .output()
        .unwrap();
    let _ = (&mut c, o);
    assert_eq!(fs::read(b.reaper("Song/Song.RPP")).unwrap(), b"v1");
    assert!(!b.reaper("Song/big.wav").exists());
    b.sync();
    assert_eq!(fs::read(b.reaper("Song/Song.RPP")).unwrap(), b"v2");
    let stage = b.home.join("Music/Reaper-projects/.niruvault/stage");
    assert!(
        fs::read_dir(&stage).map(|r| r.count()).unwrap_or(0) == 0,
        "no stage left behind"
    );
}

#[test]
fn two_computers_pushing_at_once_one_wins_and_the_other_keeps_its_version() {
    let v = Vault::new("race");
    let hosts: Vec<Host> = ["othala", "void3", "niruxwork", "studio"]
        .iter()
        .map(|n| v.host(n))
        .collect();
    write(&hosts[0].reaper("Race"), &[("Race.RPP", b"base")]);
    settle();
    for h in &hosts {
        h.sync();
    }
    for h in &hosts {
        write(&h.reaper("Race"), &[("Race.RPP", h.name.as_bytes())]);
    }
    settle();
    let kids: Vec<_> = hosts
        .iter()
        .map(|h| h.cmd(&["sync"]).spawn().unwrap())
        .collect();
    for mut k in kids {
        k.wait().unwrap();
    }
    let st: Vec<String> = hosts
        .iter()
        .map(|h| h.project_status("reaper/Race"))
        .collect();
    assert_eq!(st.iter().filter(|s| *s == "in-sync").count(), 1, "{st:?}");
    assert_eq!(st.iter().filter(|s| *s == "conflict").count(), 3, "{st:?}");
    // Every computer's version is on the server.
    let log = hosts[0].ok(&["log", "reaper/Race"]);
    for h in &hosts {
        assert!(log.contains(&h.name), "{log}");
    }
}

#[test]
fn a_big_sparse_file_streams_in_little_memory() {
    let v = Vault::new("sparse");
    let a = v.host("othala");
    let b = v.host("void3");
    let p = a.reaper("Long");
    write(&p, &[("Long.RPP", b"x")]);
    let f = fs::File::create(p.join("hour.wav")).unwrap();
    let size: u64 = std::env::var("NIRUVAULT_TEST_SPARSE_MB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600)
        << 20;
    f.set_len(size).unwrap();
    drop(f);
    settle();
    a.sync();
    b.sync();
    assert_eq!(fs::metadata(b.reaper("Long/hour.wav")).unwrap().len(), size);
    // All-zero chunks are one object: the store stays tiny.
    let du = a.ok(&["du"]);
    assert!(du.contains("objects"), "{du}");
}

/// The drum-machines library as in the default config, and whether the
/// `nirux samples` folders are left out (`nirux_samples`).
fn with_drum_machines(h: &Host, nirux_samples: bool, extra: &str) {
    let p = h.home.join("config/config.toml");
    let text = fs::read_to_string(&p).unwrap();
    let text = text
        .lines()
        .filter(|l| !l.starts_with("nirux_samples"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = if text.contains("name = \"drum-machines\"") {
        text
    } else {
        format!(
            "{text}\n\n[[roots]]\nname = \"drum-machines\"\npath = \"{}\"\nkind = \"library\"\n{extra}",
            h.home.join("Music/Drum-machines").display()
        )
    };
    fs::write(&p, format!("nirux_samples = {nirux_samples}\n{text}\n")).unwrap();
}

fn versions(h: &Host, id: &str) -> Vec<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(&h.ok(&["log", id, "--json"])).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap_or("").to_string(),
                e["v"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

/// No version of `id` ever removed a file, and nothing went to the trash.
fn vault_never_deleted(h: &Host, id: &str) {
    let vs = versions(h, id);
    assert!(
        vs.iter().all(|(k, _)| k != "trash"),
        "{id} was trashed: {vs:?}"
    );
    let hashes: Vec<&String> = vs
        .iter()
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
        .collect();
    assert!(hashes.len() >= 2, "{vs:?}");
    for w in hashes.windows(2) {
        let d = h.ok(&["diff", id, w[0], w[1]]);
        assert!(
            !d.lines().any(|l| l.starts_with("- ")),
            "{id} {} -> {} removed files:\n{d}",
            w[0],
            w[1]
        );
    }
}

#[test]
fn nirux_samples_folders_become_not_managed_and_nothing_is_deleted() {
    let v = Vault::new("exclude");
    let a = v.host("othala");
    let b = v.host("void3");
    let dm = |h: &Host| h.home.join("Music/Drum-machines");
    // Before: niruvault syncs everything in the library, the samples
    // folder included (as the 0.1.0 agents did).
    for h in [&a, &b] {
        with_drum_machines(h, false, "");
    }
    write(
        &dm(&a),
        &[
            ("NIRU Drum Samples/Pack1/kick.wav", b"kick"),
            ("NIRU Drum Samples/Pack1/snare.wav", b"snare"),
            ("Other/tom.wav", b"tom"),
        ],
    );
    settle();
    a.sync();
    b.sync();
    a.sync();
    assert_eq!(
        tree(&dm(&b))
            .get("NIRU Drum Samples/Pack1/kick.wav")
            .map(|v| v.as_slice()),
        Some(&b"kick"[..])
    );
    // Now nirux samples owns the folder: both computers leave it out.
    for h in [&a, &b] {
        with_drum_machines(h, true, "");
    }
    // Work on both sides: managed files change, the samples folder gets a
    // new pack on one computer and loses a file on the other.
    write(
        &dm(&a),
        &[
            ("Other/hat.wav", b"hat"),
            ("NIRU Drum Samples/Pack2/new.wav", b"new"),
        ],
    );
    write(&dm(&b), &[("Mine/clap.wav", b"clap")]);
    fs::remove_file(dm(&b).join("NIRU Drum Samples/Pack1/snare.wav")).unwrap();
    settle();
    for h in [&a, &b, &a, &b] {
        let out = h.sync();
        assert!(!out.contains("trash"), "{}: {out}", h.name);
    }
    let (ta, tb) = (tree(&dm(&a)), tree(&dm(&b)));
    // Managed files travel as before.
    for t in [&ta, &tb] {
        assert!(t.contains_key("Other/hat.wav") && t.contains_key("Mine/clap.wav"));
        assert!(t.contains_key("Other/tom.wav"));
        assert!(t.contains_key("NIRU Drum Samples/Pack1/kick.wav"));
    }
    // Not managed: neither copied nor deleted, on either side.
    assert!(
        ta.contains_key("NIRU Drum Samples/Pack1/snare.wav"),
        "a lost a file"
    );
    assert!(ta.contains_key("NIRU Drum Samples/Pack2/new.wav"));
    assert!(!tb.contains_key("NIRU Drum Samples/Pack2/new.wav"));
    assert!(!tb.contains_key("NIRU Drum Samples/Pack1/snare.wav"));
    for h in [&a, &b] {
        assert_eq!(h.project_status("drum-machines"), "in-sync", "{}", h.name);
    }
    // The vault never recorded a deletion: every version still holds the
    // samples it had (they stay as history), and nothing was trashed.
    vault_never_deleted(&a, "drum-machines");
    let first = versions(&a, "drum-machines")
        .into_iter()
        .find(|(_, v)| !v.is_empty())
        .unwrap()
        .1;
    let d = a.ok(&["diff", "drum-machines", &first]);
    assert!(
        !d.lines().any(|l| l.starts_with("+ NIRU Drum Samples")),
        "{d}"
    );
    // A computer that stops leaving it out again gets the vault's copy
    // back without losing its own (the library merge only adds here).
    with_drum_machines(&b, false, "");
    settle();
    b.sync();
    a.sync();
    let tb = tree(&dm(&b));
    assert!(tb.contains_key("NIRU Drum Samples/Pack1/kick.wav"));
    assert_eq!(
        tb.get("NIRU Drum Samples/Pack1/snare.wav")
            .map(|v| v.as_slice()),
        Some(&b"snare"[..]),
        "the file deleted here while not managed comes back"
    );
    assert!(tree(&dm(&a)).contains_key("NIRU Drum Samples/Pack1/snare.wav"));
    assert_eq!(b.project_status("drum-machines"), "in-sync");
    vault_never_deleted(&a, "drum-machines");
}

#[test]
fn excluded_paths_from_the_config_and_samples_toml_are_not_managed() {
    let v = Vault::new("exclude-cfg");
    let a = v.host("othala");
    let b = v.host("void3");
    let lib = |h: &Host| h.home.join("Music/Samples");
    // A collection of its own in nirux samples, inside the samples library.
    for h in [&a, &b] {
        fs::create_dir_all(h.home.join(".config/nirux")).unwrap();
        fs::write(
            h.home.join(".config/nirux/samples.toml"),
            "[samples]\ncollections = [\"NIRU Drum Samples\", \"Field\"]\n\n[samples.local]\n\"Field\" = \"~/Music/Samples/Field\"\n",
        )
        .unwrap();
    }
    write(
        &lib(&a),
        &[
            ("Field/rain.wav", b"rain"),
            ("Loops/l1.wav", b"l1"),
            ("Keys/k1.wav", b"k1"),
        ],
    );
    // A root exclude in the config as well.
    for h in [&a, &b] {
        let p = h.home.join("config/config.toml");
        let t = fs::read_to_string(&p).unwrap();
        fs::write(
            &p,
            t.replace(
                "kind = \"library\"\n",
                "kind = \"library\"\nexclude = [\"Loops/\"]\n",
            ),
        )
        .unwrap();
    }
    settle();
    a.sync();
    b.sync();
    let tb = tree(&lib(&b));
    assert!(tb.contains_key("Keys/k1.wav"));
    assert!(!tb.contains_key("Field/rain.wav") && !tb.contains_key("Loops/l1.wav"));
    // A new version fetched into a folder with local not managed files
    // keeps them (the swap moves them over).
    write(
        &lib(&b),
        &[("Loops/mine.wav", b"m"), ("Field/wind.wav", b"w")],
    );
    write(&lib(&a), &[("Keys/k2.wav", b"k2")]);
    settle();
    a.sync();
    b.sync();
    let tb = tree(&lib(&b));
    assert!(tb.contains_key("Keys/k2.wav"));
    assert_eq!(
        tb.get("Loops/mine.wav").map(|v| v.as_slice()),
        Some(&b"m"[..])
    );
    assert_eq!(
        tb.get("Field/wind.wav").map(|v| v.as_slice()),
        Some(&b"w"[..])
    );
    assert!(!lib(&b).join(".niruvault/kept").exists());
    assert!(tree(&lib(&a)).contains_key("Field/rain.wav"));
    // A bad exclude is refused.
    let p = a.home.join("config/config.toml");
    let t = fs::read_to_string(&p).unwrap();
    fs::write(
        &p,
        t.replace("exclude = [\"Loops/\"]", "exclude = [\"../x\"]"),
    )
    .unwrap();
    assert!(!a.run(&["status"]).status.success());
}
