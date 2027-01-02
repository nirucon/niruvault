//! `niruvault agent`: the background program. One thread waits on
//! inotify, the socket and the timers (and sleeps with no wake-ups when
//! nothing is pending); a worker thread owns the engine and does the
//! network and disk work; a watch thread holds the server's change feed.

use crate::client::Conn;
use crate::config::{Config, RootKind};
use crate::engine::{Engine, Mode, Transfer, View};
use crate::proto::Head;
use crate::util::{runtime_dir, state_dir, write_atomic};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum Job {
    SyncAll(Mode),
    Sync(BTreeSet<String>, Mode),
    Remote(Vec<Head>),
    RemoteOne(Head),
    Offline(String),
    Request(u64, Value),
    Quit,
}

enum Out {
    Reply(u64, Value),
    View(Box<View>),
    Progress(Option<Transfer>),
    /// Look at these projects again after this many seconds.
    Delay(Vec<String>, u64),
}

/// A pipe that wakes the main loop.
struct Wake {
    r: OwnedFd,
    w: Arc<OwnedFd>,
}

impl Wake {
    fn new() -> io::Result<Wake> {
        let mut fds = [0; 2];
        // SAFETY: valid array of two ints.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh descriptors we own.
        Ok(unsafe {
            Wake {
                r: OwnedFd::from_raw_fd(fds[0]),
                w: Arc::new(OwnedFd::from_raw_fd(fds[1])),
            }
        })
    }
    fn drain(&self) {
        let mut b = [0u8; 256];
        // SAFETY: valid buffer.
        while unsafe { libc::read(self.r.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } > 0 {}
    }
}

fn poke(w: &OwnedFd) {
    // SAFETY: one byte from a valid buffer.
    unsafe { libc::write(w.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
}

struct Client {
    s: UnixStream,
    inbuf: Vec<u8>,
    out: Vec<u8>,
    subscribed: bool,
    closing: bool,
}

/// inotify over the roots: which folder each watch is, and which project
/// an event belongs to.
struct Watches {
    fd: OwnedFd,
    wds: HashMap<i32, (usize, PathBuf)>,
    roots: Vec<(String, PathBuf, RootKind)>,
    parents: HashMap<i32, usize>,
    config_wd: i32,
    /// Per root: the paths not managed (never watched, events ignored).
    keep: Vec<Vec<String>>,
    /// NIRUDAW's reference songs (`userlib::REFS_ID`), inside a folder of
    /// the NIRUDAW library's.
    refs: Option<PathBuf>,
}

const MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

fn add_watch(fd: RawFd, path: &Path, mask: u32) -> i32 {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return -1;
    };
    // SAFETY: valid fd and C string.
    unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) }
}

