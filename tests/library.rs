//! The NIRUDAW user library end to end: two computers as separate homes
//! (their own NIRUDAW folders), one real `niruvault serve` store, the
//! command line as the owner and NIRUDAW use it.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_niruvault");
const ID: &str = "nirudaw-library";

fn tmp(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("NIRUVAULT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join(format!(
        "nv-lib-{tag}-{}-{}",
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

impl Drop for Vault {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Vault {
    fn new(tag: &str) -> Vault {
        Vault { dir: tmp(tag) }
    }

    fn host(&self, name: &str) -> Host {
        self.host_with(name, "")
    }

    fn host_with(&self, name: &str, extra: &str) -> Host {
        static D: AtomicU32 = AtomicU32::new(0);
        let h = Host {
            name: name.into(),
            home: self.dir.join(name),
            daw: format!(
                "nvd{}-{}",
                std::process::id() % 100_000,
                D.fetch_add(1, Ordering::Relaxed)
            ),
        };
        let cmd = format!("{BIN} serve --store '{}'", self.dir.join("store").display());
        let cfg = format!(
            "enabled = true\nserver = \"test\"\nquiet_seconds = 1\nhost = \"{}\"\n{extra}\n[[servers]]\nname = \"test\"\nssh = \"local\"\ncommand = \"{}\"\n\n[[roots]]\nname = \"reaper\"\npath = \"{}\"\nkind = \"reaper\"\n",
            h.name,
            cmd.replace('\\', "\\\\").replace('"', "\\\""),
            h.home.join("Music/Reaper-projects").display(),
        );
        fs::create_dir_all(h.home.join("config")).unwrap();
        fs::create_dir_all(h.home.join("Music/Reaper-projects")).unwrap();
        fs::write(h.home.join("config/config.toml"), cfg).unwrap();
        h
    }
}

struct Host {
    name: String,
    home: PathBuf,
    /// The process name that counts as a running NIRUDAW here (each test
    /// its own, so tests running beside it, or a real NIRUDAW, never count).
    daw: String,
}

impl Host {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("HOME", &self.home)
            .env("NIRUVAULT_CONFIG", self.home.join("config"))
            .env("NIRUVAULT_STATE", self.home.join("state"))
            .env("NIRUVAULT_RUNTIME", self.home.join("run"))
            .env("NIRUVAULT_HOST", &self.name)
            .env("NIRUVAULT_LIBRARY_SETTLE_MS", "0")
            .env("NIRUVAULT_NIRUDAW_COMM", &self.daw)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("NIRUDAW_CONFIG")
            .env_remove("DISPLAY");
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

    fn status(&self) -> Value {
        serde_json::from_str(&self.ok(&["status", "--json"])).unwrap()
    }

    /// NIRUDAW's settings folder here.
    fn cfg(&self, rel: &str) -> PathBuf {
        self.home.join(".config/nirudaw").join(rel)
    }

    fn presets(&self, rel: &str) -> PathBuf {
        self.home.join(".local/share/nirux-audio/presets").join(rel)
    }

    fn json(&self, rel: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(self.cfg(rel)).unwrap()).unwrap()
    }

    fn log(&self) -> Vec<Value> {
        serde_json::from_str(&self.ok(&["log", ID, "--json"])).unwrap()
    }
}

/// Write `text` to `p` with its change time `secs` after a fixed moment
/// (so which change is newer never depends on the test's speed).
fn put(p: &Path, text: &str, secs: u64) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs);
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn phrases(beats: &[(&str, f64)]) -> String {
    let v: Vec<Value> = beats
        .iter()
        .map(|(n, b)| json!({"name": n, "beats": b, "hits": []}))
        .collect();
    serde_json::to_string_pretty(&v).unwrap()
}

fn beats(h: &Host, name: &str) -> Option<f64> {
    h.json("drum-phrases.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .and_then(|p| p["beats"].as_f64())
}

/// A full library on `h`, with the per computer files beside it.
fn a_library(h: &Host) {
    put(&h.cfg("strips/LEAD.json"), r#"{"name":"LEAD","v":1}"#, 10);
    put(&h.cfg("templates/VOX.json"), r#"{"name":"VOX"}"#, 10);
    put(
        &h.cfg("project-templates/BAND.json"),
        r#"{"name":"BAND"}"#,
        10,
    );
    put(
        &h.cfg("assist/recipes/Mix.recipe"),
        "name = \"Mix\"\n---\nx\n",
        10,
    );
    put(
        &h.cfg("assist/models.toml"),
        "[[model]]\nname = \"secret\"\n",
        10,
    );
    put(
        &h.presets("nirudrums/Kits/MY KIT.toml"),
        "name = \"MY KIT\"\n",
        10,
    );
    put(
        &h.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 4.0), ("FILL/A", 1.0)]),
        10,
    );
    put(
        &h.cfg("quantize-presets.json"),
        r#"[{"name":"MINE","reference":"Local","dead_ms":5.0}]"#,
        10,
    );
    put(&h.cfg("keys.toml"), "record = [\"E\"]\n", 10);
    put(
        &h.cfg("ui.json"),
        &json!({"lcd_time": true, "snap": {"mode": "Bar", "grid": 0.25, "adaptive": false, "magnetic": true},
                "setups": {"DP-5:3440x1440+0+0": [{"view": "Mix", "monitor": "DP-5", "x": 1, "y": 2, "w": 3, "h": 4}]},
                "mix_modes": {"DP-5:3440x1440+0+0": "Full"},
                "recent_cmds": ["BAKE"]})
        .to_string(),
        10,
    );
    put(
        &h.cfg("settings.json"),
        &json!({"artist": "ENSAMVERK", "retro_secs": 60, "midi_in": "MPK", "clock": "leader",
                "editors": {"DP-5": {"nirurig": [5, 6]}}, "dsp_threads": 3})
        .to_string(),
        10,
    );
    put(
        &h.cfg("devices.json"),
        r#"{"last":"Scarlett","devices":{"Scarlett":{"rate":48000,"buffer":128}}}"#,
        10,
    );
    put(&h.cfg("controllers.json"), r#"{"bindings":[1]}"#, 10);
    put(&h.cfg("setlist.json"), r#"["~/Music/NIRUDAW/A"]"#, 10);
}

#[test]
fn the_library_travels_and_the_per_computer_files_never_move() {
    let v = Vault::new("travel");
    let a = v.host("othala");
    let b = v.host("void3");
    a_library(&a);
    // b's own computer: another card, other MIDI, other screens.
    put(&b.cfg("devices.json"), r#"{"last":"UMC1820"}"#, 5);
    put(
        &b.cfg("settings.json"),
        r#"{"midi_in":"none","dsp_threads":1}"#,
        5,
    );
    put(
        &b.cfg("ui.json"),
        r#"{"setups":{"eDP-1":[]},"recent_cmds":["X"]}"#,
        5,
    );
    let b_devices = fs::read(b.cfg("devices.json")).unwrap();
    a.sync();
    b.sync();
    // Everything of the library is on b.
    assert_eq!(
        fs::read_to_string(b.cfg("strips/LEAD.json")).unwrap(),
        r#"{"name":"LEAD","v":1}"#
    );
    assert!(b.cfg("templates/VOX.json").is_file());
    assert!(b.cfg("project-templates/BAND.json").is_file());
    assert!(b.cfg("assist/recipes/Mix.recipe").is_file());
    assert!(b.presets("nirudrums/Kits/MY KIT.toml").is_file());
    assert_eq!(beats(&b, "PHRASE 1"), Some(4.0));
    assert_eq!(beats(&b, "FILL/A"), Some(1.0));
    assert_eq!(b.json("quantize-presets.json")[0]["name"], "MINE");
    assert!(fs::read_to_string(b.cfg("keys.toml"))
        .unwrap()
        .contains("record = [\"E\"]"));
    let ui = b.json("ui.json");
    assert_eq!(ui["lcd_time"], true);
    assert_eq!(ui["snap"]["mode"], "Bar");
    assert_eq!(ui["mix_modes"]["DP-5:3440x1440+0+0"], "Full");
    // ... and nothing of a's computer.
    assert_eq!(ui["setups"], json!({"eDP-1": []}), "window places stay b's");
    assert_eq!(ui["recent_cmds"], json!(["X"]));
    let st = b.json("settings.json");
    assert_eq!(st["artist"], "ENSAMVERK");
    assert_eq!(st["retro_secs"], 60);
    assert_eq!(st["midi_in"], "none", "MIDI stays b's");
    assert_eq!(st["dsp_threads"], 1);
    assert!(st.get("clock").is_none() && st.get("editors").is_none());
    assert_eq!(fs::read(b.cfg("devices.json")).unwrap(), b_devices);
    assert!(!b.cfg("controllers.json").exists());
    assert!(!b.cfg("setlist.json").exists());
    assert!(
        !b.cfg("assist/models.toml").exists(),
        "ASSIST keys and models stay"
    );
    // The status shows it.
    let s = b.status();
    assert_eq!(s["library"]["on"], true, "{s}");
    assert_eq!(s["library"]["status"], "in-sync", "{s}");
    assert!(s["library"]["items"].as_u64().unwrap() >= 12, "{s}");
    let text = b.ok(&["status"]);
    assert!(text.contains("NIRUDAW library: ok"), "{text}");
    let text = b.ok(&["library", "status"]);
    assert!(
        text.contains("DRUMMER phrases") && text.contains("devices.json"),
        "{text}"
    );
    // A second round changes nothing.
    let n = a.log().len();
    a.sync();
    b.sync();
    assert_eq!(a.log().len(), n, "no new versions without changes");
}

#[test]
fn edits_on_both_the_newest_wins_and_the_other_can_be_restored() {
    let v = Vault::new("newest");
    let a = v.host("othala");
    let b = v.host("void3");
    a_library(&a);
    a.sync();
    b.sync();
    // Both change PHRASE 1 and the LEAD strip; b later for the phrase, a
    // later for the strip. a sends first, b merges.
    put(
        &a.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 8.0), ("FILL/A", 1.0)]),
        100,
    );
    put(
        &a.cfg("strips/LEAD.json"),
        r#"{"name":"LEAD","v":"a"}"#,
        300,
    );
    put(
        &b.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 16.0), ("FILL/A", 1.0), ("NEW", 2.0)]),
        200,
    );
    put(
        &b.cfg("strips/LEAD.json"),
        r#"{"name":"LEAD","v":"b"}"#,
        150,
    );
    a.sync();
    b.sync();
    a.sync();
    for h in [&a, &b] {
        assert_eq!(
            beats(h, "PHRASE 1"),
            Some(16.0),
            "{}: b's phrase is newer",
            h.name
        );
        assert_eq!(beats(h, "NEW"), Some(2.0), "{}", h.name);
        assert_eq!(
            fs::read_to_string(h.cfg("strips/LEAD.json")).unwrap(),
            r#"{"name":"LEAD","v":"a"}"#,
            "{}: a's strip is newer",
            h.name
        );
    }
    // a's older phrase is in the history: put that one item back.
    let log = a.log();
    let mut back = None;
    for e in log.iter().rev() {
        let Some(ver) = e["v"].as_str() else { continue };
        let o = a.run(&["restore", ID, &ver[..10], "phrases/PHRASE 1.json"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        if beats(&a, "PHRASE 1") == Some(8.0) {
            back = Some(ver.to_string());
            break;
        }
    }
    assert!(back.is_some(), "a's 8 beats are in the history");
    // Only that item came back: b's NEW phrase and a's strip stay.
    assert_eq!(beats(&a, "NEW"), Some(2.0));
    assert!(fs::read_to_string(a.cfg("strips/LEAD.json"))
        .unwrap()
        .contains("\"a\""));
    b.sync();
    assert_eq!(beats(&b, "PHRASE 1"), Some(8.0), "the restore travels");
    // b's older strip is in the history too.
    let found = b.log().iter().filter_map(|e| e["v"].as_str()).any(|ver| {
        b.run(&["restore", ID, &ver[..10], "strips/LEAD.json"])
            .status
            .success()
            && fs::read_to_string(b.cfg("strips/LEAD.json"))
                .unwrap()
                .contains("\"b\"")
    });
    assert!(found, "b's strip is in the history");
}

#[test]
fn a_delete_goes_to_the_trash_and_a_missing_folder_is_not_a_delete() {
    let v = Vault::new("delete");
    let a = v.host("othala");
    let b = v.host("void3");
    a_library(&a);
    a.sync();
    b.sync();
    // a deletes a strip and a phrase.
    fs::remove_file(a.cfg("strips/LEAD.json")).unwrap();
    put(
        &a.cfg("drum-phrases.json"),
        &phrases(&[("FILL/A", 1.0)]),
        50,
    );
    a.sync();
    b.sync();
    assert!(!b.cfg("strips/LEAD.json").exists());
    let trashed = b.home.join(".local/share/Trash/files/LEAD.json");
    assert!(trashed.is_file(), "b's copy went to b's trash");
    let info =
        fs::read_to_string(b.home.join(".local/share/Trash/info/LEAD.json.trashinfo")).unwrap();
    assert!(info.contains("strips/LEAD.json"), "{info}");
    assert_eq!(beats(&b, "PHRASE 1"), None);
    assert_eq!(beats(&b, "FILL/A"), Some(1.0));
    // The vault still has it: the version before the delete brings it back.
    let log = b.log();
    let before = log
        .iter()
        .rev()
        .filter_map(|e| e["v"].as_str())
        .nth(1)
        .unwrap()
        .to_string();
    b.ok(&["restore", ID, &before[..10], "strips/LEAD.json"]);
    assert!(b.cfg("strips/LEAD.json").is_file());
    a.sync();
    assert!(a.cfg("strips/LEAD.json").is_file(), "back on a too");
    // A whole folder gone (a new disk, a wiped folder) deletes nothing:
    // the items come back from the vault.
    fs::remove_dir_all(b.home.join(".config/nirudaw")).unwrap();
    b.sync();
    a.sync();
    assert!(a.cfg("templates/VOX.json").is_file());
    assert!(b.cfg("templates/VOX.json").is_file(), "put back on b");
    assert_eq!(beats(&b, "FILL/A"), Some(1.0));
    assert!(!b.cfg("devices.json").exists(), "a's devices never come");
}

#[test]
fn the_first_time_merges_with_a_backup_and_never_replaces() {
    let v = Vault::new("first");
    let a = v.host("othala");
    a_library(&a);
    a.sync();
    // b has used NIRUDAW for a while: its own items, some of the same name.
    let arch = v.dir.join("archive");
    let b = v.host_with("void3", &format!("backup = \"local:{}\"\n", arch.display()));
    put(
        &b.cfg("strips/LEAD.json"),
        r#"{"name":"LEAD","v":"b-new"}"#,
        500,
    );
    put(&b.cfg("strips/BASS.json"), r#"{"name":"BASS"}"#, 5);
    put(
        &b.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 3.0), ("B ONLY", 7.0)]),
        1,
    );
    put(&b.cfg("keys.toml"), "zoom_in = [\"Ctrl+Up\"]\n", 5);
    b.sync();
    // The backup is there and holds b's files as they were.
    let tars: Vec<PathBuf> = fs::read_dir(&arch)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tar"))
        .collect();
    assert_eq!(tars.len(), 1, "{tars:?}");
    assert!(tars[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("void3-nirudaw-library-"));
    let list = Command::new("tar")
        .arg("-tf")
        .arg(&tars[0])
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&list.stdout);
    assert!(
        list.contains("strips/BASS.json") && list.contains("drum-phrases.json"),
        "{list}"
    );
    // Union, the newest of each item wins.
    a.sync();
    for h in [&a, &b] {
        assert!(h.cfg("strips/BASS.json").is_file(), "{}", h.name);
        assert!(
            fs::read_to_string(h.cfg("strips/LEAD.json"))
                .unwrap()
                .contains("b-new"),
            "{}: b's LEAD is newer",
            h.name
        );
        assert_eq!(
            beats(h, "PHRASE 1"),
            Some(4.0),
            "{}: a's phrase is newer",
            h.name
        );
        assert_eq!(beats(h, "B ONLY"), Some(7.0), "{}", h.name);
        assert_eq!(beats(h, "FILL/A"), Some(1.0), "{}", h.name);
        let keys = fs::read_to_string(h.cfg("keys.toml")).unwrap();
        assert!(
            keys.contains("record") && keys.contains("zoom_in"),
            "{}: {keys}",
            h.name
        );
        assert!(h.cfg("templates/VOX.json").is_file(), "{}", h.name);
    }
    // b's older phrase is a version in the vault.
    let kept = b.log().iter().filter_map(|e| e["v"].as_str()).any(|ver| {
        b.run(&["restore", ID, &ver[..10], "phrases/PHRASE 1.json"])
            .status
            .success()
            && beats(&b, "PHRASE 1") == Some(3.0)
    });
    assert!(kept, "b's own PHRASE 1 is in the history");
}

