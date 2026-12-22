//! The NIRUVAULT window (NIRUKIT): every project and library with its
//! state, live from the agent; history, compare, restore and conflict
//! choices for the selected one; the server's size; messages; settings.
//!
//! Nothing runs while nothing changes: the agent's feed is a descriptor
//! the event loop sleeps on, and requests that take time run on a thread
//! that wakes the loop when they are done.

use crate::engine::{View, ViewProject};
use crate::proto::{DuInfo, LogEntry};
use crate::util::{ago, human_bytes, local_time};
use nirukit::canvas::{Canvas, Rect};
use nirukit::shell::{self, Frame, KeyEv, Mouse, Redraw};
use nirukit::text::{Size, Text};
use nirukit::theme::{blend, Palette, Theme};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const CLAIM: &str = "_NIRUVAULT_RUNNING";
const NOTE_FOR: Duration = Duration::from_secs(5);

const ESC: u32 = 0xff1b;
const TAB: u32 = 0xff09;
const LTAB: u32 = 0xfe20;
const RET: u32 = 0xff0d;
const KP_RET: u32 = 0xff8d;
const BS: u32 = 0xff08;
const UP: u32 = 0xff52;
const DOWN: u32 = 0xff54;
const LEFT: u32 = 0xff51;
const RIGHT: u32 = 0xff53;
const PGUP: u32 = 0xff55;
const PGDN: u32 = 0xff56;
const HOME: u32 = 0xff50;
const END: u32 = 0xff57;
const F1: u32 = 0xffbe;
const F5: u32 = 0xffc2;

/// Results of work done off the event loop.
enum Msg {
    Log(String, Result<Vec<LogEntry>, String>),
    Diff(u64, Result<Changes, String>),
    Du(Result<DuInfo, String>),
    Done(Result<String, String>),
    Note(String, bool),
}

