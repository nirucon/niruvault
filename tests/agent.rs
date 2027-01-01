//! Agents end to end: two computers as separate homes, each with its own
//! running agent, one real server; changes travel by themselves.
#![allow(dead_code)]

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

struct Agent(std::process::Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(h: &Host) -> Agent {
    let a = Agent(h.cmd(&["agent"]).spawn().unwrap());
    for _ in 0..100 {
        if h.home.join("run/agent.sock").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    a
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) -> f64 {
    let t = std::time::Instant::now();
    while t.elapsed().as_secs() < secs {
        if f() {
            return t.elapsed().as_secs_f64();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn agents_carry_a_save_to_the_other_computer_and_show_who_has_it_open() {
    let v = Vault::new("agents");
    let a = v.host("othala");
    let b = v.host("void3");
    write(&a.reaper("Live"), &[("Live.RPP", b"v1")]);
    let _aa = start(&a);
    let _ab = start(&b);
    let t = wait_for("the first copy on void3", 40, || {
        b.reaper("Live/Live.RPP").exists()
    });
    eprintln!("first copy after {t:.1} s");
    // A save on othala: void3 has it soon after the quiet time (1 s).
    fs::write(a.reaper("Live/Live.RPP"), b"v2").unwrap();
    let t = wait_for("the save on void3", 30, || {
        fs::read(b.reaper("Live/Live.RPP"))
            .map(|c| c == b"v2")
            .unwrap_or(false)
    });
    eprintln!("a save reached the other computer after {t:.1} s");
    // othala opens it in REAPER; void3 is told when it opens it too.
    let o = a.ok(&[
        "open",
        &a.reaper("Live/Live.RPP").to_string_lossy(),
        "--app",
        "reaper",
        "--json",
    ]);
    assert!(o.contains("\"action\":\"newest\""), "{o}");
    let o = b.ok(&[
        "open",
        &b.reaper("Live").to_string_lossy(),
        "--app",
        "nirudaw",
        "--json",
    ]);
    assert!(o.contains("othala") && o.contains("reaper"), "{o}");
    // While void3 has it open, a newer version waits until it closes.
    fs::write(a.reaper("Live/Live.RPP"), b"v3").unwrap();
    wait_for("newer on void3", 30, || {
        b.status()["projects"][0]["status"] == "newer"
    });
    assert_eq!(fs::read(b.reaper("Live/Live.RPP")).unwrap(), b"v2");
    b.ok(&["close", &b.reaper("Live").to_string_lossy()]);
    wait_for("v3 after close", 30, || {
        fs::read(b.reaper("Live/Live.RPP"))
            .map(|c| c == b"v3")
            .unwrap_or(false)
    });
    // The bar file is there and says ok.
    let bar: serde_json::Value =
        serde_json::from_slice(&fs::read(b.home.join("run/bar.json")).unwrap()).unwrap();
    assert!(
        bar["summary"] == "ok" || bar["summary"] == "syncing",
        "{bar}"
    );
    // Pause holds everything.
    b.ok(&["pause"]);
    assert_eq!(b.status()["summary"], "paused");
    b.ok(&["resume"]);
}

#[test]
fn the_agent_is_alone_and_the_command_line_works_without_it() {
    let v = Vault::new("single");
    let a = v.host("othala");
    let _x = start(&a);
    let o = a.run(&["agent"]);
    assert!(!o.status.success());
    // open/saved/close never fail, with or without an agent.
    let b = v.host("void3");
    let o = b.ok(&["open", "/nowhere/x.RPP", "--json"]);
    assert!(o.contains("no-agent"), "{o}");
}

#[test]
fn agents_carry_the_nirudaw_library_and_never_write_while_it_runs() {
    let v = Vault::new("library");
    let a = v.host("othala");
    let b = v.host("void3");
    let cfg = |h: &Host, rel: &str| h.home.join(".config/nirudaw").join(rel);
    write(
        &a.home.join(".config/nirudaw"),
        &[("strips/LEAD.json", b"{\"name\":\"LEAD\"}")],
    );
    // On void3 a stand-in NIRUDAW (its own process name, so nothing else
    // running here counts).
    let daw = format!("nvag{}", std::process::id() % 100_000);
    let fake = b.home.join("bin").join(&daw);
    fs::create_dir_all(fake.parent().unwrap()).unwrap();
    fs::write(&fake, "#!/bin/sh\nsleep 120\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let _aa = start(&a);
    let _ab = Agent(
        b.cmd(&["agent"])
            .env("NIRUVAULT_NIRUDAW_COMM", &daw)
            .spawn()
            .unwrap(),
    );
    let t = wait_for("the strip on void3", 40, || {
        cfg(&b, "strips/LEAD.json").exists()
    });
    eprintln!("first library copy after {t:.1} s");
    // A phrase saved in NIRUDAW on othala: the agent sees it by itself.
    fs::write(
        cfg(&a, "drum-phrases.json"),
        b"[{\"name\":\"PHRASE 1\",\"beats\":4.0,\"hits\":[]}]",
    )
    .unwrap();
    let t = wait_for("the phrase on void3", 40, || {
        fs::read_to_string(cfg(&b, "drum-phrases.json"))
            .map(|t| t.contains("PHRASE 1"))
            .unwrap_or(false)
    });
    eprintln!("a library change reached the other computer after {t:.1} s");
    let bar: serde_json::Value =
        serde_json::from_slice(&fs::read(b.home.join("run/bar.json")).unwrap()).unwrap();
    assert_eq!(bar["library"]["on"], true, "{bar}");
    // NIRUDAW runs on void3: the next change waits, then comes by itself
    // once it is closed.
    let mut run = std::process::Command::new(&fake).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    fs::write(
        cfg(&a, "drum-phrases.json"),
        b"[{\"name\":\"PHRASE 1\",\"beats\":8.0,\"hits\":[]}]",
    )
    .unwrap();
    wait_for("waiting on void3", 40, || {
        b.status()["library"]["waiting"] == 1
    });
    assert!(fs::read_to_string(cfg(&b, "drum-phrases.json"))
        .unwrap()
        .contains("4.0"));
    let _ = run.kill();
    let _ = run.wait();
    let t = wait_for("the phrase after NIRUDAW closed", 40, || {
        fs::read_to_string(cfg(&b, "drum-phrases.json"))
            .map(|t| t.contains("8.0"))
            .unwrap_or(false)
    });
    eprintln!("put in place {t:.1} s after NIRUDAW closed");
}