#[test]
fn nothing_is_put_in_place_while_nirudaw_runs() {
    let v = Vault::new("running");
    let a = v.host("othala");
    let b = v.host("void3");
    a_library(&a);
    a.sync();
    b.sync();
    // A NIRUDAW runs on b (a stand-in process named nirudaw).
    let fake = b.home.join("bin").join(&b.daw);
    fs::create_dir_all(fake.parent().unwrap()).unwrap();
    fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut daw = Command::new(&fake).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    put(
        &a.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 12.0), ("FILL/A", 1.0)]),
        100,
    );
    a.sync();
    b.sync();
    assert_eq!(beats(&b, "PHRASE 1"), Some(4.0), "waits while NIRUDAW runs");
    let s = b.status();
    assert_eq!(s["library"]["waiting"], 1, "{s}");
    assert!(b.ok(&["status"]).contains("wait until NIRUDAW is closed"));
    // Meanwhile b's NIRUDAW saves another item: it goes out as usual.
    put(&b.cfg("strips/DRUMS.json"), r#"{"name":"DRUMS"}"#, 120);
    b.sync();
    a.sync();
    assert!(a.cfg("strips/DRUMS.json").is_file());
    assert_eq!(beats(&b, "PHRASE 1"), Some(4.0));
    // b's NIRUDAW also changes the waiting item itself, but a's change is
    // newer: a's stays the newest, b's goes into the history first.
    put(
        &b.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 5.0), ("FILL/A", 1.0)]),
        90,
    );
    b.sync();
    a.sync();
    assert_eq!(beats(&a, "PHRASE 1"), Some(12.0), "a's newer change stays");
    assert_eq!(beats(&b, "PHRASE 1"), Some(5.0), "still waits on b");
    // NIRUDAW starting asks for the waiting changes (it is not counted).
    let o = b.ok(&["library", "apply", "--pid", &daw.id().to_string(), "--json"]);
    assert!(o.contains("\"done\":1"), "{o}");
    assert_eq!(beats(&b, "PHRASE 1"), Some(12.0));
    // b's 5 beats are a version in the vault.
    let pid = daw.id().to_string();
    let kept = b.log().iter().filter_map(|e| e["v"].as_str()).any(|ver| {
        b.run(&["restore", ID, &ver[..10], "phrases/PHRASE 1.json"])
            .status
            .success()
            && b.run(&["library", "apply", "--pid", &pid]).status.success()
            && beats(&b, "PHRASE 1") == Some(5.0)
    });
    assert!(kept, "b's change is in the history");
    let _ = daw.kill();
    let _ = daw.wait();
    // Closed: the next sync puts changes in place at once (the restore's
    // result first, then a newer one from a).
    b.sync();
    assert_eq!(beats(&b, "PHRASE 1"), Some(5.0));
    put(
        &a.cfg("drum-phrases.json"),
        &phrases(&[("PHRASE 1", 13.0), ("FILL/A", 1.0)]),
        200,
    );
    a.sync();
    b.sync();
    assert_eq!(beats(&b, "PHRASE 1"), Some(13.0));
    assert_eq!(b.status()["library"]["waiting"], 0);
}