#[derive(Clone, Debug, Default)]
struct Changes {
    added: Vec<(String, u64)>,
    removed: Vec<(String, u64)>,
    changed: Vec<(String, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Projects,
    Server,
    Messages,
    Settings,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Projects, Tab::Server, Tab::Messages, Tab::Settings];
    fn label(self) -> &'static str {
        match self {
            Tab::Projects => "Projects",
            Tab::Server => "Server",
            Tab::Messages => "Messages",
            Tab::Settings => "Settings",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    List,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lower {
    History,
    Compare,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Hit {
    Tab(Tab),
    SyncAll,
    Pause,
    Row(String),
    Version(usize),
    SyncProject,
    History,
    Compare,
    Restore,
    Resolve(u8),
    Yes,
    No,
    StartAgent,
    OpenConfig,
    DuRefresh,
    Keys,
    ClearFilter,
    Nothing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Job {
    Restore {
        project: String,
        version: String,
        label: String,
    },
    Resolve {
        project: String,
        choice: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum Modal {
    None,
    Confirm {
        title: String,
        body: String,
        yes: String,
        job: Job,
    },
    Working {
        title: String,
        result: Option<Result<String, String>>,
    },
    Keys,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Agent {
    Running,
    /// No agent answers; retry until the instant (after a start or a loss).
    Missing(Option<Instant>),
}

#[derive(Default)]
struct LogState {
    loading: bool,
    entries: Vec<LogEntry>,
    error: Option<String>,
}

struct DiffState {
    serial: u64,
    project: String,
    title: String,
    data: Option<Result<Changes, String>>,
}

pub struct App {
    view: Option<View>,
    feed: Option<crate::ipc::Feed>,
    agent: Agent,
    tab: Tab,
    pane: Pane,
    lower: Lower,
    selected: Option<String>,
    list_scroll: i32,
    list_view_h: i32,
    row_h: i32,
    logs: HashMap<String, LogState>,
    version_sel: usize,
    hist_scroll: i32,
    hist_view_h: i32,
    hist_row_h: i32,
    diff: Option<DiffState>,
    diff_serial: u64,
    du: Option<Result<DuInfo, String>>,
    du_loading: bool,
    filter: String,
    filtering: bool,
    modal: Modal,
    note: Option<(String, bool, Instant)>,
    hits: Vec<(Rect, Hit)>,
    hover: Option<Hit>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    w: i32,
    h: i32,
    pal: Palette,
    base_px: f32,
    sans: Option<Text>,
    quit: bool,
    /// When to look for the agent again (while it is starting).
    retry_at: Instant,
    /// A project asked for (`--project ID`), chosen once the view has it.
    wanted: Option<String>,
    title: String,
}

/// Run a request on a thread; `done` turns the answer into a message.
fn spawn_request(
    tx: &Sender<Msg>,
    req: Value,
    wait: Duration,
    done: impl FnOnce(Result<Value, String>) -> Msg + Send + 'static,
) {
    let tx = tx.clone();
    let waker = shell::waker();
    std::thread::spawn(move || {
        let r = crate::ipc::request(&req, wait).map_err(|e| e.to_string());
        let _ = tx.send(done(r));
        waker.wake();
    });
}

fn pairs(v: &Value) -> Vec<(String, u64)> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| {
                    (
                        x[0].as_str().unwrap_or("").to_string(),
                        x[1].as_u64().unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

impl App {
    fn new() -> App {
        let (tx, rx) = channel();
        let mut a = App {
            view: None,
            feed: None,
            agent: Agent::Missing(None),
            tab: Tab::Projects,
            pane: Pane::List,
            lower: Lower::History,
            selected: None,
            list_scroll: 0,
            list_view_h: 400,
            row_h: 46,
            logs: HashMap::new(),
            version_sel: 0,
            hist_scroll: 0,
            hist_view_h: 200,
            hist_row_h: 26,
            diff: None,
            diff_serial: 0,
            du: None,
            du_loading: false,
            filter: String::new(),
            filtering: false,
            modal: Modal::None,
            note: None,
            hits: Vec::new(),
            hover: None,
            tx,
            rx,
            w: 1100,
            h: 720,
            pal: nirukit::theme::load(None).palette,
            base_px: 14.0,
            sans: nirukit::look::sans().ok(),
            quit: false,
            retry_at: Instant::now(),
            wanted: None,
            title: "NIRUVAULT".into(),
        };
        a.connect();
        a
    }

    fn connect(&mut self) -> bool {
        match crate::ipc::Feed::open() {
            Ok((feed, view)) => {
                self.feed = Some(feed);
                self.agent = Agent::Running;
                self.set_view(view);
                true
            }
            Err(_) => {
                self.feed = None;
                false
            }
        }
    }

    fn set_view(&mut self, v: View) {
        let first = self.view.is_none();
        self.view = Some(v);
        let rows = self.rows();
        let valid = self
            .selected
            .as_ref()
            .map(|s| rows.iter().any(|r| r.as_deref() == Some(s.as_str())))
            .unwrap_or(false);
        if !valid {
            self.selected = rows.iter().flatten().next().cloned();
            if !first {
                self.version_sel = 0;
            }
        }
        if first {
            self.load_log();
        }
        self.apply_wanted();
        self.title = match &self.view {
            Some(v) if v.summary == "attention" => "NIRUVAULT (needs you)".into(),
            Some(v) if v.summary == "syncing" => "NIRUVAULT (syncing)".into(),
            _ => "NIRUVAULT".into(),
        };
    }

    /// Show the project `id` (from the bar or `--project`), now or as soon
    /// as the agent's view has it.
    fn want(&mut self, id: &str) {
        self.wanted = Some(id.to_string());
        self.apply_wanted();
    }

    fn apply_wanted(&mut self) {
        let Some(id) = self.wanted.clone() else {
            return;
        };
        if self.project(&id).is_none() {
            return;
        }
        self.wanted = None;
        self.tab = Tab::Projects;
        self.modal = Modal::None;
        self.filter.clear();
        self.filtering = false;
        if self.selected.as_deref() != Some(id.as_str()) {
            self.selected = Some(id);
            self.select_changed();
        }
        self.pane = Pane::Detail;
        self.keep_row_visible();
    }

    fn project(&self, id: &str) -> Option<&ViewProject> {
        self.view.as_ref()?.projects.iter().find(|p| p.id == id)
    }

    fn current(&self) -> Option<&ViewProject> {
        self.project(self.selected.as_deref()?)
    }

    /// The groups of the list (label, project ids), filtered.
    fn groups(&self) -> Vec<(String, Vec<String>)> {
        let Some(v) = &self.view else {
            return Vec::new();
        };
        let f = self.filter.to_lowercase();
        let shown: Vec<&ViewProject> = v
            .projects
            .iter()
            .filter(|p| f.is_empty() || p.id.to_lowercase().contains(&f) || p.status.contains(&f))
            .collect();
        let mut roots: Vec<String> = vec!["reaper".into(), "nirudaw".into()];
        for p in &shown {
            if p.kind != "library" && !roots.contains(&p.root) {
                roots.push(p.root.clone());
            }
        }
        let mut out = Vec::new();
        for r in roots {
            let ids: Vec<String> = shown
                .iter()
                .filter(|p| p.kind != "library" && p.root == r)
                .map(|p| p.id.clone())
                .collect();
            if !ids.is_empty() {
                out.push((r.to_uppercase(), ids));
            }
        }
        let libs: Vec<String> = shown
            .iter()
            .filter(|p| p.kind == "library")
            .map(|p| p.id.clone())
            .collect();
        if !libs.is_empty() {
            out.push(("LIBRARIES".into(), libs));
        }
        out
    }

    /// The list: group headers (None) and project ids.
    fn rows(&self) -> Vec<Option<String>> {
        let mut out = Vec::new();
        for (_, ids) in self.groups() {
            out.push(None);
            out.extend(ids.into_iter().map(Some));
        }
        out
    }

    fn group_labels(&self) -> Vec<String> {
        self.groups().into_iter().map(|g| g.0).collect()
    }

    fn ids(&self) -> Vec<String> {
        self.rows().into_iter().flatten().collect()
    }

    fn move_sel(&mut self, d: i32) {
        let ids = self.ids();
        if ids.is_empty() {
            return;
        }
        let i = self
            .selected
            .as_ref()
            .and_then(|s| ids.iter().position(|x| x == s))
            .unwrap_or(0) as i32;
        let n = (i + d).clamp(0, ids.len() as i32 - 1) as usize;
        if Some(&ids[n]) != self.selected.as_ref() {
            self.selected = Some(ids[n].clone());
            self.select_changed();
        }
        self.keep_row_visible();
    }

    fn select_changed(&mut self) {
        self.version_sel = 0;
        self.hist_scroll = 0;
        self.lower = Lower::History;
        self.load_log();
    }

    fn keep_row_visible(&mut self) {
        let Some(sel) = self.selected.clone() else {
            return;
        };
        let rows = self.rows();
        let mut y = 0;
        for r in &rows {
            let h = if r.is_none() {
                self.row_h * 2 / 3
            } else {
                self.row_h
            };
            if r.as_deref() == Some(sel.as_str()) {
                if y < self.list_scroll {
                    self.list_scroll = (y - self.row_h * 2 / 3).max(0);
                } else if y + h > self.list_scroll + self.list_view_h {
                    self.list_scroll = y + h - self.list_view_h;
                }
                return;
            }
            y += h;
        }
    }

    fn load_log(&mut self) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if self.agent != Agent::Running {
            return;
        }
        let st = self.logs.entry(id.clone()).or_default();
        if st.loading {
            return;
        }
        st.loading = true;
        let pid = id.clone();
        spawn_request(
            &self.tx,
            json!({"cmd": "log", "project": id}),
            Duration::from_secs(60),
            move |r| {
                Msg::Log(
                    pid,
                    r.and_then(|v| {
                        serde_json::from_value::<Vec<LogEntry>>(v["versions"].clone())
                            .map_err(|e| e.to_string())
                    }),
                )
            },
        );
    }

    /// The versions of the selected project, newest first.
    fn versions(&self) -> Vec<LogEntry> {
        let Some(id) = &self.selected else {
            return Vec::new();
        };
        self.logs
            .get(id)
            .map(|l| {
                l.entries
                    .iter()
                    .rev()
                    .filter(|e| e.v.is_some())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn compare(&mut self, older: bool) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let vs = self.versions();
        let Some(sel) = vs.get(self.version_sel) else {
            self.say(
                "Open the history first and choose a version (h, then arrows).",
                true,
            );
            return;
        };
        let a = sel.v.map(|v| v.short()).unwrap_or_default();
        let (req, title) = if older {
            let Some(prev) = vs.get(self.version_sel + 1) else {
                self.say("This is the oldest version.", true);
                return;
            };
            let p = prev.v.map(|v| v.short()).unwrap_or_default();
            (
                json!({"cmd": "diff", "project": id, "a": p, "b": a}),
                format!(
                    "From {p} ({}) to {a} ({})",
                    local_time(prev.time),
                    local_time(sel.time)
                ),
            )
        } else {
            (
                json!({"cmd": "diff", "project": id, "a": a}),
                format!(
                    "From {a} ({}, {}) to this computer",
                    local_time(sel.time),
                    sel.host
                ),
            )
        };
        self.diff_serial += 1;
        let serial = self.diff_serial;
        self.diff = Some(DiffState {
            serial,
            project: id,
            title,
            data: None,
        });
        self.lower = Lower::Compare;
        self.hist_scroll = 0;
        spawn_request(&self.tx, req, Duration::from_secs(600), move |r| {
            Msg::Diff(
                serial,
                r.map(|v| Changes {
                    added: pairs(&v["added"]),
                    removed: pairs(&v["removed"]),
                    changed: pairs(&v["changed"]),
                }),
            )
        });
    }

    fn ask_restore(&mut self) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let vs = self.versions();
        let Some(sel) = vs.get(self.version_sel) else {
            self.say("Open the history and choose the version to restore.", true);
            return;
        };
        let short = sel.v.map(|v| v.short()).unwrap_or_default();
        let label = format!("{} from {}", local_time(sel.time), sel.host);
        let body = format!(
            "Version {short} ({label}) becomes the newest version of {id}, on every computer. Nothing is lost: today's version stays in the history and can be restored the same way."
        );
        self.modal = Modal::Confirm {
            title: "Restore this version?".into(),
            body,
            yes: "Restore".into(),
            job: Job::Restore {
                project: id,
                version: short,
                label,
            },
        };
    }

    fn ask_resolve(&mut self, n: u8) {
        let Some(p) = self.current().cloned() else {
            return;
        };
        if p.status != "conflict" {
            self.say("There is no conflict to resolve here.", true);
            return;
        }
        let other = other_host(&p);
        let (choice, title, body) = match n {
            1 => (
                "mine",
                "Keep this computer's version?",
                format!("This computer's {} becomes the newest version everywhere. The version from {other} stays in the history.", p.name),
            ),
            2 => (
                "theirs",
                format!("Take the version from {other}?").leak() as &str,
                format!("The folder here is replaced by the vault's newest version (from {other}). This computer's version stays in the history."),
            ),
            _ => (
                "both",
                "Keep both?",
                format!("The version from {other} is placed beside it as \"{} ({other} date)\", and this computer's version becomes the newest.", p.name),
            ),
        };
        self.modal = Modal::Confirm {
            title: title.to_string(),
            body,
            yes: match choice {
                "mine" => "Keep mine",
                "theirs" => "Take theirs",
                _ => "Keep both",
            }
            .into(),
            job: Job::Resolve {
                project: p.id.clone(),
                choice: choice.into(),
            },
        };
    }

    fn run_job(&mut self, job: Job) {
        let (req, title) = match &job {
            Job::Restore {
                project,
                version,
                label,
            } => (
                json!({"cmd": "restore", "project": project, "version": version}),
                format!("Restoring {label}"),
            ),
            Job::Resolve { project, choice } => (
                json!({"cmd": "resolve", "project": project, "choice": choice}),
                format!("Resolving {project}"),
            ),
        };
        self.modal = Modal::Working {
            title,
            result: None,
        };
        spawn_request(&self.tx, req, Duration::from_secs(24 * 3600), |r| {
            Msg::Done(r.map(|v| v["message"].as_str().unwrap_or("Done.").to_string()))
        });
    }

    fn sync(&mut self, project: Option<String>) {
        let mut req = json!({"cmd": "sync", "background": true});
        if let Some(p) = &project {
            req["project"] = json!(p);
        }
        spawn_request(&self.tx, req, Duration::from_secs(10), move |r| match r {
            Ok(_) => Msg::Note(
                match project {
                    Some(p) => format!("Syncing {p}."),
                    None => "Syncing everything.".into(),
                },
                false,
            ),
            Err(e) => Msg::Note(e, true),
        });
    }

    fn toggle_pause(&mut self) {
        let paused = self.view.as_ref().map(|v| v.paused).unwrap_or(false);
        let cmd = if paused { "resume" } else { "pause" };
        spawn_request(
            &self.tx,
            json!({"cmd": cmd}),
            Duration::from_secs(3600),
            move |r| match r {
                Ok(_) => Msg::Note(
                    if paused {
                        "Running again.".into()
                    } else {
                        "Paused: nothing is sent or fetched.".into()
                    },
                    false,
                ),
                Err(e) => Msg::Note(e, true),
            },
        );
    }

    fn load_du(&mut self) {
        if self.du_loading || self.agent != Agent::Running {
            return;
        }
        self.du_loading = true;
        spawn_request(
            &self.tx,
            json!({"cmd": "du"}),
            Duration::from_secs(600),
            |r| {
                Msg::Du(r.and_then(|v| {
                    serde_json::from_value::<DuInfo>(v["du"].clone()).map_err(|e| e.to_string())
                }))
            },
        );
    }

    fn start_agent(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| "niruvault".into());
        let child = std::process::Command::new(exe)
            .arg("agent")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match child {
            Ok(mut c) => {
                // Reaped by a thread so it never lingers as a zombie.
                std::thread::spawn(move || {
                    let _ = c.wait();
                });
                self.agent = Agent::Missing(Some(Instant::now() + Duration::from_secs(10)));
                self.retry_at = Instant::now() + Duration::from_millis(300);
                self.say("Starting the agent…", false);
            }
            Err(e) => self.say(&format!("Could not start the agent: {e}"), true),
        }
    }

    fn open_config(&mut self) {
        let path = crate::config::path();
        if !path.exists() {
            self.say("There is no settings file yet: run niruvault init.", true);
            return;
        }
        match std::process::Command::new("xdg-open")
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut c) => {
                std::thread::spawn(move || {
                    let _ = c.wait();
                });
            }
            Err(e) => self.say(&format!("Could not open {}: {e}", path.display()), true),
        }
    }

    fn say(&mut self, s: &str, error: bool) {
        self.note = Some((s.to_string(), error, Instant::now()));
    }

    fn act(&mut self, h: Hit) {
        match h {
            Hit::Tab(t) => {
                self.tab = t;
                if t == Tab::Server && self.du.is_none() {
                    self.load_du();
                }
            }
            Hit::SyncAll => self.sync(None),
            Hit::Pause => self.toggle_pause(),
            Hit::Row(id) => {
                self.pane = Pane::List;
                if self.selected.as_deref() != Some(id.as_str()) {
                    self.selected = Some(id);
                    self.select_changed();
                }
            }
            Hit::Version(i) => {
                self.pane = Pane::Detail;
                self.version_sel = i;
            }
            Hit::SyncProject => {
                let p = self.selected.clone();
                self.sync(p);
            }
            Hit::History => {
                self.lower = Lower::History;
                if let Some(id) = &self.selected {
                    if let Some(l) = self.logs.get_mut(id) {
                        l.loading = false;
                    }
                }
                self.load_log();
            }
            Hit::Compare => self.compare(false),
            Hit::Restore => self.ask_restore(),
            Hit::Resolve(n) => self.ask_resolve(n),
            Hit::Yes => {
                if let Modal::Confirm { job, .. } = self.modal.clone() {
                    self.run_job(job);
                } else if let Modal::Working {
                    result: Some(_), ..
                } = self.modal
                {
                    self.modal = Modal::None;
                } else if self.modal == Modal::Keys {
                    self.modal = Modal::None;
                }
            }
            Hit::No | Hit::Keys if self.modal != Modal::None => {
                if !matches!(self.modal, Modal::Working { result: None, .. }) {
                    self.modal = Modal::None;
                }
            }
            Hit::Keys => self.modal = Modal::Keys,
            Hit::No => {}
            Hit::StartAgent => self.start_agent(),
            Hit::OpenConfig => self.open_config(),
            Hit::DuRefresh => {
                self.du = None;
                self.load_du();
            }
            Hit::ClearFilter => {
                self.filter.clear();
                self.filtering = false;
            }
            Hit::Nothing => {}
        }
    }
}

fn other_host(p: &ViewProject) -> String {
    if !p.head_host.is_empty() {
        p.head_host.clone()
    } else {
        "the other computer".into()
    }
}

/// The words and colour of a project's state.
fn chip(
    p: &ViewProject,
    pal: &Palette,
    transfer: Option<&crate::engine::Transfer>,
) -> (String, u32) {
    let pct = transfer
        .filter(|t| t.project == p.id && t.total > 0)
        .map(|t| format!(" {}%", (t.done * 100 / t.total).min(100)))
        .unwrap_or_default();
    match p.status.as_str() {
        "in-sync" => ("In sync".into(), pal.success),
        "local-changes" => ("To send".into(), pal.accent),
        "newer" => (
            if p.head_host.is_empty() {
                "Newer in vault".into()
            } else {
                format!("Newer from {}", p.head_host)
            },
            pal.accent,
        ),
        "uploading" => (format!("Sending{pct}"), pal.accent),
        "downloading" => (format!("Fetching{pct}"), pal.accent),
        "conflict" => ("Conflict".into(), pal.error),
        "error" => ("Error".into(), pal.error),
        "offline" => ("Waiting".into(), pal.muted),
        "remote" => ("Only on server".into(), pal.muted),
        "missing" => ("Missing here".into(), pal.warning),
        "trashed" => ("Trashed".into(), pal.warning),
        "new" => ("New".into(), pal.accent),
        other => (other.to_string(), pal.muted),
    }
}

/// What a state means, for the detail pane.
fn explain(p: &ViewProject) -> String {
    if p.status == "conflict" {
        return format!("Changed here and on {} since the last sync.", other_host(p));
    }
    if !p.detail.is_empty() {
        let mut d = p.detail.clone();
        if let Some(c) = d.get(..1) {
            d = c.to_uppercase() + &d[1..];
        }
        if !d.ends_with('.') {
            d.push('.');
        }
        return d;
    }
    match p.status.as_str() {
        "in-sync" => "The same here as in the vault.".into(),
        "local-changes" => "Changed here; sent after a quiet moment.".into(),
        "newer" => format!(
            "{} saved a newer version; it is fetched when nothing here is unsent.",
            other_host(p)
        ),
        "uploading" => "Sending the new version to the vault.".into(),
        "downloading" => {
            "Fetching the newest version; the folder is swapped in one step when it is all here."
                .into()
        }
        "conflict" => {
            "Changed here and on another computer. Both versions are kept: choose below.".into()
        }
        "remote" => "Only in the vault; not on this computer.".into(),
        "missing" => "The folder is not here.".into(),
        "trashed" => "Moved to the vault's trash on another computer.".into(),
        "new" => "Not in the vault yet.".into(),
        "offline" => "Waiting for the server.".into(),
        _ => String::new(),
    }
}

fn kind_word(k: &str) -> &str {
    match k {
        "commit" => "saved",
        "keep" => "kept (conflict)",
        "resolve" => "chosen",
        "restore" => "restored",
        "import" => "imported",
        "trash" => "trashed",
        other => other,
    }
}

/// Black or white text, whichever reads better on `bg`.
fn on(bg: u32) -> u32 {
    let c = |s: u32| ((bg >> s) & 0xff) as f32 / 255.0;
    let l = 0.2126 * c(16) + 0.7152 * c(8) + 0.0722 * c(0);
    if l > 0.55 {
        0x111111
    } else {
        0xf4f4f4
    }
}

fn files(n: u64) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

struct P<'a> {
    cv: &'a mut Canvas,
    t: &'a mut Text,
    pal: &'a Palette,
    s: f32,
    px: f32,
    hits: &'a mut Vec<(Rect, Hit)>,
    hover: Option<&'a Hit>,
}

impl P<'_> {
    fn sz(&self, k: f32) -> Size {
        self.t.size((self.px * k).round())
    }
    fn u(&self, v: f32) -> i32 {
        (v * self.s).round() as i32
    }
    fn text(&mut self, x: i32, y: i32, s: &str, k: f32, color: u32) -> i32 {
        let size = self.sz(k);
        self.t.draw(self.cv, x, y, s, size, color)
    }
    /// Text cut with an ellipsis to `max` pixels.
    fn text_max(&mut self, x: i32, y: i32, s: &str, k: f32, color: u32, max: i32) -> i32 {
        let size = self.sz(k);
        let s = self.t.ellipsize(s, size, max.max(1));
        self.t.draw(self.cv, x, y, &s, size, color)
    }
    fn right(&mut self, xr: i32, y: i32, s: &str, k: f32, color: u32) -> i32 {
        let w = self.width(s, k);
        self.text(xr - w, y, s, k, color);
        w
    }
    fn width(&mut self, s: &str, k: f32) -> i32 {
        let size = self.sz(k);
        self.t.width(s, size)
    }
    fn line_h(&self, k: f32) -> i32 {
        self.sz(k).height
    }
    fn wrap(&mut self, s: &str, k: f32, max: i32) -> Vec<String> {
        let size = self.sz(k);
        self.t.wrap(s, size, max.max(10))
    }
    fn centred(&mut self, r: Rect, s: &str, k: f32, color: u32) {
        let size = self.sz(k);
        let s = self.t.ellipsize(s, size, r.w.max(1));
        let w = self.t.width(&s, size);
        let y = r.y + (r.h - size.height) / 2;
        self.t
            .draw(self.cv, r.x + (r.w - w) / 2, y, &s, size, color);
    }
    fn rr(&mut self, r: Rect, rad: f32, color: u32, alpha: f32) {
        self.cv.round_rect_aa(
            r.x as f32,
            r.y as f32,
            r.w as f32,
            r.h as f32,
            rad * self.s,
            color,
            alpha,
        );
    }
    fn outline(&mut self, r: Rect, rad: f32, color: u32, bg: u32) {
        self.rr(r, rad, color, 1.0);
        let i = self.u(1.0).max(1);
        self.rr(r.inset(i), (rad - 1.0).max(0.0), bg, 1.0);
    }
    fn dot(&mut self, cx: i32, cy: i32, d: f32, color: u32) {
        let r = d * self.s;
        self.cv.round_rect_aa(
            cx as f32 - r / 2.0,
            cy as f32 - r / 2.0,
            r,
            r,
            r / 2.0,
            color,
            1.0,
        );
    }
    fn hit(&mut self, r: Rect, h: Hit) {
        self.hits.push((r, h));
    }
    fn hovered(&self, h: &Hit) -> bool {
        self.hover == Some(h)
    }
    /// A button; `strong` is the main action, `key` a hint drawn faintly.
    fn button(&mut self, r: Rect, label: &str, h: Hit, strong: bool, enabled: bool) {
        let pal = self.pal;
        let hov = enabled && self.hovered(&h);
        let (bg, fg) = if !enabled {
            (blend(pal.surface, pal.border, 0.35), pal.disabled)
        } else if strong {
            (
                if hov {
                    blend(pal.accent, pal.foreground, 0.15)
                } else {
                    pal.accent
                },
                on(pal.accent),
            )
        } else {
            (
                if hov {
                    blend(pal.panel, pal.foreground, 0.08)
                } else {
                    pal.panel
                },
                pal.foreground,
            )
        };
        self.rr(r, 7.0, bg, 1.0);
        if !strong && enabled {
            let b = if hov { pal.accent } else { pal.border };
            self.outline(r, 7.0, b, bg);
        }
        self.centred(r, label, 0.9, fg);
        if enabled {
            self.hit(r, h);
        }
    }
    fn button_w(&mut self, label: &str) -> i32 {
        self.width(label, 0.9) + self.u(28.0)
    }
    /// A pill with a dot: a state.
    fn pill(&mut self, x: i32, y: i32, label: &str, color: u32, k: f32) -> i32 {
        let pal = self.pal;
        let ch = self.line_h(k) + self.u(8.0);
        let lw = self.width(label, k) + self.u(26.0);
        let r = Rect::new(x, y, lw, ch);
        self.rr(
            r,
            ch as f32 / 2.0 / self.s,
            blend(pal.background, color, 0.18),
            1.0,
        );
        self.dot(r.x + self.u(11.0), r.y + ch / 2, 6.0, color);
        self.text(
            r.x + self.u(19.0),
            r.y + (ch - self.line_h(k)) / 2,
            label,
            k,
            pal.foreground,
        );
        lw
    }
    fn pill_w(&mut self, label: &str, k: f32) -> i32 {
        self.width(label, k) + self.u(26.0)
    }
    /// A thin progress bar.
    fn bar(&mut self, r: Rect, frac: f32, color: u32) {
        let pal = self.pal;
        self.rr(
            r,
            r.h as f32 / 2.0 / self.s,
            blend(pal.surface, pal.border, 0.6),
            1.0,
        );
        let w = ((r.w as f32) * frac.clamp(0.0, 1.0)).round() as i32;
        if w > 0 {
            self.rr(
                Rect::new(r.x, r.y, w.max(r.h), r.h),
                r.h as f32 / 2.0 / self.s,
                color,
                1.0,
            );
        }
    }
    fn section(&mut self, x: i32, y: i32, label: &str) {
        let pal = self.pal;
        self.text(x, y, label, 0.72, pal.muted);
    }
}

impl App {
    fn draw(&mut self, cv: &mut Canvas, t: &mut Text) {
        let pal = self.pal.clone();
        let s = nirukit::look::scale();
        let mut hits = Vec::new();
        let hover = self.hover.clone();
        let mut p = P {
            cv,
            t,
            pal: &pal,
            s,
            px: self.base_px * s,
            hits: &mut hits,
            hover: hover.as_ref(),
        };
        let (w, h) = (self.w, self.h);
        p.cv.fill(Rect::new(0, 0, w, h), pal.background);
        let m = p.u(24.0);

        // Header.
        let y0 = p.u(18.0);
        p.text(m, y0, "NIRUVAULT", 1.55, pal.foreground);
        let tw = p.width("NIRUVAULT", 1.55);
        let sub = match &self.view {
            Some(v) if !v.server.is_empty() => format!("{} and the vault on {}", v.host, v.server),
            Some(v) => v.host.clone(),
            None => "DAW projects, the same everywhere".into(),
        };
        p.text(
            m + tw + p.u(12.0),
            y0 + p.line_h(1.55) - p.line_h(0.85) - p.u(2.0),
            &sub,
            0.85,
            pal.muted,
        );
        // Right: state, sync, pause.
        let bh = p.line_h(0.9) + p.u(14.0);
        let by = y0 + (p.line_h(1.55) - bh) / 2;
        let mut x = w - m;
        let running = self.agent == Agent::Running;
        let (paused, enabled) = self
            .view
            .as_ref()
            .map(|v| (v.paused, v.enabled))
            .unwrap_or((false, false));
        let pl = if paused { "Resume" } else { "Pause" };
        let bw = p.button_w(pl);
        x -= bw;
        p.button(
            Rect::new(x, by, bw, bh),
            pl,
            Hit::Pause,
            false,
            running && enabled,
        );
        let sl = "Sync now";
        let bw = p.button_w(sl);
        x -= bw + p.u(8.0);
        p.button(
            Rect::new(x, by, bw, bh),
            sl,
            Hit::SyncAll,
            true,
            running && enabled && !paused,
        );
        let (label, col) = self.summary(&pal);
        let cw = p.pill_w(&label, 0.85);
        x -= cw + p.u(12.0);
        let ch = p.line_h(0.85) + p.u(8.0);
        p.pill(x, by + (bh - ch) / 2, &label, col, 0.85);

        // Tabs and the filter.
        let ty = y0 + p.line_h(1.55) + p.u(16.0);
        let th = p.u(32.0);
        let tab_w = p.u(112.0);
        let tabs_bg = Rect::new(m, ty, tab_w * 4 + p.u(8.0), th);
        p.rr(tabs_bg, 9.0, pal.surface, 1.0);
        for (i, t) in Tab::ALL.iter().enumerate() {
            let r = Rect::new(
                m + p.u(4.0) + tab_w * i as i32,
                ty + p.u(4.0),
                tab_w,
                th - p.u(8.0),
            );
            let on = self.tab == *t;
            if on {
                p.rr(r, 7.0, pal.panel, 1.0);
            } else if p.hovered(&Hit::Tab(*t)) {
                p.rr(r, 7.0, blend(pal.surface, pal.panel, 0.5), 1.0);
            }
            let mut label = t.label().to_string();
            if *t == Tab::Messages {
                if let Some(v) = &self.view {
                    if !v.held.is_empty() {
                        label.push_str(" !");
                    }
                }
            }
            p.centred(r, &label, 0.9, if on { pal.foreground } else { pal.muted });
            p.hit(r, Hit::Tab(*t));
        }
        if self.tab == Tab::Projects {
            let fw = p.u(240.0).min(w - tabs_bg.right() - m * 2);
            let fr = Rect::new(w - m - fw, ty, fw, th);
            let fbg = if self.filtering {
                pal.panel
            } else {
                pal.surface
            };
            if self.filtering {
                p.outline(fr, 8.0, pal.accent, fbg);
            } else {
                p.rr(fr, 8.0, fbg, 1.0);
            }
            let (txt, col) = if self.filter.is_empty() && !self.filtering {
                ("/  Filter projects".to_string(), pal.muted)
            } else {
                (
                    format!("{}{}", self.filter, if self.filtering { "▏" } else { "" }),
                    pal.foreground,
                )
            };
            p.text_max(
                fr.x + p.u(12.0),
                fr.y + (th - p.line_h(0.88)) / 2,
                &txt,
                0.88,
                col,
                fr.w - p.u(40.0),
            );
            if !self.filter.is_empty() {
                let xr = Rect::new(fr.right() - p.u(28.0), fr.y, p.u(28.0), th);
                p.centred(xr, "×", 1.0, pal.muted);
                p.hit(xr, Hit::ClearFilter);
            }
        }

        // The transfer, when there is one.
        let mut body_y = ty + th + p.u(14.0);
        if let Some(t) = self.view.as_ref().and_then(|v| v.transfer.clone()) {
            let frac = if t.total > 0 {
                t.done as f32 / t.total as f32
            } else {
                0.0
            };
            let label = format!(
                "{} {}   {} of {}",
                if t.dir == "up" { "Sending" } else { "Fetching" },
                t.project,
                human_bytes(t.done),
                human_bytes(t.total)
            );
            p.text_max(m, body_y, &label, 0.82, pal.muted, w - 2 * m);
            let by = body_y + p.line_h(0.82) + p.u(4.0);
            p.bar(Rect::new(m, by, w - 2 * m, p.u(5.0)), frac, pal.accent);
            body_y = by + p.u(14.0);
        }

        let foot_h = p.line_h(0.78) + p.u(14.0);
        let body = Rect::new(m, body_y, w - 2 * m, h - body_y - foot_h - p.u(6.0));
        match self.agent {
            Agent::Missing(_) => self.draw_no_agent(&mut p, body),
            Agent::Running if !enabled => self.draw_off(&mut p, body),
            Agent::Running => match self.tab {
                Tab::Projects => self.draw_projects(&mut p, body),
                Tab::Server => self.draw_server(&mut p, body),
                Tab::Messages => self.draw_messages(&mut p, body),
                Tab::Settings => self.draw_settings(&mut p, body),
            },
        }

        // Footer: keys, or the latest note.
        let fy = h - foot_h + (foot_h - p.line_h(0.78)) / 2 - p.u(4.0);
        match &self.note {
            Some((n, err, _)) => {
                let c = if *err { pal.error } else { pal.foreground };
                p.dot(
                    m + p.u(4.0),
                    fy + p.line_h(0.78) / 2,
                    6.0,
                    if *err { pal.error } else { pal.success },
                );
                p.text_max(m + p.u(14.0), fy, n, 0.78, c, w - 2 * m - p.u(14.0));
            }
            None => {
                let keys = "↑↓ select   Tab pane   Enter history   s sync   c compare   r restore   1 2 3 resolve   p pause   / filter   ? keys";
                p.text_max(m, fy, keys, 0.78, pal.muted, w - 2 * m - p.u(60.0));
                let kr = Rect::new(
                    w - m - p.u(44.0),
                    fy - p.u(4.0),
                    p.u(44.0),
                    p.line_h(0.78) + p.u(8.0),
                );
                p.centred(
                    kr,
                    "?",
                    0.9,
                    if p.hovered(&Hit::Keys) {
                        pal.accent
                    } else {
                        pal.muted
                    },
                );
                p.hit(kr, Hit::Keys);
            }
        }

        self.draw_modal(&mut p);
        self.hits = hits;
    }

    fn summary(&self, pal: &Palette) -> (String, u32) {
        match (&self.agent, &self.view) {
            (Agent::Missing(Some(_)), _) => ("Starting…".into(), pal.muted),
            (Agent::Missing(None), _) => ("Agent not running".into(), pal.error),
            (_, None) => ("…".into(), pal.muted),
            (_, Some(v)) => match v.summary.as_str() {
                "ok" => ("In sync".into(), pal.success),
                "syncing" => ("Syncing".into(), pal.accent),
                "attention" => ("Needs you".into(), pal.error),
                "offline" => ("Server not reachable".into(), pal.warning),
                "paused" => ("Paused".into(), pal.warning),
                "off" => ("Off here".into(), pal.muted),
                o => (o.to_string(), pal.muted),
            },
        }
    }

    /// A centred card with a title and paragraphs, tall enough for them
    /// and a row of buttons (`tail` = with a button); returns where the
    /// buttons go.
    fn card(
        p: &mut P,
        body: Rect,
        cw: i32,
        title: &str,
        lines: &[String],
        tail: bool,
    ) -> (Rect, i32) {
        let pal = p.pal;
        let pad = p.u(22.0);
        let cw = cw.min(body.w);
        let mut h = pad * 2 + p.line_h(1.2) + p.u(10.0);
        for l in lines {
            h +=
                p.wrap(l, 0.95, cw - 2 * pad).len() as i32 * (p.line_h(0.95) + p.u(2.0)) + p.u(6.0);
        }
        if tail {
            h += p.line_h(0.9) + p.u(22.0);
        }
        let r = Rect::new(body.x + (body.w - cw) / 2, body.y + p.u(40.0), cw, h);
        p.rr(r, 12.0, pal.surface, 1.0);
        let mut y = r.y + pad;
        p.text(r.x + pad, y, title, 1.2, pal.foreground);
        y += p.line_h(1.2) + p.u(10.0);
        for l in lines {
            for w in p.wrap(l, 0.95, r.w - 2 * pad) {
                p.text(r.x + pad, y, &w, 0.95, pal.muted);
                y += p.line_h(0.95) + p.u(2.0);
            }
            y += p.u(6.0);
        }
        (r, y)
    }

    fn draw_no_agent(&self, p: &mut P, body: Rect) {
        let starting = matches!(self.agent, Agent::Missing(Some(_)));
        let (title, lines): (&str, Vec<String>) = if starting {
            (
                "Waiting for the agent…",
                vec!["It is starting; this takes a moment.".into()],
            )
        } else {
            (
                "The NIRUVAULT agent is not running",
                vec![
                    "The agent is the background program that watches the project folders and talks to the vault. On NIRUX it starts with the session.".into(),
                    "Start it here (Enter), or run: niruvault agent".into(),
                ],
            )
        };
        let (r, y) = Self::card(p, body, p.u(560.0), title, &lines, !starting);
        if !starting {
            let bw = p.button_w("Start the agent");
            let bh = p.line_h(0.9) + p.u(16.0);
            p.button(
                Rect::new(r.x + p.u(22.0), y + p.u(4.0), bw, bh),
                "Start the agent",
                Hit::StartAgent,
                true,
                true,
            );
        }
    }

    fn draw_off(&self, p: &mut P, body: Rect) {
        let (r, y) = Self::card(
            p,
            body,
            p.u(620.0),
            "NIRUVAULT is off on this computer",
            &[
                "Nothing is sent or fetched until it is turned on. The first sync imports what is here and never overwrites anything: a project that differs from the vault's copy becomes a conflict you choose in this window.".into(),
                format!("Turn it on with: niruvault init --enable   (settings: {})", crate::config::path().display()),
            ],
            true,
        );
        let bw = p.button_w("Open the settings file");
        let bh = p.line_h(0.9) + p.u(16.0);
        p.button(
            Rect::new(r.x + p.u(22.0), y + p.u(4.0), bw, bh),
            "Open the settings file",
            Hit::OpenConfig,
            false,
            true,
        );
    }

    fn draw_projects(&mut self, p: &mut P, body: Rect) {
        let pal = p.pal;
        let gap = p.u(16.0);
        let lw = (body.w * 42 / 100).clamp(p.u(300.0), p.u(520.0));
        let list = Rect::new(body.x, body.y, lw, body.h);
        let detail = Rect::new(body.x + lw + gap, body.y, body.w - lw - gap, body.h);

        // The list.
        p.rr(list, 12.0, pal.surface, 1.0);
        if self.pane == Pane::List {
            p.rr(
                Rect::new(list.x + p.u(14.0), list.y, list.w - p.u(28.0), p.u(2.0)),
                1.0,
                pal.accent,
                1.0,
            );
        }
        self.row_h = p.line_h(0.95) + p.line_h(0.76) + p.u(18.0);
        let head_h = self.row_h * 2 / 3;
        let inner = list.inset(p.u(6.0));
        self.list_view_h = inner.h;
        let rows = self.rows();
        let labels = self.group_labels();
        let transfer = self.view.as_ref().and_then(|v| v.transfer.clone());
        let total: i32 = rows
            .iter()
            .map(|r| if r.is_none() { head_h } else { self.row_h })
            .sum();
        self.list_scroll = self.list_scroll.clamp(0, (total - inner.h).max(0));
        let saved_clip = p.cv.clip();
        p.cv.set_clip(saved_clip.intersect(&inner));
        let mut y = inner.y - self.list_scroll;
        let mut gi = 0;
        if rows.is_empty() {
            let msg = if self.filter.is_empty() {
                "No projects yet."
            } else {
                "Nothing matches the filter."
            };
            p.text(
                inner.x + p.u(14.0),
                inner.y + p.u(14.0),
                msg,
                0.95,
                pal.muted,
            );
        }
        for r in &rows {
            match r {
                None => {
                    let label = labels.get(gi).cloned().unwrap_or_default();
                    gi += 1;
                    p.section(
                        inner.x + p.u(12.0),
                        y + head_h - p.line_h(0.72) - p.u(5.0),
                        &label,
                    );
                    y += head_h;
                }
                Some(id) => {
                    let rr = Rect::new(inner.x, y, inner.w, self.row_h);
                    if rr.bottom() >= inner.y && rr.y <= inner.bottom() {
                        if let Some(pr) = self.project(id).cloned() {
                            self.draw_row(p, rr, &pr, transfer.as_ref());
                        }
                    }
                    y += self.row_h;
                }
            }
        }
        p.cv.set_clip(saved_clip);
        // A scroll mark.
        if total > inner.h {
            let th = (inner.h * inner.h / total).max(p.u(24.0));
            let ty = inner.y + (inner.h - th) * self.list_scroll / (total - inner.h).max(1);
            p.rr(
                Rect::new(list.right() - p.u(5.0), ty, p.u(3.0), th),
                1.5,
                pal.border,
                1.0,
            );
        }

        // The detail.
        p.rr(detail, 12.0, pal.surface, 1.0);
        if self.pane == Pane::Detail {
            p.rr(
                Rect::new(
                    detail.x + p.u(14.0),
                    detail.y,
                    detail.w - p.u(28.0),
                    p.u(2.0),
                ),
                1.0,
                pal.accent,
                1.0,
            );
        }
        match self.current().cloned() {
            Some(pr) => self.draw_detail(p, detail, &pr, transfer.as_ref()),
            None => {
                p.text(
                    detail.x + p.u(22.0),
                    detail.y + p.u(22.0),
                    "Choose a project on the left.",
                    0.95,
                    pal.muted,
                );
            }
        }
    }

    fn draw_row(
        &self,
        p: &mut P,
        r: Rect,
        pr: &ViewProject,
        transfer: Option<&crate::engine::Transfer>,
    ) {
        let pal = p.pal;
        let sel = self.selected.as_deref() == Some(pr.id.as_str());
        let h = Hit::Row(pr.id.clone());
        if sel {
            p.rr(
                r,
                8.0,
                if self.pane == Pane::List {
                    blend(pal.panel, pal.accent, 0.14)
                } else {
                    pal.panel
                },
                1.0,
            );
        } else if p.hovered(&h) {
            p.rr(r, 8.0, blend(pal.surface, pal.panel, 0.6), 1.0);
        }
        p.hit(r, h);
        let (label, col) = chip(pr, pal, transfer);
        let pad = p.u(14.0);
        let y1 = r.y + p.u(8.0);
        // The pill on the right; the name gets what is left.
        let pw = p.pill_w(&label, 0.76);
        let px = r.right() - pad - pw;
        let ph = p.line_h(0.76) + p.u(8.0);
        p.pill(px, r.y + (r.h - ph) / 2, &label, col, 0.76);
        let mut name_max = px - r.x - pad * 2;
        let locked = pr.lock.as_ref().filter(|l| !l.mine);
        if let Some(l) = locked {
            // A small "open elsewhere" mark before the pill.
            let t = format!("open on {}", l.host);
            let tw = p.width(&t, 0.72);
            if tw < name_max / 2 {
                p.text(
                    px - tw - p.u(10.0),
                    r.y + (r.h - p.line_h(0.72)) / 2,
                    &t,
                    0.72,
                    pal.warning,
                );
                name_max -= tw + p.u(10.0);
            }
        }
        p.text_max(r.x + pad, y1, &pr.name, 0.95, pal.foreground, name_max);
        let mut sub = Vec::new();
        if pr.bytes > 0 {
            sub.push(human_bytes(pr.bytes));
        }
        if pr.files > 0 {
            sub.push(files(pr.files));
        }
        if let Some(app) = &pr.open_here {
            sub.push(format!("open here in {app}"));
        } else if pr.last_sync > 0 {
            sub.push(format!("synced {}", ago(pr.last_sync)));
        }
        p.text_max(
            r.x + pad,
            y1 + p.line_h(0.95) + p.u(1.0),
            &sub.join("  ·  "),
            0.76,
            pal.muted,
            name_max,
        );
    }

    fn draw_detail(
        &mut self,
        p: &mut P,
        d: Rect,
        pr: &ViewProject,
        transfer: Option<&crate::engine::Transfer>,
    ) {
        let pal = p.pal;
        let pad = p.u(22.0);
        let x = d.x + pad;
        let iw = d.w - 2 * pad;
        let mut y = d.y + p.u(18.0);
        let (label, col) = chip(pr, pal, transfer);
        let pw = p.pill_w(&label, 0.82);
        p.pill(d.right() - pad - pw, y + p.u(2.0), &label, col, 0.82);
        p.text_max(x, y, &pr.name, 1.3, pal.foreground, iw - pw - p.u(12.0));
        y += p.line_h(1.3) + p.u(2.0);
        p.text_max(x, y, &pr.path, 0.78, pal.muted, iw);
        y += p.line_h(0.78) + p.u(12.0);
        for l in p.wrap(&explain(pr), 0.92, iw) {
            p.text(x, y, &l, 0.92, pal.foreground);
            y += p.line_h(0.92) + p.u(2.0);
        }
        y += p.u(6.0);
        // Facts.
        let mut facts = Vec::new();
        if !pr.version.is_empty() {
            facts.push(format!("Here: {}", pr.version));
        }
        if !pr.head.is_empty() && pr.head != pr.version {
            let when = if pr.head_time > 0 {
                format!(", {}", local_time(pr.head_time))
            } else {
                String::new()
            };
            facts.push(format!("Newest: {} from {}{when}", pr.head, pr.head_host));
        }
        if pr.bytes > 0 {
            facts.push(format!("{} in {}", human_bytes(pr.bytes), files(pr.files)));
        }
        if !facts.is_empty() {
            p.text_max(x, y, &facts.join("    "), 0.82, pal.muted, iw);
            y += p.line_h(0.82) + p.u(6.0);
        }
        if let Some(l) = &pr.lock {
            let t = if l.mine {
                format!("Open here in {} since {}", l.app, local_time(l.since))
            } else {
                format!(
                    "Open on {} in {} since {}: changes there may arrive later.",
                    l.host,
                    l.app,
                    local_time(l.since)
                )
            };
            p.dot(
                x + p.u(4.0),
                y + p.line_h(0.82) / 2,
                7.0,
                if l.mine { pal.accent } else { pal.warning },
            );
            p.text_max(
                x + p.u(14.0),
                y,
                &t,
                0.82,
                if l.mine { pal.muted } else { pal.foreground },
                iw - p.u(14.0),
            );
            y += p.line_h(0.82) + p.u(6.0);
        }
        y += p.u(6.0);

        // The conflict choice.
        if pr.status == "conflict" {
            let other = other_host(pr);
            let bh = p.line_h(0.9) + p.u(16.0);
            let sub_h = p.line_h(0.74);
            let box_h = p.u(16.0)
                + p.line_h(1.0)
                + p.u(8.0)
                + p.line_h(0.86) * 2
                + p.u(14.0)
                + bh
                + p.u(6.0)
                + sub_h
                + p.u(16.0);
            let br = Rect::new(x, y, iw, box_h);
            p.rr(br, 10.0, blend(pal.surface, pal.error, 0.10), 1.0);
            p.outline(
                br,
                10.0,
                blend(pal.surface, pal.error, 0.55),
                blend(pal.surface, pal.error, 0.10),
            );
            let mut by = y + p.u(16.0);
            p.text(
                x + p.u(16.0),
                by,
                &format!("Changed here and on {other}"),
                1.0,
                pal.foreground,
            );
            by += p.line_h(1.0) + p.u(8.0);
            let msg = "Both versions are safe in the vault. Choose which one this project should be from now on:";
            for l in p.wrap(msg, 0.86, iw - p.u(32.0)).into_iter().take(2) {
                p.text(x + p.u(16.0), by, &l, 0.86, pal.muted);
                by += p.line_h(0.86);
            }
            by += p.u(14.0);
            let opts: [(u8, &str, &str); 3] = [
                (1, "1  Keep mine", "this computer's version wins"),
                (2, "2  Take theirs", "the vault's version replaces it"),
                (3, "3  Keep both", "theirs is placed beside it"),
            ];
            let gapb = p.u(10.0);
            let bw = (iw - p.u(32.0) - gapb * 2) / 3;
            for (i, (n, l, sub)) in opts.iter().enumerate() {
                let r = Rect::new(x + p.u(16.0) + (bw + gapb) * i as i32, by, bw, bh);
                p.button(r, l, Hit::Resolve(*n), *n == 3, true);
                let sw = p.width(sub, 0.74);
                p.text_max(
                    r.x + (r.w - sw.min(r.w)) / 2,
                    r.bottom() + p.u(6.0),
                    sub,
                    0.74,
                    pal.muted,
                    r.w,
                );
            }
            y = br.bottom() + p.u(14.0);
        }

        // Actions.
        let bh = p.line_h(0.9) + p.u(14.0);
        let mut bx = x;
        let lower_is_hist = self.lower == Lower::History;
        let have_sel = !self.versions().is_empty();
        let actions: [(&str, Hit, bool, bool); 4] = [
            ("Sync", Hit::SyncProject, false, true),
            ("History", Hit::History, lower_is_hist, true),
            ("Compare", Hit::Compare, !lower_is_hist, have_sel),
            ("Restore…", Hit::Restore, false, have_sel),
        ];
        for (l, hit, on, en) in actions {
            let bw = p.button_w(l);
            let r = Rect::new(bx, y, bw, bh);
            if on {
                p.rr(r, 7.0, blend(pal.panel, pal.accent, 0.22), 1.0);
                p.centred(r, l, 0.9, pal.foreground);
                p.hit(r, hit);
            } else {
                p.button(r, l, hit, false, en);
            }
            bx += bw + p.u(8.0);
        }
        y += bh + p.u(16.0);

        // History or compare.
        let lower = Rect::new(x, y, iw, d.bottom() - y - p.u(14.0));
        if lower.h < p.u(40.0) {
            return;
        }
        match self.lower {
            Lower::History => self.draw_history(p, lower, pr),
            Lower::Compare => self.draw_compare(p, lower),
        }
    }

    fn draw_history(&mut self, p: &mut P, r: Rect, pr: &ViewProject) {
        let pal = p.pal;
        p.section(r.x, r.y, "HISTORY  (newest first; arrows choose, c compares with this computer, Shift+C with the one before)");
        let top = r.y + p.line_h(0.72) + p.u(8.0);
        let area = Rect::new(r.x, top, r.w, r.bottom() - top);
        self.hist_view_h = area.h;
        let st = self.logs.get(&pr.id);
        let vs = self.versions();
        if vs.is_empty() {
            let msg = match st {
                Some(l) if l.loading => "Loading the history…".to_string(),
                Some(l) if l.error.is_some() => {
                    format!("No history: {}", l.error.clone().unwrap_or_default())
                }
                _ if pr.head.is_empty() => "Not in the vault yet.".into(),
                _ => "No versions.".into(),
            };
            p.text(area.x, area.y + p.u(4.0), &msg, 0.88, pal.muted);
            return;
        }
        let rh = p.line_h(0.86) + p.u(10.0);
        self.hist_row_h = rh;
        let total = rh * vs.len() as i32;
        self.hist_scroll = self.hist_scroll.clamp(0, (total - area.h).max(0));
        let saved = p.cv.clip();
        p.cv.set_clip(saved.intersect(&area));
        let col_time = p.width("0000-00-00 00:00", 0.86) + p.u(18.0);
        let col_id = p.width("0000000000", 0.86) + p.u(18.0);
        let col_host = p.u(120.0);
        for (i, e) in vs.iter().enumerate() {
            let ry = area.y + i as i32 * rh - self.hist_scroll;
            if ry + rh < area.y || ry > area.bottom() {
                continue;
            }
            let row = Rect::new(area.x, ry, area.w, rh);
            let hit = Hit::Version(i);
            let sel = i == self.version_sel;
            if sel {
                p.rr(
                    row,
                    6.0,
                    if self.pane == Pane::Detail {
                        blend(pal.panel, pal.accent, 0.16)
                    } else {
                        pal.panel
                    },
                    1.0,
                );
            } else if p.hovered(&hit) {
                p.rr(row, 6.0, blend(pal.surface, pal.panel, 0.6), 1.0);
            }
            p.hit(row, hit);
            let ty = ry + (rh - p.line_h(0.86)) / 2;
            let short = e.v.map(|v| v.short()).unwrap_or_default();
            let mut x = row.x + p.u(10.0);
            let idc = if e.kind == "keep" {
                pal.error
            } else {
                pal.accent
            };
            p.text(x, ty, &short, 0.86, idc);
            x += col_id;
            p.text(x, ty, &local_time(e.time), 0.86, pal.foreground);
            x += col_time;
            p.text_max(x, ty, &e.host, 0.86, pal.foreground, col_host - p.u(8.0));
            x += col_host;
            let mut what = kind_word(&e.kind).to_string();
            if !e.msg.is_empty() {
                what.push_str(&format!(" ({})", e.msg));
            }
            let size = if e.bytes > 0 {
                human_bytes(e.bytes)
            } else {
                String::new()
            };
            let sw = p.right(row.right() - p.u(10.0), ty, &size, 0.86, pal.muted);
            // Marks: here and newest.
            let mut marks = Vec::new();
            if short == pr.version && !short.is_empty() {
                marks.push("here");
            }
            if short == pr.head && !short.is_empty() {
                marks.push("newest");
            }
            let mut mx = row.right() - p.u(10.0) - sw - p.u(12.0);
            for mk in marks.iter().rev() {
                let mw = p.width(mk, 0.72) + p.u(14.0);
                mx -= mw;
                let mr = Rect::new(
                    mx,
                    ry + (rh - p.line_h(0.72) - p.u(4.0)) / 2,
                    mw,
                    p.line_h(0.72) + p.u(4.0),
                );
                p.rr(mr, 5.0, blend(pal.surface, pal.success, 0.25), 1.0);
                p.centred(mr, mk, 0.72, pal.foreground);
                mx -= p.u(6.0);
            }
            p.text_max(x, ty, &what, 0.86, pal.muted, (mx - x - p.u(8.0)).max(10));
        }
        p.cv.set_clip(saved);
    }

    fn draw_compare(&mut self, p: &mut P, r: Rect) {
        let pal = p.pal;
        let Some(dst) = &self.diff else {
            p.text(
                r.x,
                r.y,
                "Choose a version in the history, then Compare.",
                0.88,
                pal.muted,
            );
            return;
        };
        if Some(&dst.project) != self.selected.as_ref() {
            p.text(
                r.x,
                r.y,
                "Choose a version in the history, then Compare.",
                0.88,
                pal.muted,
            );
            return;
        }
        let cw = p.width("COMPARE", 0.72) + p.u(10.0);
        p.section(r.x, r.y, "COMPARE");
        p.text_max(r.x + cw, r.y, &dst.title, 0.72, pal.foreground, r.w - cw);
        let top = r.y + p.line_h(0.72) + p.u(8.0);
        let area = Rect::new(r.x, top, r.w, r.bottom() - top);
        self.hist_view_h = area.h;
        let c = match &dst.data {
            None => {
                p.text(area.x, area.y + p.u(4.0), "Comparing…", 0.88, pal.muted);
                return;
            }
            Some(Err(e)) => {
                p.text_max(
                    area.x,
                    area.y + p.u(4.0),
                    &format!("Could not compare: {e}"),
                    0.88,
                    pal.error,
                    area.w,
                );
                return;
            }
            Some(Ok(c)) => c.clone(),
        };
        let mut lines: Vec<(char, String, u64)> = Vec::new();
        lines.extend(c.added.iter().map(|(a, b)| ('+', a.clone(), *b)));
        lines.extend(c.changed.iter().map(|(a, b)| ('~', a.clone(), *b)));
        lines.extend(c.removed.iter().map(|(a, b)| ('-', a.clone(), *b)));
        let summary = format!(
            "{} added, {} changed, {} removed",
            c.added.len(),
            c.changed.len(),
            c.removed.len()
        );
        p.text(area.x, area.y, &summary, 0.86, pal.foreground);
        let list = Rect::new(
            area.x,
            area.y + p.line_h(0.86) + p.u(8.0),
            area.w,
            area.h - p.line_h(0.86) - p.u(8.0),
        );
        if lines.is_empty() {
            p.text(
                list.x,
                list.y,
                "The same files with the same content.",
                0.86,
                pal.muted,
            );
            return;
        }
        let rh = p.line_h(0.84) + p.u(6.0);
        self.hist_row_h = rh;
        let total = rh * lines.len() as i32;
        self.hist_scroll = self.hist_scroll.clamp(0, (total - list.h).max(0));
        let saved = p.cv.clip();
        p.cv.set_clip(saved.intersect(&list));
        for (i, (sign, path, size)) in lines.iter().enumerate() {
            let ry = list.y + i as i32 * rh - self.hist_scroll;
            if ry + rh < list.y || ry > list.bottom() {
                continue;
            }
            let (word, col) = match sign {
                '+' => ("added", pal.success),
                '-' => ("removed", pal.error),
                _ => ("changed", pal.warning),
            };
            let ty = ry + (rh - p.line_h(0.84)) / 2;
            let tag_w = p.width("removed", 0.72) + p.u(14.0);
            let tr = Rect::new(
                list.x,
                ry + (rh - p.line_h(0.72) - p.u(4.0)) / 2,
                tag_w,
                p.line_h(0.72) + p.u(4.0),
            );
            p.rr(tr, 5.0, blend(pal.surface, col, 0.22), 1.0);
            p.centred(tr, word, 0.72, pal.foreground);
            let sw = p.right(
                list.right() - p.u(6.0),
                ty,
                &human_bytes(*size),
                0.84,
                pal.muted,
            );
            p.text_max(
                list.x + tag_w + p.u(10.0),
                ty,
                path,
                0.84,
                pal.foreground,
                list.w - sw - tag_w - p.u(30.0),
            );
        }
        p.cv.set_clip(saved);
    }

    fn draw_server(&mut self, p: &mut P, body: Rect) {
        let pal = p.pal;
        let Some(v) = self.view.clone() else { return };
        p.rr(body, 12.0, pal.surface, 1.0);
        let pad = p.u(24.0);
        let x = body.x + pad;
        let mut y = body.y + pad;
        p.text(
            x,
            y,
            &format!(
                "The vault on {}",
                if v.server.is_empty() { "?" } else { &v.server }
            ),
            1.25,
            pal.foreground,
        );
        let (l, c) = if v.online {
            ("Reachable", pal.success)
        } else {
            ("Not reachable", pal.warning)
        };
        let pw = p.pill_w(l, 0.82);
        p.pill(body.right() - pad - pw, y, l, c, 0.82);
        y += p.line_h(1.25) + p.u(6.0);
        if !v.server_note.is_empty() {
            p.text_max(x, y, &v.server_note, 0.84, pal.muted, body.w - 2 * pad);
            y += p.line_h(0.84) + p.u(4.0);
        }
        p.text(
            x,
            y,
            &format!("Last sync {}", ago(v.last_sync)),
            0.84,
            pal.muted,
        );
        y += p.line_h(0.84) + p.u(20.0);
        // Number cards.
        let cards: Vec<(String, String)> = match &self.du {
            Some(Ok(d)) => vec![
                ("Projects".into(), d.projects.to_string()),
                ("Versions".into(), d.versions.to_string()),
                ("Stored".into(), human_bytes(d.bytes)),
                ("Free on the server".into(), human_bytes(d.free)),
            ],
            _ => vec![],
        };
        if cards.is_empty() {
            let msg = match &self.du {
                Some(Err(e)) => format!("Could not ask the server: {e}"),
                _ => "Asking the server…".into(),
            };
            p.text(x, y, &msg, 0.92, pal.muted);
            y += p.line_h(0.92) + p.u(16.0);
        } else {
            let gap = p.u(12.0);
            let cw = (body.w - 2 * pad - gap * 3) / 4;
            let ch = p.line_h(1.5) + p.line_h(0.78) + p.u(30.0);
            for (i, (k, val)) in cards.iter().enumerate() {
                let r = Rect::new(x + (cw + gap) * i as i32, y, cw, ch);
                p.rr(r, 10.0, pal.panel, 1.0);
                p.text(r.x + p.u(16.0), r.y + p.u(12.0), k, 0.78, pal.muted);
                p.text_max(
                    r.x + p.u(16.0),
                    r.y + p.u(16.0) + p.line_h(0.78),
                    val,
                    1.5,
                    pal.foreground,
                    r.w - p.u(24.0),
                );
            }
            y += ch + p.u(12.0);
            if let Some(Ok(d)) = &self.du {
                if d.total > 0 {
                    let used = d.total.saturating_sub(d.free) as f32 / d.total as f32;
                    p.text(
                        x,
                        y,
                        &format!(
                            "Server disk {} of {} used",
                            human_bytes(d.total.saturating_sub(d.free)),
                            human_bytes(d.total)
                        ),
                        0.8,
                        pal.muted,
                    );
                    y += p.line_h(0.8) + p.u(6.0);
                    let col = if used > 0.9 {
                        pal.error
                    } else if used > 0.75 {
                        pal.warning
                    } else {
                        pal.accent
                    };
                    p.bar(Rect::new(x, y, body.w - 2 * pad, p.u(6.0)), used, col);
                    y += p.u(22.0);
                }
            }
        }
        let bw = p.button_w("Refresh");
        let bh = p.line_h(0.9) + p.u(14.0);
        p.button(
            Rect::new(x, y, bw, bh),
            "Refresh",
            Hit::DuRefresh,
            false,
            !self.du_loading,
        );
        y += bh + p.u(20.0);
        for l in [
            "Every version is kept for 30 days, then one a day for 90 days, then one a week; `niruvault prune` thins them and frees the space.",
            "The vault keeps each piece of content once: the same sample in ten projects costs its size once.",
        ] {
            for w in p.wrap(l, 0.84, body.w - 2 * pad) {
                p.text(x, y, &w, 0.84, pal.muted);
                y += p.line_h(0.84) + p.u(2.0);
            }
            y += p.u(6.0);
        }
    }

    fn draw_messages(&mut self, p: &mut P, body: Rect) {
        let pal = p.pal;
        let Some(v) = self.view.clone() else { return };
        p.rr(body, 12.0, pal.surface, 1.0);
        let pad = p.u(24.0);
        let x = body.x + pad;
        let iw = body.w - 2 * pad;
        let mut y = body.y + pad;
        if !v.held.is_empty() {
            p.section(x, y, "NEEDS YOU");
            y += p.line_h(0.72) + p.u(6.0);
            for h in &v.held {
                for l in p.wrap(h, 0.9, iw - p.u(16.0)) {
                    p.dot(x + p.u(4.0), y + p.line_h(0.9) / 2, 7.0, pal.error);
                    p.text(x + p.u(16.0), y, &l, 0.9, pal.foreground);
                    y += p.line_h(0.9) + p.u(2.0);
                }
                y += p.u(6.0);
            }
            y += p.u(10.0);
        }
        p.section(x, y, "WHAT HAPPENED  (newest first)");
        y += p.line_h(0.72) + p.u(6.0);
        if v.messages.is_empty() {
            p.text(x, y, "Nothing yet in this session.", 0.9, pal.muted);
            y += p.line_h(0.9) + p.u(6.0);
        }
        let stop = body.bottom() - pad - if v.skipped.is_empty() { 0 } else { p.u(70.0) };
        for msg in v.messages.iter().rev() {
            if y + p.line_h(0.88) > stop {
                break;
            }
            let (time, text) = msg.split_at(msg.len().min(16));
            p.text(x, y, time, 0.84, pal.muted);
            let tx = x + p.width("0000-00-00 00:00", 0.84) + p.u(14.0);
            p.text_max(tx, y, text.trim(), 0.88, pal.foreground, iw - (tx - x));
            y += p.line_h(0.88) + p.u(6.0);
        }
        if !v.skipped.is_empty() {
            let mut y = stop + p.u(10.0);
            p.section(x, y, "FOLDERS WITHOUT A PROJECT FILE (LEFT ALONE)");
            y += p.line_h(0.72) + p.u(6.0);
            p.text_max(x, y, &v.skipped.join(",  "), 0.84, pal.muted, iw);
        }
    }

    fn draw_settings(&mut self, p: &mut P, body: Rect) {
        let pal = p.pal;
        let Some(v) = self.view.clone() else { return };
        p.rr(body, 12.0, pal.surface, 1.0);
        let pad = p.u(24.0);
        let x = body.x + pad;
        let iw = body.w - 2 * pad;
        let mut y = body.y + pad;
        let cfg = crate::config::Config::load().ok();
        let server = cfg.as_ref().and_then(|c| c.server().cloned());
        let mut rows: Vec<(String, String)> = vec![
            ("This computer".into(), v.host.clone()),
            (
                "NIRUVAULT".into(),
                format!(
                    "{} (agent {})",
                    if v.enabled { "on" } else { "off" },
                    v.agent
                ),
            ),
            (
                "Server".into(),
                server
                    .as_ref()
                    .map(|s| format!("{} ({})", s.name, s.ssh))
                    .unwrap_or_else(|| "none".into()),
            ),
            (
                "Settings file".into(),
                crate::config::path().display().to_string(),
            ),
        ];
        if let Some(c) = &cfg {
            for r in &c.roots {
                rows.push((
                    format!("Folder: {}", r.name),
                    format!("{}  ({})", r.path, format!("{:?}", r.kind).to_lowercase()),
                ));
            }
            rows.push((
                "Quiet time".into(),
                format!(
                    "{} s without writes before a change is sent",
                    c.quiet_seconds
                ),
            ));
            rows.push((
                "REAPER backups (.RPP-bak)".into(),
                if c.sync_rpp_bak {
                    "synced".into()
                } else {
                    "left out (the vault keeps versions)".into()
                },
            ));
        }
        let kw = p.u(220.0);
        for (k, val) in rows {
            p.text(x, y, &k, 0.88, pal.muted);
            p.text_max(x + kw, y, &val, 0.88, pal.foreground, iw - kw);
            y += p.line_h(0.88) + p.u(10.0);
        }
        y += p.u(10.0);
        let bh = p.line_h(0.9) + p.u(14.0);
        let mut bx = x;
        let items: [(&str, Hit); 2] = [
            ("Open the settings file", Hit::OpenConfig),
            (if v.paused { "Resume" } else { "Pause" }, Hit::Pause),
        ];
        for (l, hit) in items {
            let bw = p.button_w(l);
            p.button(Rect::new(bx, y, bw, bh), l, hit, false, true);
            bx += bw + p.u(8.0);
        }
        y += bh + p.u(18.0);
        let note = "The agent starts again by itself when the settings file changes. Never synced: REAPER peaks, NIRUDAW peaks, _Peaks, editor and partial files; add your own patterns in a .niruvaultignore file.";
        for w in p.wrap(note, 0.84, iw) {
            p.text(x, y, &w, 0.84, pal.muted);
            y += p.line_h(0.84) + p.u(2.0);
        }
    }

    fn draw_modal(&mut self, p: &mut P) {
        let pal = p.pal;
        if self.modal == Modal::None {
            return;
        }
        let (w, h) = (self.w, self.h);
        p.cv.tint(
            Rect::new(0, 0, w, h),
            0x000000,
            if pal.light { 70 } else { 120 },
        );
        // The whole window under a dialog does nothing (closes on click).
        p.hit(Rect::new(0, 0, w, h), Hit::No);
        let cw = p.u(540.0).min(w - p.u(40.0));
        let pad = p.u(24.0);
        let bh = p.line_h(0.9) + p.u(16.0);
        match self.modal.clone() {
            Modal::Confirm {
                title, body, yes, ..
            } => {
                let lines = p.wrap(&body, 0.92, cw - 2 * pad);
                let ch = pad * 2
                    + p.line_h(1.15)
                    + p.u(12.0)
                    + lines.len() as i32 * (p.line_h(0.92) + p.u(2.0))
                    + p.u(18.0)
                    + bh;
                let r = Rect::new((w - cw) / 2, (h - ch) / 2, cw, ch);
                p.rr(r, 12.0, pal.panel, 1.0);
                p.outline(r, 12.0, pal.border, pal.panel);
                p.hit(r, Hit::Nothing);
                let mut y = r.y + pad;
                p.text(r.x + pad, y, &title, 1.15, pal.foreground);
                y += p.line_h(1.15) + p.u(12.0);
                for l in lines {
                    p.text(r.x + pad, y, &l, 0.92, pal.muted);
                    y += p.line_h(0.92) + p.u(2.0);
                }
                let yw = p.button_w(&yes);
                let nw = p.button_w("Cancel");
                let by = r.bottom() - pad - bh;
                p.button(
                    Rect::new(r.right() - pad - yw, by, yw, bh),
                    &yes,
                    Hit::Yes,
                    true,
                    true,
                );
                p.button(
                    Rect::new(r.right() - pad - yw - p.u(8.0) - nw, by, nw, bh),
                    "Cancel",
                    Hit::No,
                    false,
                    true,
                );
            }
            Modal::Working { title, result } => {
                let text = match &result {
                    None => {
                        "Working… The window stays usable for reading; the vault does the rest."
                            .to_string()
                    }
                    Some(Ok(m)) => m.clone(),
                    Some(Err(e)) => format!("It did not work: {e}"),
                };
                let lines = p.wrap(&text, 0.92, cw - 2 * pad);
                let ch = pad * 2
                    + p.line_h(1.15)
                    + p.u(12.0)
                    + lines.len() as i32 * (p.line_h(0.92) + p.u(2.0))
                    + p.u(28.0)
                    + bh;
                let r = Rect::new((w - cw) / 2, (h - ch) / 2, cw, ch);
                p.rr(r, 12.0, pal.panel, 1.0);
                p.outline(r, 12.0, pal.border, pal.panel);
                p.hit(r, Hit::Nothing);
                let mut y = r.y + pad;
                p.text(r.x + pad, y, &title, 1.15, pal.foreground);
                y += p.line_h(1.15) + p.u(12.0);
                let col = match &result {
                    Some(Err(_)) => pal.error,
                    Some(Ok(_)) => pal.foreground,
                    None => pal.muted,
                };
                for l in lines {
                    p.text(r.x + pad, y, &l, 0.92, col);
                    y += p.line_h(0.92) + p.u(2.0);
                }
                y += p.u(10.0);
                if result.is_none() {
                    if let Some(t) = self.view.as_ref().and_then(|v| v.transfer.clone()) {
                        let frac = if t.total > 0 {
                            t.done as f32 / t.total as f32
                        } else {
                            0.0
                        };
                        p.bar(
                            Rect::new(r.x + pad, y, cw - 2 * pad, p.u(5.0)),
                            frac,
                            pal.accent,
                        );
                    }
                } else {
                    let ow = p.button_w("Close");
                    p.button(
                        Rect::new(r.right() - pad - ow, r.bottom() - pad - bh, ow, bh),
                        "Close",
                        Hit::Yes,
                        true,
                        true,
                    );
                }
            }
            Modal::Keys => {
                let keys: [(&str, &str); 16] = [
                    ("↑ ↓  j k", "choose a project (or a version on the right)"),
                    ("Tab", "between the list and the details"),
                    ("Enter", "open the history of the project"),
                    ("s", "sync now (everything)"),
                    ("Shift+S", "sync the chosen project"),
                    ("h", "history"),
                    ("c", "compare the chosen version with this computer"),
                    ("Shift+C", "compare the chosen version with the one before"),
                    ("r", "restore the chosen version"),
                    ("1  2  3", "conflict: keep mine, take theirs, keep both"),
                    ("p", "pause or resume"),
                    ("/", "filter the projects"),
                    ("F1 … F4", "Projects, Server, Messages, Settings"),
                    ("F5", "refresh"),
                    ("?", "this card"),
                    ("q  Esc", "close"),
                ];
                let rowh = p.line_h(0.9) + p.u(7.0);
                let ch =
                    pad * 2 + p.line_h(1.15) + p.u(14.0) + rowh * keys.len() as i32 + p.u(10.0);
                let r = Rect::new((w - cw) / 2, (h - ch) / 2, cw, ch);
                p.rr(r, 12.0, pal.panel, 1.0);
                p.outline(r, 12.0, pal.border, pal.panel);
                p.hit(r, Hit::Yes);
                let mut y = r.y + pad;
                p.text(r.x + pad, y, "Keys", 1.15, pal.foreground);
                y += p.line_h(1.15) + p.u(14.0);
                let kx = r.x + pad + p.u(110.0);
                for (k, d) in keys {
                    p.text(r.x + pad, y, k, 0.9, pal.accent);
                    p.text_max(kx, y, d, 0.9, pal.foreground, r.right() - pad - kx);
                    y += rowh;
                }
            }
            Modal::None => {}
        }
    }

    fn scroll_detail(&mut self, d: i32) {
        self.hist_scroll = (self.hist_scroll + d).max(0);
    }

    fn key_detail(&mut self, sym: u32, ch: Option<char>) -> bool {
        let n = self.versions().len();
        let step = |s: &mut App, d: i32| {
            if s.lower == Lower::Compare {
                s.scroll_detail(d * s.hist_row_h);
                return;
            }
            if n == 0 {
                return;
            }
            s.version_sel = (s.version_sel as i32 + d).clamp(0, n as i32 - 1) as usize;
            let y = s.version_sel as i32 * s.hist_row_h;
            if y < s.hist_scroll {
                s.hist_scroll = y;
            } else if y + s.hist_row_h > s.hist_scroll + s.hist_view_h {
                s.hist_scroll = y + s.hist_row_h - s.hist_view_h;
            }
        };
        let page = (self.hist_view_h / self.hist_row_h.max(1)).max(1);
        match (sym, ch) {
            (UP, _) | (_, Some('k')) => step(self, -1),
            (DOWN, _) | (_, Some('j')) => step(self, 1),
            (PGUP, _) => step(self, -page),
            (PGDN, _) => step(self, page),
            (HOME, _) => step(self, -(n as i32) - 1000),
            (END, _) => step(self, n as i32 + 1000),
            (RET, _) | (KP_RET, _) => self.compare(false),
            (LEFT, _) => self.pane = Pane::List,
            _ => return false,
        }
        true
    }
}

impl Agent {
    /// Self, when a retry is due at `now`.
    fn filter_due(self, now: Instant, at: Instant) -> Agent {
        match self {
            Agent::Missing(Some(u)) if now >= at || now >= u => self,
            _ => Agent::Running,
        }
    }
}

impl shell::App for App {
    fn paint(&mut self, f: &mut Frame) {
        let mut own = self.sans.take();
        match own.as_mut() {
            Some(t) => self.draw(f.cv, t),
            None => self.draw(f.cv, f.text),
        }
        self.sans = own;
    }

    fn dirty(&mut self, _out: &mut Vec<Rect>) {}

    fn resize(&mut self, w: i32, h: i32) {
        self.w = w;
        self.h = h;
    }

    fn prepare(&mut self, _text: &mut Text, theme: &Theme) {
        self.pal = theme.palette.clone();
        self.base_px = theme.font_px.clamp(11.0, 22.0);
    }

    fn key(&mut self, k: &KeyEv) -> Redraw {
        let ch = k.ch;
        if k.ctrl && (k.base == u32::from('q') || k.sym == u32::from('q')) {
            self.quit = true;
            return Redraw::None;
        }
        // Dialogs first.
        match self.modal.clone() {
            Modal::None => {}
            Modal::Working { result: None, .. } => return Redraw::None,
            _ => {
                match k.sym {
                    ESC => self.act(Hit::No),
                    RET | KP_RET => self.act(Hit::Yes),
                    _ if ch == Some('?') && self.modal == Modal::Keys => self.modal = Modal::None,
                    _ if ch == Some('q') && self.modal == Modal::Keys => self.modal = Modal::None,
                    _ => return Redraw::None,
                }
                return Redraw::Full;
            }
        }
        // The filter field.
        if self.filtering {
            match k.sym {
                ESC => {
                    self.filter.clear();
                    self.filtering = false;
                }
                RET | KP_RET | DOWN | TAB => self.filtering = false,
                BS => {
                    self.filter.pop();
                }
                _ => match ch.filter(|c| !c.is_control()) {
                    Some(c) if self.filter.chars().count() < 60 => self.filter.push(c),
                    _ => return Redraw::None,
                },
            }
            let ids = self.ids();
            if !ids.iter().any(|i| Some(i) == self.selected.as_ref()) {
                self.selected = ids.first().cloned();
                self.select_changed();
            }
            self.list_scroll = 0;
            self.keep_row_visible();
            return Redraw::Full;
        }
        if (F1..F1 + 4).contains(&k.sym) {
            self.act(Hit::Tab(Tab::ALL[(k.sym - F1) as usize]));
            return Redraw::Full;
        }
        if k.sym == F5 {
            self.logs.clear();
            self.load_log();
            if self.tab == Tab::Server {
                self.act(Hit::DuRefresh);
            }
            if self.agent != Agent::Running {
                self.connect();
            }
            return Redraw::Full;
        }
        if k.sym == ESC {
            if !self.filter.is_empty() {
                self.filter.clear();
                return Redraw::Full;
            }
            self.quit = true;
            return Redraw::None;
        }
        match ch {
            Some('q') => {
                self.quit = true;
                return Redraw::None;
            }
            Some('?') => {
                self.modal = Modal::Keys;
                return Redraw::Full;
            }
            Some('s') => {
                self.sync(None);
                return Redraw::Full;
            }
            Some('S') => {
                let p = self.selected.clone();
                self.sync(p);
                return Redraw::Full;
            }
            Some('p') => {
                self.toggle_pause();
                return Redraw::Full;
            }
            _ => {}
        }
        if self.agent != Agent::Running {
            if k.sym == RET || k.sym == KP_RET {
                self.act(Hit::StartAgent);
                return Redraw::Full;
            }
            return Redraw::None;
        }
        if self.tab != Tab::Projects {
            return match k.sym {
                TAB | LTAB => {
                    let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
                    let d = if k.sym == LTAB || k.shift { 3 } else { 1 };
                    self.act(Hit::Tab(Tab::ALL[(i + d) % 4]));
                    Redraw::Full
                }
                _ => Redraw::None,
            };
        }
        match ch {
            Some('/') => {
                self.filtering = true;
                return Redraw::Full;
            }
            Some('h') => {
                self.act(Hit::History);
                self.pane = Pane::Detail;
                return Redraw::Full;
            }
            Some('c') => {
                self.compare(false);
                return Redraw::Full;
            }
            Some('C') => {
                self.compare(true);
                return Redraw::Full;
            }
            Some('r') => {
                self.ask_restore();
                return Redraw::Full;
            }
            Some(c @ '1'..='3') => {
                self.ask_resolve(c as u8 - b'0');
                return Redraw::Full;
            }
            _ => {}
        }
        if k.sym == TAB || k.sym == LTAB {
            self.pane = if self.pane == Pane::List {
                Pane::Detail
            } else {
                Pane::List
            };
            return Redraw::Full;
        }
        if self.pane == Pane::Detail {
            return if self.key_detail(k.sym, ch) {
                Redraw::Full
            } else {
                Redraw::None
            };
        }
        let page = (self.list_view_h / self.row_h.max(1)).max(1);
        match (k.sym, ch) {
            (UP, _) | (_, Some('k')) => self.move_sel(-1),
            (DOWN, _) | (_, Some('j')) => self.move_sel(1),
            (PGUP, _) => self.move_sel(-page),
            (PGDN, _) => self.move_sel(page),
            (HOME, _) => self.move_sel(-100_000),
            (END, _) => self.move_sel(100_000),
            (RET, _) | (KP_RET, _) | (RIGHT, _) => {
                self.pane = Pane::Detail;
                self.lower = Lower::History;
                self.load_log();
            }
            _ => return Redraw::None,
        }
        Redraw::Full
    }

    fn mouse(&mut self, m: Mouse) -> Redraw {
        match m {
            Mouse::Press { x, y, button } => {
                if button == 4 || button == 5 {
                    if self.modal != Modal::None {
                        return Redraw::None;
                    }
                    let d = if button == 4 { -1 } else { 1 };
                    let on_list = self
                        .hits
                        .iter()
                        .any(|(r, h)| matches!(h, Hit::Row(_)) && r.contains(x, y))
                        || x < self.w * 45 / 100;
                    if on_list {
                        self.list_scroll = (self.list_scroll + d * self.row_h).max(0);
                    } else {
                        self.scroll_detail(d * self.hist_row_h * 2);
                    }
                    return Redraw::Full;
                }
                if button != 1 {
                    return Redraw::None;
                }
                let hit = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(x, y))
                    .map(|(_, h)| h.clone());
                if let Some(h) = hit {
                    if self.filtering && !matches!(h, Hit::ClearFilter) {
                        self.filtering = false;
                    }
                    self.act(h);
                } else if self.filtering {
                    self.filtering = false;
                }
                Redraw::Full
            }
            Mouse::Motion { x, y } => {
                let h = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(x, y))
                    .map(|(_, h)| h.clone());
                let h = h.filter(|h| !matches!(h, Hit::Nothing | Hit::No));
                if h != self.hover {
                    self.hover = h;
                    Redraw::Full
                } else {
                    Redraw::None
                }
            }
            Mouse::Leave => {
                if self.hover.take().is_some() {
                    Redraw::Full
                } else {
                    Redraw::None
                }
            }
        }
    }

    fn poll(&mut self) -> Redraw {
        let mut any = false;
        while let Ok(m) = self.rx.try_recv() {
            any = true;
            match m {
                Msg::Log(id, r) => {
                    let st = self.logs.entry(id.clone()).or_default();
                    st.loading = false;
                    match r {
                        Ok(e) => {
                            st.entries = e;
                            st.error = None;
                        }
                        Err(e) => st.error = Some(e),
                    }
                    if Some(&id) == self.selected.as_ref() {
                        let n = self.versions().len();
                        if self.version_sel >= n {
                            self.version_sel = 0;
                        }
                    }
                }
                Msg::Diff(serial, r) => {
                    if let Some(d) = self.diff.as_mut() {
                        if d.serial == serial {
                            d.data = Some(r);
                        }
                    }
                }
                Msg::Du(r) => {
                    self.du_loading = false;
                    self.du = Some(r);
                }
                Msg::Done(r) => {
                    if let Modal::Working { result, .. } = &mut self.modal {
                        *result = Some(r);
                    }
                    // The history changed: read it again.
                    if let Some(id) = self.selected.clone() {
                        if let Some(l) = self.logs.get_mut(&id) {
                            l.loading = false;
                        }
                        self.load_log();
                    }
                }
                Msg::Note(n, err) => self.say(&n, err),
            }
        }
        if any {
            Redraw::Full
        } else {
            Redraw::None
        }
    }

    fn wake_fd(&self) -> Option<i32> {
        self.feed.as_ref().map(|f| f.fd())
    }

    fn fd_ready(&mut self) -> Redraw {
        let Some(feed) = self.feed.as_mut() else {
            return Redraw::None;
        };
        match feed.poll() {
            Ok(Some(v)) => {
                // A new version arrived somewhere: the history is stale.
                if let (Some(old), Some(id)) = (&self.view, &self.selected) {
                    let before = old
                        .projects
                        .iter()
                        .find(|p| &p.id == id)
                        .map(|p| (p.head.clone(), p.version.clone()));
                    let after = v
                        .projects
                        .iter()
                        .find(|p| &p.id == id)
                        .map(|p| (p.head.clone(), p.version.clone()));
                    if before != after {
                        if let Some(l) = self.logs.get_mut(id) {
                            l.loading = false;
                        }
                        self.logs.remove(id);
                        self.set_view(v);
                        self.load_log();
                        return Redraw::Full;
                    }
                }
                self.set_view(v);
                Redraw::Full
            }
            Ok(None) => Redraw::None,
            Err(_) => {
                self.feed = None;
                // It may be starting again (a settings change): look for a while.
                self.agent = Agent::Missing(Some(Instant::now() + Duration::from_secs(12)));
                self.retry_at = Instant::now() + Duration::from_millis(400);
                Redraw::Full
            }
        }
    }

    fn next_tick(&self) -> Option<Instant> {
        let mut t: Option<Instant> = None;
        if let Agent::Missing(Some(until)) = self.agent {
            t = Some(self.retry_at.min(until));
        }
        if let Some((_, _, at)) = &self.note {
            let d = *at + NOTE_FOR;
            t = Some(t.map_or(d, |x| x.min(d)));
        }
        t
    }

    fn tick(&mut self) -> Redraw {
        let mut r = Redraw::None;
        let now = Instant::now();
        if let Agent::Missing(Some(until)) = self.agent.filter_due(now, self.retry_at) {
            self.retry_at = now + Duration::from_millis(400);
            if self.connect() {
                self.say("Connected to the agent.", false);
                self.load_log();
                r = Redraw::Full;
            } else if Instant::now() >= until {
                self.agent = Agent::Missing(None);
                r = Redraw::Full;
            }
        }
        if self
            .note
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= NOTE_FOR)
        {
            self.note = None;
            r = Redraw::Full;
        }
        r
    }

    fn request(&mut self, what: &str) -> Redraw {
        match what.strip_prefix("project:") {
            Some(id) if !id.is_empty() => {
                self.want(id);
                Redraw::Full
            }
            _ => Redraw::None,
        }
    }

    fn visible(&mut self, _v: bool) {}

    fn title(&self) -> &str {
        &self.title
    }

    fn wants_quit(&self) -> bool {
        self.quit
    }
}

/// The window icon (the same as assets/niruvault.svg): a vault door with
/// a dial, in the suite's dark and amber.
const ICON: [&str; 16] = [
    "................",
    ".BBBBBBBBBBBBBB.",
    ".BDDDDDDDDDDDDB.",
    ".BDGGGGGGGGGGDB.",
    ".BDGDDDDDDDDGDB.",
    ".BDGDDYYYYDDGDB.",
    ".BDGDYDDDDYDGHB.",
    ".BDGDYDWWDYDGHB.",
    ".BDGDYDWWDYDGHB.",
    ".BDGDYDDDDYDGHB.",
    ".BDGDDYYYYDDGDB.",
    ".BDGDDDDDDDDGDB.",
    ".BDGGGGGGGGGGDB.",
    ".BDDDDDDDDDDDDB.",
    ".BBBBBBBBBBBBBB.",
    "..BB........BB..",
];

fn icon_colour(c: u8) -> u32 {
    match c {
        b'B' => 0xff3b3a36,
        b'D' => 0xff101418,
        b'G' => 0xff4a4f55,
        b'Y' => 0xfff2c12e,
        b'W' => 0xffe5e5e5,
        b'H' => 0xff8f8a80,
        _ => 0,
    }
}

fn icons(_: &Palette) -> shell::Icons {
    [2u32, 4]
        .into_iter()
        .map(|k| {
            let n = 16 * k;
            let px = (0..n * n)
                .map(|i| icon_colour(ICON[(i / n / k) as usize].as_bytes()[(i % n / k) as usize]))
                .collect();
            (n, n, px)
        })
        .collect()
}

/// `--project ID` or `--project=ID` among the arguments.
fn project_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--project" {
            return it.next().cloned().filter(|s| !s.is_empty());
        }
        if let Some(v) = a.strip_prefix("--project=") {
            return Some(v.to_string()).filter(|s| !s.is_empty());
        }
    }
    None
}