impl Watches {
    fn new(cfg: &Config) -> io::Result<Watches> {
        // SAFETY: plain syscall.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut w = Watches {
            fd,
            wds: HashMap::new(),
            roots: Vec::new(),
            parents: HashMap::new(),
            config_wd: -1,
            keep: Vec::new(),
            refs: None,
        };
        let samples = if cfg.nirux_samples {
            crate::config::nirux_sample_dirs()
        } else {
            Vec::new()
        };
        let cdir = crate::util::config_dir();
        let _ = fs::create_dir_all(&cdir);
        w.config_wd = add_watch(
            w.fd.as_raw_fd(),
            &cdir,
            libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE,
        );
        if cfg.enabled {
            let mut roots = cfg.roots.clone();
            if cfg.nirudaw_library && cfg.root(crate::userlib::ID).is_none() {
                // The NIRUDAW library: its changes are in NIRUDAW's own
                // folders (the mirror is only written by us).
                let d = crate::userlib::Dirs::here();
                let mut dirs = vec![d.config, d.ui, d.presets, d.smarteq_styles];
                dirs.dedup();
                for dir in dirs {
                    roots.push(crate::config::Root {
                        name: crate::userlib::ID.into(),
                        path: dir.to_string_lossy().to_string(),
                        kind: RootKind::Library,
                        exclude: vec![],
                    });
                }
            }
            // The reference songs are inside NIRUDAW's config folder, which
            // the library's watch already covers: its events there go to
            // the references' own library (see `read`). A watch of its own
            // would replace that folder's watch mask.
            w.refs = cfg.references_root().map(|r| r.dir());
            for (i, r) in roots.iter().enumerate() {
                let dir = r.dir();
                w.roots.push((r.name.clone(), dir.clone(), r.kind));
                w.keep.push(crate::engine::kept_paths(r, &samples));
                if let Some(parent) = dir.parent() {
                    let pw = add_watch(
                        w.fd.as_raw_fd(),
                        parent,
                        libc::IN_CREATE
                            | libc::IN_MOVED_TO
                            | libc::IN_DELETE
                            | libc::IN_MOVED_FROM
                            | libc::IN_ONLYDIR,
                    );
                    if pw >= 0 {
                        w.parents.insert(pw, i);
                    }
                }
                w.add_tree(i, &dir);
            }
        }
        Ok(w)
    }

    fn add_tree(&mut self, root: usize, dir: &Path) {
        let base = &self.roots[root].1;
        let rel = dir
            .strip_prefix(base)
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !rel.as_os_str().is_empty() && (name.starts_with(".niruvault") || name == "_Peaks") {
            return;
        }
        let r = rel.to_string_lossy();
        if self.keep[root].iter().any(|k| crate::ignore::under(&r, k)) {
            return;
        }
        let wd = add_watch(self.fd.as_raw_fd(), dir, MASK | libc::IN_ONLYDIR);
        if wd < 0 {
            return;
        }
        self.wds.insert(wd, (root, rel));
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    self.add_tree(root, &e.path());
                }
            }
        }
    }

    /// Read events; returns the projects touched, whether the config
    /// changed, and whether the queue overflowed.
    fn read(&mut self, rules: &crate::ignore::Rules) -> (BTreeSet<String>, bool, bool) {
        let mut touched = BTreeSet::new();
        let (mut config, mut overflow) = (false, false);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // SAFETY: valid buffer.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            while off + 16 <= n as usize {
                let wd = i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]));
                let mask = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap_or([0; 4]));
                let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap_or([0; 4]))
                    as usize;
                let name =
                    String::from_utf8_lossy(&buf[off + 16..(off + 16 + len).min(n as usize)])
                        .trim_end_matches('\0')
                        .to_string();
                off += 16 + len;
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                    continue;
                }
                if wd == self.config_wd {
                    if name == "config.toml" {
                        config = true;
                    }
                    continue;
                }
                if let Some(&ri) = self.parents.get(&wd) {
                    let rdir = self.roots[ri].1.clone();
                    if rdir.file_name().and_then(|n| n.to_str()) == Some(name.as_str()) {
                        // The root folder itself came or went.
                        if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                            self.add_tree(ri, &rdir);
                        }
                        overflow = true;
                    }
                    continue;
                }
                if mask & libc::IN_IGNORED != 0 {
                    self.wds.remove(&wd);
                    continue;
                }
                let Some((ri, rel)) = self.wds.get(&wd).cloned() else {
                    continue;
                };
                let (rname, rdir, kind) = self.roots[ri].clone();
                let is_dir = mask & libc::IN_ISDIR != 0;
                if name.starts_with(".niruvault") {
                    continue;
                }
                let relname = if rel.as_os_str().is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", rel.to_string_lossy())
                };
                if !name.is_empty() && rules.ignored(&name, is_dir) {
                    continue;
                }
                if self.keep[ri]
                    .iter()
                    .any(|k| crate::ignore::under(&relname, k))
                {
                    continue;
                }
                if is_dir && mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                    self.add_tree(ri, &rdir.join(&relname));
                }
                let id = if kind == RootKind::Library {
                    if rname == crate::userlib::ID
                        && self
                            .refs
                            .as_ref()
                            .is_some_and(|d| rdir.join(&relname).starts_with(d))
                    {
                        crate::userlib::REFS_ID.to_string()
                    } else {
                        rname.clone()
                    }
                } else {
                    let first = relname.split('/').next().unwrap_or("").to_string();
                    if first.is_empty() || first.starts_with('.') {
                        continue;
                    }
                    format!("{rname}/{first}")
                };
                touched.insert(id);
            }
        }
        (touched, config, overflow)
    }
}