#[test]
fn the_library_can_be_turned_off_per_computer() {
    let v = Vault::new("off");
    let a = v.host("othala");
    let b = v.host("void3");
    a_library(&a);
    a.sync();
    b.ok(&["library", "off"]);
    b.sync();
    assert!(!b.cfg("strips/LEAD.json").exists());
    let s = b.status();
    assert_eq!(s["library"]["on"], false, "{s}");
    assert!(b.ok(&["status"]).contains("NIRUDAW library: off"));
    let cfg = fs::read_to_string(b.home.join("config/config.toml")).unwrap();
    assert!(cfg.contains("nirudaw_library = false"), "{cfg}");
    assert!(
        !cfg.contains(ID),
        "the mirror root is never written to the config"
    );
    b.ok(&["library", "on"]);
    b.sync();
    assert!(b.cfg("strips/LEAD.json").is_file());
}

#[test]
fn without_the_first_backup_nothing_moves() {
    let v = Vault::new("nobackup");
    let a = v.host("othala");
    a_library(&a);
    a.sync();
    let n = a.log().len();
    let b = v.host_with("void3", "backup = \"local:/proc/no-such-place\"\n");
    put(&b.cfg("strips/MINE.json"), r#"{"name":"MINE"}"#, 5);
    b.sync();
    assert!(
        !b.cfg("strips/LEAD.json").exists(),
        "nothing fetched before the backup"
    );
    assert_eq!(a.log().len(), n, "nothing sent before the backup");
    let s = b.status();
    assert!(
        s["library"]["detail"].as_str().unwrap().contains("backup"),
        "{s}"
    );
    assert_ne!(s["summary"], "attention", "waiting is not an error: {s}");
}