/// The window: `niruvault`, `niruvault gui` or `niruvault window`, with
/// `--project ID` to open on one project (its conflict choice, if any).
/// A window already open is raised and shown that project instead.
pub fn run() -> i32 {
    let started = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let wanted = project_arg(&args);
    nirukit::app::init("niruvault");
    let (c, screen_no) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("niruvault: cannot open the display: {e}");
            return 1;
        }
    };
    if std::env::var_os("NIRUVAULT_MULTI").is_none()
        && nirukit::x::raise_running(
            &c,
            screen_no,
            CLAIM,
            shell::request_prop(),
            &wanted
                .as_ref()
                .map(|p| format!("project:{p}"))
                .unwrap_or_default(),
        )
    {
        return 0;
    }
    let (sw, sh) = nirukit::x::screen_of(&c, screen_no);
    let w = (sw * 72 / 100).clamp(980, 1320).min(sw.max(640)) as u16;
    let h = (sh * 78 / 100).clamp(620, 860).min(sh.max(480)) as u16;
    let mut a = App::new();
    if let Some(p) = &wanted {
        a.want(p);
    }
    let opts = shell::Opts {
        title: "NIRUVAULT",
        class: "niruvault\0NIRUVAULT",
        size: (w, h),
        pos: ((sw - i32::from(w)) / 2, (sh - i32::from(h)) / 2),
        min: (820, 520),
        kind: nirukit::x::Kind::Normal,
        icon: icons,
        watch: vec![crate::util::config_dir()],
        claim: Some(CLAIM),
        conn: Some((c, screen_no)),
    };
    match shell::run(&mut a, opts, started) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("niruvault: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proj(id: &str, root: &str, kind: &str, status: &str) -> ViewProject {
        ViewProject {
            id: id.into(),
            root: root.into(),
            name: id.rsplit('/').next().unwrap_or(id).into(),
            kind: kind.into(),
            path: format!("/x/{id}"),
            status: status.into(),
            ..ViewProject::default()
        }
    }

    fn app_with(projects: Vec<ViewProject>) -> App {
        let (tx, rx) = channel();
        let mut a = App {
            view: None,
            feed: None,
            agent: Agent::Running,
            tab: Tab::Projects,
            pane: Pane::List,
            lower: Lower::History,
            selected: None,
            list_scroll: 0,
            list_view_h: 400,
            row_h: 46,
            logs: HashMap::new(),
            version_sel: 0,
            hist_scroll: 0,
            hist_view_h: 200,
            hist_row_h: 26,
            diff: None,
            diff_serial: 0,
            du: None,
            du_loading: false,
            filter: String::new(),
            filtering: false,
            modal: Modal::None,
            note: None,
            hits: Vec::new(),
            hover: None,
            tx,
            rx,
            w: 1100,
            h: 720,
            pal: nirukit::theme::load(None).palette,
            base_px: 14.0,
            sans: None,
            quit: false,
            retry_at: Instant::now(),
            wanted: None,
            title: String::new(),
        };
        // No agent in unit tests: set the view without asking for logs.
        a.agent = Agent::Missing(None);
        a.set_view(View {
            enabled: true,
            projects,
            ..View::default()
        });
        a.agent = Agent::Running;
        a
    }

    #[test]
    fn the_list_groups_reaper_nirudaw_and_libraries_and_filters() {
        let a = app_with(vec![
            proj("drum-machines", "drum-machines", "library", "in-sync"),
            proj("nirudaw/Night", "nirudaw", "project", "newer"),
            proj("reaper/TFO 2027", "reaper", "project", "conflict"),
            proj("reaper/TEST", "reaper", "project", "in-sync"),
        ]);
        let rows = a.rows();
        assert_eq!(rows[0], None);
        assert_eq!(a.group_labels(), vec!["REAPER", "NIRUDAW", "LIBRARIES"]);
        assert_eq!(
            a.ids(),
            vec![
                "reaper/TFO 2027",
                "reaper/TEST",
                "nirudaw/Night",
                "drum-machines"
            ]
        );
        assert_eq!(a.selected.as_deref(), Some("reaper/TFO 2027"));
        let mut b = a;
        b.filter = "conflict".into();
        assert_eq!(b.ids(), vec!["reaper/TFO 2027"]);
    }

    #[test]
    fn keys_move_the_selection_and_resolve_asks_first() {
        let mut a = app_with(vec![
            proj("reaper/A", "reaper", "project", "in-sync"),
            proj("reaper/B", "reaper", "project", "conflict"),
        ]);
        a.agent = Agent::Missing(None); // no log requests from the test
        a.move_sel(1);
        assert_eq!(a.selected.as_deref(), Some("reaper/B"));
        a.ask_resolve(2);
        assert!(
            matches!(&a.modal, Modal::Confirm { job: Job::Resolve { choice, .. }, .. } if choice == "theirs")
        );
        a.modal = Modal::None;
        a.move_sel(-1);
        a.ask_resolve(1);
        assert_eq!(a.modal, Modal::None, "no conflict, no question");
    }

    #[test]
    fn a_wanted_project_is_chosen_when_the_view_has_it() {
        let mut a = app_with(vec![proj("reaper/A", "reaper", "project", "in-sync")]);
        a.agent = Agent::Missing(None);
        a.tab = Tab::Server;
        a.want("reaper/B");
        assert_eq!(a.selected.as_deref(), Some("reaper/A"), "not there yet");
        a.set_view(View {
            enabled: true,
            projects: vec![
                proj("reaper/A", "reaper", "project", "in-sync"),
                proj("reaper/B", "reaper", "project", "conflict"),
            ],
            ..View::default()
        });
        assert_eq!(a.selected.as_deref(), Some("reaper/B"));
        assert_eq!(
            (a.tab, a.pane, a.wanted.clone()),
            (Tab::Projects, Pane::Detail, None)
        );
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            project_arg(&args(&["window", "--project", "reaper/TFO 2027"])).as_deref(),
            Some("reaper/TFO 2027")
        );
        assert_eq!(
            project_arg(&args(&["gui", "--project=x"])).as_deref(),
            Some("x")
        );
        assert_eq!(project_arg(&args(&["window"])), None);
    }

    #[test]
    fn chips_say_what_is_going_on() {
        let pal = nirukit::theme::load(None).palette;
        let mut p = proj("reaper/A", "reaper", "project", "uploading");
        let t = crate::engine::Transfer {
            project: "reaper/A".into(),
            dir: "up".into(),
            done: 50,
            total: 200,
        };
        assert_eq!(chip(&p, &pal, Some(&t)).0, "Sending 25%");
        p.status = "newer".into();
        p.head_host = "niruxwork".into();
        assert_eq!(chip(&p, &pal, None).0, "Newer from niruxwork");
        assert!(explain(&p).contains("niruxwork"));
    }

    #[test]
    fn icon_is_square_and_opaque_where_drawn() {
        assert!(ICON.iter().all(|r| r.len() == 16));
        for (w, h, px) in icons(&nirukit::theme::load(None).palette) {
            assert_eq!((w * h) as usize, px.len());
            assert!(px.iter().any(|p| *p >> 24 == 0xff));
        }
    }
}
