//! The command line.

use crate::config::{Config, Server};
use crate::engine::{Engine, Mode, View};
use crate::ipc;
use crate::util::{human_bytes, local_time};
use serde_json::{json, Value};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

pub const HELP: &str = "NIRUVAULT: DAW projects and sample libraries, the same on every computer.

Usage:
  niruvault                         the window (the status without a display)
  niruvault status [--json]         every project and its state
  niruvault sync [PROJECT] [--background]
  niruvault pull [PROJECT]          only fetch
  niruvault push [PROJECT]          only send
  niruvault log PROJECT [--json]    the versions of a project
  niruvault diff PROJECT A [B]      files changed from version A to B (or this computer)
  niruvault restore PROJECT VERSION [PATH]
                                    make an old version the newest again
                                    (PATH: only that file of a library)
  niruvault conflicts               projects changed in two places
  niruvault resolve PROJECT mine|theirs|both
  niruvault open PATH [--app NAME] [--json] [--wait SECONDS]
  niruvault saved PATH              a DAW saved (push after a short quiet time)
  niruvault close PATH              a DAW closed the project
  niruvault pause | resume
  niruvault confirm ROOT            allow the trash after many projects vanished
  niruvault du                      the vault's size on the server
  niruvault prune [--dry-run]       thin old versions and free their space
  niruvault init [--server SSH] [--store DIR] [--enable]
  niruvault enable [--backup SSH:DIR] a backup of the folders on the server, then on
  niruvault library [status|on|off] the NIRUDAW library (presets, templates,
                                    phrases, kits, keys, desk settings)
  niruvault library apply [--pid N] put waiting library changes in place now
  niruvault agent [--replace]       the background program (started with the session)
  niruvault serve --store DIR       the server side (run over SSH)

PROJECT is an id (reaper/NAME, nirudaw/NAME, drum-machines, nirudaw-library), a name or a path.
Settings: ~/.config/niruvault/config.toml. Log: ~/.local/state/niruvault/agent.log.";

fn flag(args: &[String], f: &str) -> bool {
    args.iter().any(|a| a == f)
}

fn opt(args: &[String], f: &str) -> Option<String> {
    args.iter()
        .position(|a| a == f)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Positional arguments (options and their values left out).
fn pos(args: &[String]) -> Vec<String> {
    let with_value = [
        "--app",
        "--wait",
        "--server",
        "--store",
        "--command",
        "--pid",
    ];
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if with_value.contains(&a.as_str()) {
            skip = true;
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn die(msg: impl std::fmt::Display) -> i32 {
    eprintln!("niruvault: {msg}");
    1
}

/// An engine working here, when no agent runs (holds the state lock).
struct Direct {
    e: Engine,
    _lock: std::fs::File,
}

fn direct() -> Result<Direct, String> {
    let cfg = Config::load()?;
    std::fs::create_dir_all(crate::util::state_dir()).map_err(|e| e.to_string())?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::util::state_dir().join("lock"))
        .map_err(|e| e.to_string())?;
    // SAFETY: valid descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("the agent holds the state but does not answer; try again in a moment".into());
    }
    let mut e = Engine::new(cfg);
    e.quiet_ns = 2_000_000_000;
    Ok(Direct { e, _lock: f })
}

/// Ask the agent, or do it here when none runs.
fn ask(req: Value, wait: Duration) -> Result<Value, String> {
    match ipc::request(&req, wait) {
        Ok(v) => Ok(v),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            let mut d = direct()?;
            Ok(local(&mut d.e, &req))
        }
        Err(e) => Err(e.to_string()),
    }
}