/// Take the one-agent lock; with `replace`, end the running agent first.
fn single_instance(replace: bool) -> io::Result<File> {
    let dir = runtime_dir();
    fs::create_dir_all(&dir)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let path = dir.join("agent.pid");
    for attempt in 0..60 {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        // SAFETY: valid fd.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            f.set_len(0)?;
            write!(f, "{}", std::process::id())?;
            return Ok(f);
        }
        if !replace {
            return Err(io::Error::other(
                "an agent runs already (use --replace to restart it)",
            ));
        }
        if attempt == 0 {
            let mut s = String::new();
            f.read_to_string(&mut s)?;
            if let Ok(pid) = s.trim().parse::<i32>() {
                // SAFETY: plain signal to the old agent of this user.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("the old agent did not stop"))
}

static mut TERM_W: i32 = -1;

extern "C" fn on_term(_: libc::c_int) {
    // SAFETY: async-signal-safe write to a pipe.
    unsafe {
        if TERM_W >= 0 {
            libc::write(TERM_W, [2u8].as_ptr().cast(), 1);
        }
    }
}

pub fn run(replace: bool) -> io::Result<()> {
    let _instance = single_instance(replace)?;
    crate::util::be_nice();
    let cfg = Config::load().map_err(io::Error::other)?;
    fs::create_dir_all(state_dir())?;
    // The state lock keeps a direct command line from working beside us.
    let state_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir().join("lock"))?;
    // SAFETY: valid fd.
    unsafe { libc::flock(state_lock.as_raw_fd(), libc::LOCK_EX) };

    let wake = Wake::new()?;
    // SAFETY: storing a descriptor for the signal handler; handlers set once.
    unsafe {
        TERM_W = wake.w.as_raw_fd();
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_term as *const () as libc::sighandler_t);
    }
    let sock = crate::ipc::socket_path();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    let (job_tx, job_rx) = channel::<Job>();
    let (out_tx, out_rx) = channel::<Out>();
    let rules = crate::ignore::Rules::new(cfg.sync_rpp_bak);
    let mut watches = Watches::new(&cfg)?;
    crate::log::line(&format!(
        "agent {} started ({})",
        env!("CARGO_PKG_VERSION"),
        if cfg.enabled { "on" } else { "off" }
    ));

    // Worker.
    let wk_w = wake.w.clone();
    let wk_out = out_tx.clone();
    let wk_cfg = cfg.clone();
    let worker = std::thread::Builder::new()
        .name("niruvault-worker".into())
        .spawn(move || worker(wk_cfg, job_rx, wk_out, wk_w))?;

    // Watch feed.
    let (poke_tx, poke_rx) = channel::<()>();
    if cfg.enabled {
        if let Some(server) = cfg.server().cloned() {
            let tx = job_tx.clone();
            let w = wake.w.clone();
            let host = cfg.host();
            std::thread::Builder::new()
                .name("niruvault-watch".into())
                .spawn(move || watch_feed(server, host, tx, poke_rx, w))?;
        }
    }
    let _ = job_tx.send(Job::SyncAll(Mode::Both));

    let quiet = Duration::from_secs(cfg.quiet_seconds.max(1));
    let mut deadlines: HashMap<String, Instant> = HashMap::new();
    let mut clients: HashMap<u64, Client> = HashMap::new();
    let mut next_id = 1u64;
    let mut view: View = View {
        summary: if cfg.enabled {
            "ok".into()
        } else {
            "off".into()
        },
        enabled: cfg.enabled,
        ..View::default()
    };
    let mut quit = false;
    let mut restart_after = false;
    while !quit {
        let timeout = deadlines
            .values()
            .min()
            .map(|d| {
                d.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32
            })
            .unwrap_or(-1);
        let mut fds = vec![
            libc::pollfd {
                fd: wake.r.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watches.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ids: Vec<u64> = clients.keys().copied().collect();
        for id in &ids {
            let c = &clients[id];
            let mut ev = libc::POLLIN;
            if !c.out.is_empty() {
                ev |= libc::POLLOUT;
            }
            fds.push(libc::pollfd {
                fd: c.s.as_raw_fd(),
                events: ev,
                revents: 0,
            });
        }
        // SAFETY: valid array.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        // Timers.
        let now_i = Instant::now();
        let due: BTreeSet<String> = deadlines
            .iter()
            .filter(|(_, d)| **d <= now_i)
            .map(|(k, _)| k.clone())
            .collect();
        if !due.is_empty() {
            for k in &due {
                deadlines.remove(k);
            }
            let _ = job_tx.send(Job::Sync(due, Mode::Both));
        }
        // Wake pipe: worker output or a signal.
        if fds[0].revents != 0 {
            let mut b = [0u8; 64];
            // SAFETY: valid buffer.
            let got = unsafe { libc::read(wake.r.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
            if got > 0 && b[..got as usize].contains(&2) {
                quit = true;
            }
            wake.drain();
            while let Ok(o) = out_rx.try_recv() {
                match o {
                    Out::Reply(cid, v) => {
                        if let Some(c) = clients.get_mut(&cid) {
                            queue(c, &v);
                        }
                    }
                    Out::View(v) => {
                        view = *v;
                        publish(&view, &mut clients);
                    }
                    Out::Progress(t) => {
                        view.transfer = t;
                        if view.transfer.is_some() && view.summary == "ok" {
                            view.summary = "syncing".into();
                        }
                        publish(&view, &mut clients);
                    }
                    Out::Delay(ids, secs) => {
                        let at = Instant::now() + Duration::from_secs(secs.max(1));
                        for id in ids {
                            deadlines
                                .entry(id)
                                .and_modify(|d| *d = (*d).max(at))
                                .or_insert(at);
                        }
                    }
                }
            }
        }
        // File changes.
        if fds[1].revents != 0 {
            let (touched, config, overflow) = watches.read(&rules);
            for id in touched {
                deadlines.insert(id, Instant::now() + quiet);
            }
            if overflow {
                let _ = job_tx.send(Job::SyncAll(Mode::Both));
            }
            if config {
                match Config::load() {
                    Ok(c) if c != cfg => {
                        crate::log::line("config changed: starting again");
                        quit = true;
                        restart_after = true;
                    }
                    Ok(_) => {}
                    Err(e) => crate::log::line(&format!("config: {e}")),
                }
            }
        }
        // New clients.
        if fds[2].revents != 0 {
            while let Ok((s, _)) = listener.accept() {
                let _ = s.set_nonblocking(true);
                clients.insert(
                    next_id,
                    Client {
                        s,
                        inbuf: Vec::new(),
                        out: Vec::new(),
                        subscribed: false,
                        closing: false,
                    },
                );
                next_id += 1;
            }
        }
        // Client traffic.
        for (i, id) in ids.iter().enumerate() {
            let re = fds[3 + i].revents;
            if re == 0 {
                continue;
            }
            let mut drop_it = false;
            if let Some(c) = clients.get_mut(id) {
                if re & libc::POLLOUT != 0 {
                    flush(c);
                }
                if re & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    let mut b = [0u8; 8192];
                    loop {
                        match c.s.read(&mut b) {
                            Ok(0) => {
                                drop_it = true;
                                break;
                            }
                            Ok(n) => c.inbuf.extend_from_slice(&b[..n]),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                drop_it = true;
                                break;
                            }
                        }
                    }
                }
            }
            // Requests.
            while let Some(c) = clients.get_mut(id) {
                let Some(pos) = c.inbuf.iter().position(|b| *b == b'\n') else {
                    break;
                };
                let line: Vec<u8> = c.inbuf.drain(..=pos).collect();
                let req: Value = match serde_json::from_slice(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        queue(
                            c,
                            &json!({"ok": false, "error": format!("bad request: {e}")}),
                        );
                        continue;
                    }
                };
                let cmd = req
                    .get("cmd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match cmd.as_str() {
                    "ping" => queue(c, &json!({"ok": true, "agent": env!("CARGO_PKG_VERSION")})),
                    "status" => queue(c, &json!({"ok": true, "state": view})),
                    "subscribe" => {
                        c.subscribed = true;
                        queue(c, &json!({"ok": true, "state": view}));
                    }
                    "saved" => {
                        // Push soon (the DAW is done writing), renew the lock.
                        let _ = job_tx.send(Job::Request(*id, req.clone()));
                    }
                    "sync" if req.get("background").and_then(Value::as_bool) == Some(true) => {
                        let _ = poke_tx.send(());
                        let mode = mode_of(&req);
                        match req.get("project").and_then(Value::as_str) {
                            Some(p) => {
                                let _ = job_tx
                                    .send(Job::Sync([p.to_string()].into_iter().collect(), mode));
                            }
                            None => {
                                let _ = job_tx.send(Job::SyncAll(mode));
                            }
                        }
                        queue(c, &json!({"ok": true}));
                    }
                    "stop" => {
                        queue(c, &json!({"ok": true}));
                        quit = true;
                    }
                    "" => queue(c, &json!({"ok": false, "error": "no cmd"})),
                    _ => {
                        if cmd == "sync" || cmd == "resume" {
                            let _ = poke_tx.send(());
                        }
                        let _ = job_tx.send(Job::Request(*id, req.clone()));
                    }
                }
            }
            if let Some(c) = clients.get_mut(id) {
                flush(c);
                if drop_it || (c.closing && c.out.is_empty()) {
                    clients.remove(id);
                }
            }
        }
    }
    let _ = job_tx.send(Job::Quit);
    let _ = worker.join();
    let _ = fs::remove_file(&sock);
    crate::log::line("agent stopped");
    if restart_after {
        restart();
    }
    Ok(())
}

fn restart() {
    use std::os::unix::process::CommandExt;
    if let Ok(exe) = std::env::current_exe() {
        let err = std::process::Command::new(exe).arg("agent").exec();
        crate::log::line(&format!("restart failed: {err}"));
    }
}

fn mode_of(req: &Value) -> Mode {
    match req.get("mode").and_then(Value::as_str) {
        Some("pull") => Mode::PullOnly,
        Some("push") => Mode::PushOnly,
        _ => Mode::Both,
    }
}

fn queue(c: &mut Client, v: &Value) {
    if let Ok(mut b) = serde_json::to_vec(v) {
        b.push(b'\n');
        // A client that does not read is cut off rather than growing.
        if c.out.len() > 8 << 20 {
            c.closing = true;
            return;
        }
        c.out.extend_from_slice(&b);
    }
}

fn flush(c: &mut Client) {
    while !c.out.is_empty() {
        match c.s.write(&c.out) {
            Ok(0) => break,
            Ok(n) => {
                c.out.drain(..n);
            }
            Err(_) => break,
        }
    }
}

fn publish(view: &View, clients: &mut HashMap<u64, Client>) {
    let line = json!({"event": "state", "state": view});
    for c in clients.values_mut() {
        if c.subscribed {
            queue(c, &line);
            flush(c);
        }
    }
    // The bar's file: replaced in one step, read through inotify.
    if let Ok(b) = serde_json::to_vec(view) {
        let _ = write_atomic(&crate::ipc::bar_path(), &b);
    }
}

fn watch_feed(
    server: crate::config::Server,
    host: String,
    tx: Sender<Job>,
    pokes: Receiver<()>,
    w: Arc<OwnedFd>,
) {
    let mut backoff = 30u64;
    loop {
        match Conn::connect(&server, &host) {
            Ok(mut c) => match c.watch() {
                Ok(heads) => {
                    backoff = 30;
                    if tx.send(Job::Remote(heads)).is_err() {
                        return;
                    }
                    poke(&w);
                    loop {
                        match c.next_event() {
                            Ok(h) => {
                                if tx.send(Job::RemoteOne(h)).is_err() {
                                    return;
                                }
                                poke(&w);
                            }
                            Err(e) => {
                                let _ = tx.send(Job::Offline(c.why(&e)));
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Job::Offline(c.why(&e)));
                }
            },
            Err(e) => {
                if tx.send(Job::Offline(e.to_string())).is_err() {
                    return;
                }
            }
        }
        // Wait, but come back at once when asked (sync now, resume).
        while pokes.try_recv().is_ok() {}
        match pokes.recv_timeout(Duration::from_secs(backoff)) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        backoff = (backoff * 2).min(600);
    }
}

fn worker(cfg: Config, rx: Receiver<Job>, out: Sender<Out>, w: Arc<OwnedFd>) {
    let mut e = Engine::new(cfg.clone());
    {
        let out = out.clone();
        let w = w.clone();
        let tr = e.transfer.clone();
        e.notify = Arc::new(move || {
            let t = tr.lock().ok().and_then(|g| g.clone());
            let _ = out.send(Out::Progress(t));
            poke(&w);
        });
    }
    let send = |o: Out| {
        let _ = out.send(o);
        poke(&w);
    };
    let mut last_view = String::new();
    let mut publish_view = |e: &mut Engine| {
        let v = e.view();
        let s = serde_json::to_string(&v).unwrap_or_default();
        if s != last_view {
            last_view = s;
            send(Out::View(Box::new(v)));
        }
    };
    publish_view(&mut e);
    loop {
        let job = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(j) => j,
            Err(RecvTimeoutError::Timeout) => {
                // Idle for a minute: let the work connection go.
                e.drop_conn();
                match rx.recv() {
                    Ok(j) => j,
                    Err(_) => return,
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Gather what queued up meanwhile, so a burst is one pass.
        let mut jobs = vec![job];
        while let Ok(j) = rx.try_recv() {
            jobs.push(j);
        }
        let mut all: Option<Mode> = None;
        let mut some: BTreeSet<String> = BTreeSet::new();
        let mut smode: Option<Mode> = None;
        for job in jobs {
            match job {
                Job::Quit => {
                    let _ = e.state.save();
                    return;
                }
                Job::SyncAll(m) => all = Some(if all.is_some() { Mode::Both } else { m }),
                Job::Sync(ids, m) => {
                    smode = Some(match smode {
                        Some(o) if o != m => Mode::Both,
                        _ => m,
                    });
                    some.extend(ids);
                }
                Job::Remote(heads) => {
                    let before = e.heads.clone();
                    e.set_heads(heads);
                    if !e.heads_known || before.is_empty() {
                        all = Some(Mode::Both);
                    } else {
                        some.extend(changed_projects(&e, &before));
                        // Anything waiting for the server goes now.
                        some.extend(
                            e.state
                                .projects
                                .iter()
                                .filter(|(_, p)| p.pending)
                                .map(|(k, _)| k.clone()),
                        );
                    }
                }
                Job::RemoteOne(h) => {
                    let id = h.project.clone();
                    let base = e.state.projects.get(&id).and_then(|p| p.base);
                    let moved = e
                        .heads
                        .get(&id)
                        .map(|o| o.head != h.head || o.trashed != h.trashed)
                        .unwrap_or(true);
                    e.set_head(h.clone());
                    if moved && (h.head != base || h.trashed) {
                        some.insert(id);
                    }
                }
                Job::Offline(why) => {
                    e.online = false;
                    e.server_note = why;
                    e.drop_conn();
                }
                Job::Request(cid, req) => {
                    let reply = handle(&mut e, &req, &send);
                    send(Out::Reply(cid, reply));
                    publish_view(&mut e);
                }
            }
        }
        if !e.cfg.enabled {
            publish_view(&mut e);
            continue;
        }
        if let Some(m) = all {
            e.sync_all(m);
        } else if !some.is_empty() && !e.state.paused {
            if !e.heads_known {
                let _ = e.refresh_heads();
            }
            let m = smode.unwrap_or(Mode::Both);
            for id in &some {
                let _ = e.sync_one(id, m);
            }
        }
        // Projects still being written are looked at again later.
        let busy: Vec<String> = e
            .state
            .projects
            .iter()
            .filter(|(_, p)| p.pending && p.status == "local-changes")
            .map(|(k, _)| k.clone())
            .collect();
        if !busy.is_empty() && e.online {
            send(Out::Delay(busy, e.cfg.quiet_seconds.max(5)));
        }
        // Library changes that wait for NIRUDAW to close: look again soon
        // (only while something waits; idle, nothing wakes).
        if e.userlib_view()
            .is_some_and(|l| l.on && l.waiting > 0 && !e.state.paused)
        {
            send(Out::Delay(
                vec![crate::userlib::ID.to_string()],
                LIBRARY_RETRY,
            ));
        }
        publish_view(&mut e);
    }
}

/// Seconds between looks while library changes wait for NIRUDAW to close.
const LIBRARY_RETRY: u64 = 15;

fn changed_projects(e: &Engine, before: &HashMap<String, Head>) -> Vec<String> {
    e.heads
        .iter()
        .filter(|(k, h)| {
            before
                .get(*k)
                .map(|b| b.head != h.head || b.trashed != h.trashed)
                .unwrap_or(true)
        })
        .filter(|(k, h)| e.state.projects.get(*k).and_then(|p| p.base) != h.head || h.trashed)
        .map(|(k, _)| k.clone())
        .collect()
}

fn s(req: &Value, k: &str) -> String {
    req.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn ok(v: Value) -> Value {
    let mut v = v;
    if let Some(o) = v.as_object_mut() {
        o.insert("ok".into(), Value::Bool(true));
    }
    v
}

fn fail(e: impl ToString) -> Value {
    json!({"ok": false, "error": e.to_string()})
}

/// The requests that need the engine.
fn handle(e: &mut Engine, req: &Value, send: &dyn Fn(Out)) -> Value {
    let cmd = s(req, "cmd");
    let project = s(req, "project");
    match cmd.as_str() {
        "sync" => {
            if !e.cfg.enabled {
                return fail("NIRUVAULT is off on this computer (niruvault init)");
            }
            let mode = mode_of(req);
            let n = if project.is_empty() {
                e.sync_all(mode)
            } else {
                if e.refresh_heads().is_err() {
                    return fail(format!("the server is not reachable: {}", e.server_note));
                }
                usize::from(e.sync_one(&project, mode).is_err())
            };
            ok(json!({"attention": n, "online": e.online}))
        }
        "pause" => {
            e.state.paused = true;
            let _ = e.state.save();
            ok(json!({}))
        }
        "resume" => {
            e.state.paused = false;
            let _ = e.state.save();
            e.sync_all(Mode::Both);
            ok(json!({}))
        }
        "open" => {
            let a = e.open(Path::new(&s(req, "path")), &s(req, "app"));
            ok(serde_json::to_value(a).unwrap_or(Value::Null))
        }
        "saved" => {
            if let Some(p) = e.project_of(Path::new(&s(req, "path"))) {
                e.renew(&p.id);
                send(Out::Delay(vec![p.id.clone()], 3));
                return ok(json!({"project": p.id}));
            }
            ok(json!({"project": null}))
        }
        "close" => {
            let path = s(req, "path");
            let _ = e.close(Path::new(&path));
            if let Some(p) = e.project_of(Path::new(&path)) {
                // A newer version that waited for the close comes now.
                let _ = e.sync_one(&p.id, Mode::Both);
            }
            ok(json!({}))
        }
        "log" => match e.log(&project) {
            Ok(l) => ok(json!({"versions": l})),
            Err(x) => fail(x),
        },
        "diff" => {
            let b = req.get("b").and_then(Value::as_str);
            match e.diff(&project, &s(req, "a"), b) {
                Ok(d) => ok(json!({"added": d.added, "removed": d.removed, "changed": d.changed})),
                Err(x) => fail(x),
            }
        }
        "restore" => {
            let only = req.get("path").and_then(Value::as_str);
            match e.restore_path(&project, &s(req, "version"), only) {
                Ok(m) => ok(json!({"message": m})),
                Err(x) => fail(x),
            }
        }
        "library-apply" => {
            let pid = req.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            let (done, waiting) = e.userlib_apply(pid);
            ok(json!({"done": done, "waiting": waiting}))
        }
        "resolve" => match e.resolve(&project, &s(req, "choice")) {
            Ok(m) => ok(json!({"message": m})),
            Err(x) => fail(x),
        },
        "confirm" => {
            let root = s(req, "root");
            e.state.held_roots.remove(&root);
            // Trash what vanished, once, without the guard.
            let ids: Vec<String> = e
                .state
                .projects
                .keys()
                .filter(|k| k.starts_with(&format!("{root}/")))
                .cloned()
                .collect();
            for id in ids {
                let _ = e.sync_one(&id, Mode::Both);
            }
            ok(json!({}))
        }
        "du" => match e.conn().and_then(|c| c.du()) {
            Ok(d) => ok(json!({"du": d})),
            Err(x) => {
                e.drop_conn();
                fail(x)
            }
        },
        "prune" => {
            let dry = req.get("dry").and_then(Value::as_bool).unwrap_or(false);
            match e.conn().and_then(|c| {
                let p = c.prune(dry)?;
                let g = c.gc(dry)?;
                Ok((p, g))
            }) {
                Ok(((pv, kept), (objs, bytes))) => {
                    ok(json!({"pruned": pv, "kept": kept, "objects": objs, "bytes": bytes}))
                }
                Err(x) => {
                    e.drop_conn();
                    fail(x)
                }
            }
        }
        _ => fail(format!("unknown command {cmd}")),
    }
}