fn local(e: &mut Engine, req: &Value) -> Value {
    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let r = |x: std::io::Result<String>| match x {
        Ok(m) => json!({"ok": true, "message": m}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    };
    match s("cmd").as_str() {
        "status" => {
            if e.cfg.enabled {
                let _ = e.refresh_heads();
            }
            json!({"ok": true, "state": e.view()})
        }
        "sync" => {
            let mode = match s("mode").as_str() {
                "pull" => Mode::PullOnly,
                "push" => Mode::PushOnly,
                _ => Mode::Both,
            };
            if !e.cfg.enabled {
                return json!({"ok": false, "error": "NIRUVAULT is off on this computer (niruvault init --enable)"});
            }
            let p = s("project");
            let n = if p.is_empty() {
                e.sync_all(mode)
            } else {
                match e.refresh_heads() {
                    Ok(()) => usize::from(e.sync_one(&p, mode).is_err()),
                    Err(err) => {
                        return json!({"ok": false, "error": format!("the server is not reachable: {err}")})
                    }
                }
            };
            json!({"ok": true, "attention": n, "online": e.online})
        }
        "log" => match e.log(&s("project")) {
            Ok(l) => json!({"ok": true, "versions": l}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        },
        "diff" => {
            let b = req.get("b").and_then(Value::as_str);
            match e.diff(&s("project"), &s("a"), b) {
                Ok(d) => {
                    json!({"ok": true, "added": d.added, "removed": d.removed, "changed": d.changed})
                }
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            }
        }
        "restore" => {
            let only = req.get("path").and_then(Value::as_str);
            r(e.restore_path(&s("project"), &s("version"), only))
        }
        "library-apply" => {
            let pid = req.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            let (done, waiting) = e.userlib_apply(pid);
            json!({"ok": true, "done": done, "waiting": waiting})
        }
        "resolve" => r(e.resolve(&s("project"), &s("choice"))),
        "pause" | "resume" => {
            e.state.paused = s("cmd") == "pause";
            let _ = e.state.save();
            json!({"ok": true})
        }
        "confirm" => {
            e.state.held_roots.remove(&s("root"));
            let _ = e.state.save();
            json!({"ok": true})
        }
        "du" => match e.conn().and_then(|c| c.du()) {
            Ok(d) => json!({"ok": true, "du": d}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        },
        "prune" => {
            let dry = req.get("dry").and_then(Value::as_bool).unwrap_or(false);
            match e.conn().and_then(|c| Ok((c.prune(dry)?, c.gc(dry)?))) {
                Ok(((pv, kept), (o, b))) => {
                    json!({"ok": true, "pruned": pv, "kept": kept, "objects": o, "bytes": b})
                }
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            }
        }
        // Integration calls are only for a running agent.
        "open" | "saved" | "close" => json!({"ok": true, "action": "no-agent"}),
        other => json!({"ok": false, "error": format!("unknown command {other}")}),
    }
}

fn view() -> Result<View, String> {
    let v = ask(json!({"cmd": "status"}), Duration::from_secs(5))?;
    serde_json::from_value(v.get("state").cloned().unwrap_or(Value::Null))
        .map_err(|e| e.to_string())
}

/// A project id from what the owner typed: an id, a unique name, a path.
fn project_arg(arg: &str) -> Result<String, String> {
    let p = Path::new(arg);
    if arg.contains('/') && p.exists() {
        let cfg = Config::load()?;
        let e = Engine::new(cfg);
        if let Some(pl) = e.project_of(p) {
            return Ok(pl.id);
        }
    }
    let v = view()?;
    if v.projects.iter().any(|x| x.id == arg) {
        return Ok(arg.into());
    }
    let by_name: Vec<&str> = v
        .projects
        .iter()
        .filter(|x| x.name.eq_ignore_ascii_case(arg))
        .map(|x| x.id.as_str())
        .collect();
    match by_name.len() {
        1 => Ok(by_name[0].into()),
        0 => {
            if arg.contains('/') {
                Ok(arg.into())
            } else {
                Err(format!("no project {arg:?}"))
            }
        }
        _ => Err(format!("{arg:?} is ambiguous: {}", by_name.join(", "))),
    }
}

fn mark(status: &str) -> &'static str {
    match status {
        "in-sync" => "ok",
        "local-changes" => "to send",
        "newer" => "newer there",
        "uploading" => "sending",
        "downloading" => "fetching",
        "conflict" => "CONFLICT",
        "error" => "ERROR",
        "offline" => "waiting",
        "remote" => "only on the server",
        "missing" => "missing here",
        "trashed" => "trashed",
        "new" => "new",
        _ => "?",
    }
}

fn print_status(v: &View) {
    println!(
        "NIRUVAULT {} on {}: {}{}",
        v.agent,
        v.host,
        v.summary,
        if v.server.is_empty() {
            String::new()
        } else {
            format!(
                " (server {}{})",
                v.server,
                if v.online { "" } else { ", not reachable" }
            )
        }
    );
    if !v.enabled {
        println!("Off on this computer. Turn it on with: niruvault init --enable");
        return;
    }
    if let Some(t) = &v.transfer {
        println!(
            "{} {}: {} of {}",
            if t.dir == "up" { "Sending" } else { "Fetching" },
            t.project,
            human_bytes(t.done),
            human_bytes(t.total)
        );
    }
    for h in &v.held {
        println!("HELD: {h}");
    }
    let w = v
        .projects
        .iter()
        .map(|p| p.id.chars().count())
        .max()
        .unwrap_or(10)
        .min(48);
    for p in &v.projects {
        let mut extra = String::new();
        if let Some(l) = &p.lock {
            if !l.mine {
                extra.push_str(&format!(
                    "  open on {} since {}",
                    l.host,
                    local_time(l.since)
                ));
            }
        }
        if !p.detail.is_empty() {
            extra.push_str(&format!("  {}", p.detail));
        }
        println!(
            "  {:<w$}  {:<16} {:>9}{extra}",
            p.id,
            mark(&p.status),
            human_bytes(p.bytes),
            w = w
        );
    }
    if let Some(l) = &v.library {
        if l.on {
            println!(
                "NIRUDAW library: {}, {} item{}{}",
                mark(&l.status),
                l.items,
                if l.items == 1 { "" } else { "s" },
                if l.detail.is_empty() {
                    String::new()
                } else {
                    format!("; {}", l.detail)
                }
            );
        } else {
            println!("NIRUDAW library: off (niruvault library on)");
        }
    }
    if !v.skipped.is_empty() {
        println!(
            "Not projects (no project file), left alone: {}",
            v.skipped.join(", ")
        );
    }
    if v.last_sync > 0 {
        println!("Last sync: {}", crate::util::ago(v.last_sync));
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let cmd = args.first().cloned().unwrap_or_default();
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let p = pos(&rest);
    let json_out = flag(&rest, "--json");
    match cmd.as_str() {
        "--version" | "-V" | "version" => {
            println!("niruvault {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "--help" | "-h" | "help" => {
            println!("{HELP}");
            0
        }
        "serve" => {
            let Some(store) = opt(&rest, "--store") else {
                return die("serve needs --store DIR");
            };
            match crate::serve::serve(&crate::config::expand(&store)) {
                Ok(()) => 0,
                Err(e) => die(e),
            }
        }
        "agent" => match crate::agent::run(flag(&rest, "--replace")) {
            Ok(()) => 0,
            Err(e) => die(e),
        },
        "status" => match view() {
            Ok(v) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                } else {
                    print_status(&v);
                }
                0
            }
            Err(e) => die(e),
        },
        "sync" | "pull" | "push" => {
            let mode = match cmd.as_str() {
                "pull" => "pull",
                "push" => "push",
                _ => "both",
            };
            let mut req =
                json!({"cmd": "sync", "mode": mode, "background": flag(&rest, "--background")});
            if let Some(a) = p.first() {
                match project_arg(a) {
                    Ok(id) => req["project"] = json!(id),
                    Err(e) => return die(e),
                }
            }
            match ask(req, Duration::from_secs(24 * 3600)) {
                Ok(_) => {
                    if !flag(&rest, "--background") {
                        if let Ok(v) = view() {
                            print_status(&v);
                        }
                    }
                    0
                }
                Err(e) => die(e),
            }
        }
        "log" => {
            let Some(a) = p.first() else {
                return die("log PROJECT");
            };
            let id = match project_arg(a) {
                Ok(i) => i,
                Err(e) => return die(e),
            };
            match ask(
                json!({"cmd": "log", "project": id}),
                Duration::from_secs(60),
            ) {
                Ok(v) => {
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&v["versions"]).unwrap_or_default()
                        );
                        return 0;
                    }
                    let entries: Vec<crate::proto::LogEntry> =
                        serde_json::from_value(v["versions"].clone()).unwrap_or_default();
                    println!("{id}:");
                    for e in entries.iter().rev() {
                        let v = e.v.map(|h| h.short()).unwrap_or_else(|| "-".repeat(10));
                        let what = match e.kind.as_str() {
                            "commit" => "saved",
                            "keep" => "kept (conflict)",
                            "resolve" => "chosen",
                            "restore" => "restored",
                            "trash" => "trashed",
                            "settle" => "settled",
                            k => k,
                        };
                        let msg = if e.msg.is_empty() {
                            String::new()
                        } else {
                            format!("  {}", e.msg)
                        };
                        println!(
                            "  {v}  {}  {:<10} {:<16} {:>9}{msg}",
                            local_time(e.time),
                            e.host,
                            what,
                            if e.bytes > 0 {
                                human_bytes(e.bytes)
                            } else {
                                String::new()
                            }
                        );
                    }
                    0
                }
                Err(e) => die(e),
            }
        }
        "diff" => {
            if p.len() < 2 {
                return die("diff PROJECT A [B]");
            }
            let id = match project_arg(&p[0]) {
                Ok(i) => i,
                Err(e) => return die(e),
            };
            let mut req = json!({"cmd": "diff", "project": id, "a": p[1]});
            if let Some(b) = p.get(2) {
                req["b"] = json!(b);
            }
            match ask(req, Duration::from_secs(300)) {
                Ok(v) => {
                    for (k, sign) in [("added", "+"), ("removed", "-"), ("changed", "~")] {
                        if let Some(a) = v[k].as_array() {
                            for x in a {
                                println!(
                                    "{sign} {}  {}",
                                    x[0].as_str().unwrap_or(""),
                                    human_bytes(x[1].as_u64().unwrap_or(0))
                                );
                            }
                        }
                    }
                    0
                }
                Err(e) => die(e),
            }
        }
        "restore" | "resolve" => {
            if p.len() < 2 {
                return die(format!(
                    "{cmd} PROJECT {}",
                    if cmd == "restore" {
                        "VERSION"
                    } else {
                        "mine|theirs|both"
                    }
                ));
            }
            let id = match project_arg(&p[0]) {
                Ok(i) => i,
                Err(e) => return die(e),
            };
            let req = if cmd == "restore" {
                let mut r = json!({"cmd": "restore", "project": id, "version": p[1]});
                if let Some(only) = p.get(2) {
                    r["path"] = json!(only);
                }
                r
            } else {
                json!({"cmd": "resolve", "project": id, "choice": p[1]})
            };
            match ask(req, Duration::from_secs(24 * 3600)) {
                Ok(v) => {
                    println!("{}", v["message"].as_str().unwrap_or("done"));
                    0
                }
                Err(e) => die(e),
            }
        }
        "conflicts" => match view() {
            Ok(v) => {
                let c: Vec<_> = v
                    .projects
                    .iter()
                    .filter(|p| p.status == "conflict")
                    .collect();
                if c.is_empty() {
                    println!("No conflicts.");
                }
                for p in c {
                    println!(
                        "{}: {}\n  niruvault resolve \"{}\" mine|theirs|both",
                        p.id, p.detail, p.id
                    );
                }
                0
            }
            Err(e) => die(e),
        },
        "open" | "saved" | "close" => {
            // Never in a DAW's way: without an agent this is a quiet no-op.
            let Some(path) = p.first() else {
                return die(format!("{cmd} PATH"));
            };
            let abs = std::fs::canonicalize(path).unwrap_or_else(|_| Path::new(path).to_path_buf());
            let app = opt(&rest, "--app").unwrap_or_else(|| "daw".into());
            let wait = opt(&rest, "--wait")
                .and_then(|w| w.parse::<u64>().ok())
                .unwrap_or(if cmd == "open" { 120 } else { 10 });
            let req = json!({"cmd": cmd, "path": abs.to_string_lossy(), "app": app});
            let v = match ipc::request(&req, Duration::from_secs(wait)) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    json!({"ok": true, "action": "busy", "message": "the vault is still working on it"})
                }
                Err(_) => json!({"ok": true, "action": "no-agent"}),
            };
            if json_out {
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
            } else if let Some(m) = v
                .get("message")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
            {
                println!("{m}");
            }
            0
        }
        "pause" | "resume" => match ask(json!({"cmd": cmd}), Duration::from_secs(3600)) {
            Ok(_) => {
                println!(
                    "{}",
                    if cmd == "pause" {
                        "Paused."
                    } else {
                        "Running."
                    }
                );
                0
            }
            Err(e) => die(e),
        },
        "confirm" => {
            let Some(root) = p.first() else {
                return die("confirm ROOT");
            };
            match ask(
                json!({"cmd": "confirm", "root": root}),
                Duration::from_secs(3600),
            ) {
                Ok(_) => 0,
                Err(e) => die(e),
            }
        }
        "du" => match ask(json!({"cmd": "du"}), Duration::from_secs(600)) {
            Ok(v) => {
                let d: crate::proto::DuInfo =
                    serde_json::from_value(v["du"].clone()).unwrap_or_default();
                println!(
                    "{} projects, {} versions, {} in {} objects; the server has {} free of {}",
                    d.projects,
                    d.versions,
                    human_bytes(d.bytes),
                    d.objects,
                    human_bytes(d.free),
                    human_bytes(d.total)
                );
                0
            }
            Err(e) => die(e),
        },
        "prune" => match ask(
            json!({"cmd": "prune", "dry": flag(&rest, "--dry-run")}),
            Duration::from_secs(3600),
        ) {
            Ok(v) => {
                println!(
                    "{} old versions {} ({} kept), {} objects, {} {}",
                    v["pruned"],
                    if flag(&rest, "--dry-run") {
                        "would go"
                    } else {
                        "removed"
                    },
                    v["kept"],
                    v["objects"],
                    human_bytes(v["bytes"].as_u64().unwrap_or(0)),
                    if flag(&rest, "--dry-run") {
                        "to free"
                    } else {
                        "freed"
                    }
                );
                0
            }
            Err(e) => die(e),
        },
        "library" => library(&p, &rest, json_out),
        "enable" => match enable(opt(&rest, "--backup").as_deref()) {
            Ok(m) => {
                println!("{m}");
                0
            }
            Err(e) => die(e),
        },
        "init" => {
            let mut c = Config::load().unwrap_or_default();
            if let Some(ssh) = opt(&rest, "--server") {
                let name = ssh.rsplit('@').next().unwrap_or(&ssh).to_string();
                let command = match opt(&rest, "--store") {
                    Some(st) => format!(".local/bin/niruvault serve --store {st}"),
                    None => crate::config::DEFAULT_COMMAND.into(),
                };
                c.servers.retain(|s| s.name != name);
                c.servers.push(Server {
                    name: name.clone(),
                    ssh,
                    command,
                });
                c.server = name;
            }
            if flag(&rest, "--enable") {
                c.enabled = true;
            }
            if flag(&rest, "--disable") {
                c.enabled = false;
            }
            if let Err(e) = c.check().and_then(|_| c.save()) {
                return die(e);
            }
            println!(
                "{} written ({}).",
                crate::config::path().display(),
                if c.enabled { "on" } else { "off" }
            );
            0
        }
        "" => {
            if std::env::var_os("DISPLAY").is_some() {
                crate::gui::run()
            } else {
                main(vec!["status".into()])
            }
        }
        "gui" | "window" => crate::gui::run(),
        // Measuring: read a folder twice (the second time from the cache),
        // nothing is written or sent.
        "scan" => {
            let Some(dir) = p.first() else {
                return die("scan DIR");
            };
            let rules = crate::ignore::Rules::new(false);
            let mut cache = crate::scan::Cache::default();
            for pass in ["first", "again"] {
                let t = std::time::Instant::now();
                match crate::scan::scan(Path::new(dir), "scan", "here", &rules, &mut cache, 0) {
                    Ok(s) => println!(
                        "{pass}: {} files, {}, {} hashed, {:.1} ms",
                        s.manifest.file_count(),
                        human_bytes(s.manifest.bytes()),
                        s.hashed,
                        t.elapsed().as_secs_f64() * 1000.0
                    ),
                    Err(e) => return die(e),
                }
            }
            0
        }
        other => die(format!("unknown command {other:?} (niruvault --help)")),
    }
}

/// `niruvault library ...`.
fn library(p: &[String], rest: &[String], json_out: bool) -> i32 {
    use crate::userlib;
    match p.first().map(String::as_str).unwrap_or("status") {
        "on" | "off" => {
            let on = p[0] == "on";
            let mut c = match Config::load() {
                Ok(c) => c,
                Err(e) => return die(e),
            };
            c.nirudaw_library = on;
            if let Err(e) = c.check().and_then(|_| c.save()) {
                return die(e);
            }
            println!(
                "{}",
                if on {
                    "The NIRUDAW library syncs on this computer (the first time: a backup, then merged with the vault's)."
                } else {
                    "The NIRUDAW library is not synced on this computer any more; its files stay as they are."
                }
            );
            0
        }
        "apply" => {
            let pid = opt(rest, "--pid").and_then(|v| v.parse::<u64>().ok());
            let wait = opt(rest, "--wait")
                .and_then(|w| w.parse::<u64>().ok())
                .unwrap_or(10);
            let req = json!({"cmd": "library-apply", "pid": pid});
            // Never in NIRUDAW's way: a busy or missing agent is fine.
            let v = match ipc::request(&req, Duration::from_secs(wait)) {
                Ok(v) => v,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        || e.kind() == std::io::ErrorKind::ConnectionRefused =>
                {
                    match direct() {
                        Ok(mut d) => local(&mut d.e, &req),
                        Err(e) => json!({"ok": true, "done": 0, "waiting": 0, "note": e}),
                    }
                }
                Err(_) => json!({"ok": true, "done": 0, "waiting": 0, "note": "busy"}),
            };
            if json_out {
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
            } else {
                println!(
                    "{} put in place, {} waiting",
                    v["done"].as_u64().unwrap_or(0),
                    v["waiting"].as_u64().unwrap_or(0)
                );
            }
            0
        }
        "status" => {
            let c = Config::load().unwrap_or_default();
            let d = userlib::Dirs::here();
            let live = userlib::read_live(&userlib::sources(&d), i64::MAX);
            let view = view().ok().and_then(|v| v.library);
            if json_out {
                let items: Vec<&String> = live.items.keys().collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "on": c.enabled && c.nirudaw_library,
                        "view": view,
                        "mirror": userlib::mirror_dir(),
                        "items": items,
                    }))
                    .unwrap_or_default()
                );
                return 0;
            }
            println!(
                "NIRUDAW library: {}",
                match (c.enabled, c.nirudaw_library) {
                    (false, _) => "NIRUVAULT is off on this computer".to_string(),
                    (true, false) => "off on this computer (niruvault library on)".to_string(),
                    (true, true) => match &view {
                        Some(l) if !l.detail.is_empty() =>
                            format!("{}; {}", mark(&l.status), l.detail),
                        Some(l) => mark(&l.status).to_string(),
                        None => "on".to_string(),
                    },
                }
            );
            println!("Synced (the newest change of each item wins; every version is in `niruvault log {}`):", userlib::ID);
            for s in userlib::sources(&d) {
                let n = live
                    .items
                    .keys()
                    .filter(|k| k.split('/').next() == Some(s.mirror))
                    .count();
                println!(
                    "  {:<18} {:>4}  {}  ({})",
                    s.mirror,
                    n,
                    s.what,
                    s.live.display()
                );
            }
            println!(
                "  {:<18}       reference songs and their loop regions, as a library of its own ({})",
                userlib::REFS_ID,
                d.references().display()
            );
            println!("Never synced (this computer's):");
            for (f, why) in userlib::MACHINE_FILES {
                println!("  {f}: {why}");
            }
            println!("Undo one item: niruvault log {0}, then niruvault restore {0} VERSION PATH (PATH as in niruvault diff {0} VERSION).", userlib::ID);
            0
        }
        other => die(format!("library {other:?}: status, on, off or apply")),
    }
}

pub const DEFAULT_BACKUP: &str = "niru@nifelheim:/srv/archive/daw-preimport";
/// The backups' folder on the server.
pub const ARCHIVE_DIR: &str = "/srv/archive/daw-preimport";

/// Run `script` on `ssh` (`local`: here), feeding it `input` if given.
fn remote(ssh: &str, script: &str) -> std::process::Command {
    if ssh == "local" {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(script);
        c
    } else {
        let mut c = std::process::Command::new("ssh");
        c.args(crate::client::ssh_args(ssh)).arg(script);
        c
    }
}

/// A verified tar of `names` (relative to `base`) at `dest` (`SSH:DIR`,
/// `local:DIR` for a folder here), as `DIR/LABEL-STAMP.tar`: every byte
/// arrived and the tar lists every entry, else an error and nothing is
/// left but a `.part`. Returns the file's place.
pub fn archive(dest: &str, base: &Path, names: &[String], label: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let (ssh, dir) = dest.split_once(':').ok_or("a backup place is SSH:DIR")?;
    // Every entry tar will list: the folders and all below them.
    let mut entries = 0u64;
    fn count(p: &std::path::Path, n: &mut u64) {
        *n += 1;
        if let Ok(md) = std::fs::symlink_metadata(p) {
            if md.is_dir() {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        count(&e.path(), n);
                    }
                }
            }
        }
    }
    for n in names {
        count(&base.join(n), &mut entries);
    }
    let stamp = crate::util::local_time(crate::util::now()).replace(['-', ' ', ':'], "");
    let file = format!("{dir}/{label}-{}.tar", &stamp[..12.min(stamp.len())]);
    println!(
        "Backing up {} ({} entries) to {ssh}:{file} ...",
        names.join(", "),
        entries
    );
    let mut tar = std::process::Command::new("tar")
        .arg("-C")
        .arg(base)
        .arg("-cf")
        .arg("-")
        .args(names)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("tar: {e}"))?;
    let mut up = remote(
        ssh,
        &format!("set -e; mkdir -p '{dir}'; cat > '{file}.part'; stat -c %s '{file}.part'"),
    )
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .spawn()
    .map_err(|e| format!("ssh: {e}"))?;
    let mut sent = 0u64;
    {
        let mut from = tar.stdout.take().ok_or("tar")?;
        let mut to = up.stdin.take().ok_or("ssh")?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = from.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            to.write_all(&buf[..n])
                .map_err(|e| format!("sending the backup: {e}"))?;
            sent += n as u64;
        }
    }
    let tar_ok = tar.wait().map(|s| s.success()).unwrap_or(false);
    let out = up.wait_with_output().map_err(|e| e.to_string())?;
    let got: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if !tar_ok || !out.status.success() || got != sent {
        return Err(format!(
            "the backup did not arrive whole ({got} of {sent} bytes)"
        ));
    }
    let check = remote(ssh, &format!("tar -tf '{file}.part' | wc -l"))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let listed: u64 = String::from_utf8_lossy(&check.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if listed != entries {
        return Err(format!(
            "the backup lists {listed} entries, the folders have {entries}"
        ));
    }
    let fin = remote(ssh, &format!("mv '{file}.part' '{file}'"))
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if !fin.success() {
        return Err("could not finish the backup file".into());
    }
    println!(
        "Backup verified: {} in {listed} entries.",
        human_bytes(sent)
    );
    Ok(format!("{ssh}:{file}"))
}

/// Turn NIRUVAULT on for this computer, after a verified tarball of every
/// root folder is on the server (the first import never overwrites, but a
/// copy of how things were is still worth having).
fn enable(backup: Option<&str>) -> Result<String, String> {
    let mut c = Config::load()?;
    if c.enabled {
        return Ok("NIRUVAULT is already on here.".into());
    }
    let dest = match backup {
        Some(b) => b.to_string(),
        None if !c.backup.is_empty() => c.backup.clone(),
        None => DEFAULT_BACKUP.to_string(),
    };
    let music: Vec<(std::path::PathBuf, String)> = c
        .roots
        .iter()
        .map(|r| r.dir())
        .filter(|d| d.is_dir())
        .filter_map(|d| {
            Some((
                d.parent()?.to_path_buf(),
                d.file_name()?.to_string_lossy().to_string(),
            ))
        })
        .collect();
    if !music.is_empty() {
        let base = music[0].0.clone();
        if music.iter().any(|(b, _)| *b != base) {
            return Err("the folders are not in one parent folder; back them up by hand and use init --enable".into());
        }
        let names: Vec<String> = music.iter().map(|(_, n)| n.clone()).collect();
        archive(&dest, &base, &names, &c.host())
            .map_err(|e| format!("{e}; NIRUVAULT stays off"))?;
    }
    c.enabled = true;
    c.check()?;
    c.save()?;
    Ok(
        "NIRUVAULT is on: the agent imports this computer's projects now (nothing is overwritten)."
            .into(),
    )
}
