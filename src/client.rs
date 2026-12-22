//! A connection to `niruvault serve`: SSH to the server (or a local
//! command), typed calls, windowed uploads and streamed downloads.

use crate::config::Server;
use crate::hash::Hash;
use crate::proto::{
    read_frame, write_frame, DuInfo, Head, Lock, LogEntry, Request, Response, PROTOCOL,
};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

pub struct Conn {
    child: Option<Child>,
    r: BufReader<Box<dyn Read + Send>>,
    w: BufWriter<Box<dyn Write + Send>>,
    stderr: Arc<Mutex<String>>,
    pub server_host: String,
    pub server_version: String,
    /// Server clock minus ours, seconds (shown, never used to order).
    pub skew: i64,
}

/// What the uploads may have in flight at once.
const WINDOW: usize = 16;

pub fn ssh_args(dest: &str) -> Vec<String> {
    [
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ServerAliveInterval=60",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "LogLevel=ERROR",
        "-T",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([dest.to_string()])
    .collect()
}

impl Conn {
    pub fn connect(server: &Server, host: &str) -> io::Result<Conn> {
        let mut cmd = if server.ssh == "local" {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&server.command);
            c
        } else {
            let mut c = Command::new("ssh");
            c.args(ssh_args(&server.ssh)).arg(&server.command);
            c
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                io::Error::other(format!(
                    "cannot start {}: {e}",
                    if server.ssh == "local" {
                        "the server"
                    } else {
                        "ssh"
                    }
                ))
            })?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut e) = child.stderr.take() {
            let keep = stderr.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = e.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut s) = keep.lock() {
                        s.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if s.len() > 4000 {
                            let cut = s.len() - 2000;
                            *s = s[s
                                .char_indices()
                                .find(|(i, _)| *i >= cut)
                                .map(|(i, _)| i)
                                .unwrap_or(0)..]
                                .to_string();
                        }
                    }
                }
            });
        }
        let out: Box<dyn Read + Send> = Box::new(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("no stdout"))?,
        );
        let inp: Box<dyn Write + Send> = Box::new(
            child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("no stdin"))?,
        );
        let mut c = Conn {
            child: Some(child),
            r: BufReader::with_capacity(1 << 20, out),
            w: BufWriter::with_capacity(1 << 20, inp),
            stderr,
            server_host: String::new(),
            server_version: String::new(),
            skew: 0,
        };
        c.hello(host)?;
        Ok(c)
    }

    /// A connection over any pair of streams (tests).
    pub fn over(r: Box<dyn Read + Send>, w: Box<dyn Write + Send>, host: &str) -> io::Result<Conn> {
        let mut c = Conn {
            child: None,
            r: BufReader::new(r),
            w: BufWriter::new(w),
            stderr: Arc::new(Mutex::new(String::new())),
            server_host: String::new(),
            server_version: String::new(),
            skew: 0,
        };
        c.hello(host)?;
        Ok(c)
    }

    fn hello(&mut self, host: &str) -> io::Result<()> {
        match self.call(
            &Request::Hello {
                protocol: PROTOCOL,
                host: host.into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            &[],
        )? {
            Response::Hello {
                version,
                host,
                time,
                ..
            } => {
                self.server_version = version;
                self.server_host = host;
                self.skew = time - crate::util::now();
                Ok(())
            }
            other => Err(unexpected(other)),
        }
    }

    /// The reason a broken connection gave (ssh's last words).
    pub fn why(&self, e: &io::Error) -> String {
        let s = self
            .stderr
            .lock()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let last = s.lines().last().unwrap_or("").trim().to_string();
        if last.is_empty() {
            e.to_string()
        } else {
            last
        }
    }

    fn send(&mut self, req: &Request, data: &[u8]) -> io::Result<()> {
        write_frame(&mut self.w, req, data)?;
        self.w.flush()
    }

    fn recv(&mut self) -> io::Result<(Response, Vec<u8>)> {
        match read_frame::<_, Response>(&mut self.r) {
            Ok(Some(x)) => Ok(x),
            Ok(None) => {
                let msg = self
                    .stderr
                    .lock()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    if msg.is_empty() {
                        "the server closed the connection".to_string()
                    } else {
                        msg.lines().last().unwrap_or("").to_string()
                    },
                ))
            }
            Err(e) => Err(e),
        }
    }

    pub fn call(&mut self, req: &Request, data: &[u8]) -> io::Result<Response> {
        self.send(req, data)?;
        match self.recv()?.0 {
            Response::Err { msg } => Err(io::Error::other(msg)),
            other => Ok(other),
        }
    }

    pub fn heads(&mut self) -> io::Result<Vec<Head>> {
        match self.call(&Request::Heads, &[])? {
            Response::Heads { projects } => Ok(projects),
            o => Err(unexpected(o)),
        }
    }

    pub fn log(&mut self, project: &str) -> io::Result<Vec<LogEntry>> {
        match self.call(
            &Request::Log {
                project: project.into(),
            },
            &[],
        )? {
            Response::Log { entries } => Ok(entries),
            o => Err(unexpected(o)),
        }
    }

    /// Which of these the server lacks.
    pub fn lacking(&mut self, hashes: &[Hash]) -> io::Result<Vec<Hash>> {
        let mut out = Vec::new();
        for part in hashes.chunks(8192) {
            match self.call(
                &Request::Have {
                    hashes: part.to_vec(),
                },
                &[],
            )? {
                Response::Lacking { hashes } => out.extend(hashes),
                o => return Err(unexpected(o)),
            }
        }
        Ok(out)
    }

    /// Upload objects; `next` yields (hash, bytes) until None. At most
    /// WINDOW uploads are unanswered at once. `done` gets each byte count.
    pub fn put_all(
        &mut self,
        next: &mut dyn FnMut() -> io::Result<Option<(Hash, Vec<u8>)>>,
        done: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let mut flight: std::collections::VecDeque<u64> = Default::default();
        let mut first_err: Option<io::Error> = None;
        loop {
            let item = if first_err.is_none() {
                next()
            } else {
                Ok(None)
            };
            let item = match item {
                Ok(i) => i,
                Err(e) => {
                    first_err = Some(e);
                    None
                }
            };
            match item {
                Some((h, data)) => {
                    self.send(&Request::Put { hash: h }, &data)?;
                    flight.push_back(data.len() as u64);
                    if flight.len() >= WINDOW {
                        self.ack(&mut flight, &mut first_err, done)?;
                    }
                }
                None => {
                    while !flight.is_empty() {
                        self.ack(&mut flight, &mut first_err, done)?;
                    }
                    return match first_err {
                        Some(e) => Err(e),
                        None => Ok(()),
                    };
                }
            }
        }
    }

    fn ack(
        &mut self,
        flight: &mut std::collections::VecDeque<u64>,
        first_err: &mut Option<io::Error>,
        done: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let (r, _) = self.recv()?;
        let n = flight.pop_front().unwrap_or(0);
        match r {
            Response::Ok => done(n),
            Response::Err { msg } => {
                if first_err.is_none() {
                    *first_err = Some(io::Error::other(msg));
                }
            }
            o => return Err(unexpected(o)),
        }
        Ok(())
    }

    /// Fetch objects in order; `each` gets every one (checked against its
    /// hash). A missing object is an error.
    pub fn get_all(
        &mut self,
        hashes: &[Hash],
        each: &mut dyn FnMut(Hash, Vec<u8>) -> io::Result<()>,
    ) -> io::Result<()> {
        for part in hashes.chunks(64) {
            self.send(
                &Request::Get {
                    hashes: part.to_vec(),
                },
                &[],
            )?;
            let mut first_err = None;
            loop {
                let (r, data) = self.recv()?;
                match r {
                    Response::Object { hash } => {
                        if first_err.is_some() {
                            continue;
                        }
                        if Hash::of(&data) != hash {
                            first_err = Some(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("object {} arrived damaged", hash.short()),
                            ));
                            continue;
                        }
                        if let Err(e) = each(hash, data) {
                            first_err = Some(e);
                        }
                    }
                    Response::Missing { hash } => {
                        if first_err.is_none() {
                            first_err = Some(io::Error::other(format!(
                                "the server lacks object {}",
                                hash.short()
                            )));
                        }
                    }
                    Response::Done => break,
                    Response::Err { msg } => return Err(io::Error::other(msg)),
                    o => return Err(unexpected(o)),
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn get_one(&mut self, h: &Hash) -> io::Result<Vec<u8>> {
        let mut out = None;
        self.get_all(&[*h], &mut |_, d| {
            out = Some(d);
            Ok(())
        })?;
        out.ok_or_else(|| io::Error::other("no object"))
    }

    /// Commit; Ok(Ok(version)) or Ok(Err((head, trashed))) when the head moved.
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &mut self,
        project: &str,
        expected: Option<Hash>,
        kind: &str,
        host: &str,
        message: &str,
        settles: Option<String>,
        manifest: &[u8],
    ) -> io::Result<Result<Hash, (Option<Hash>, bool)>> {
        let req = Request::Commit {
            project: project.into(),
            expected,
            kind: kind.into(),
            host: host.into(),
            message: message.into(),
            settles,
        };
        match self.call(&req, manifest)? {
            Response::Committed { version, .. } => Ok(Ok(version)),
            Response::Moved { head, trashed } => Ok(Err((head, trashed))),
            o => Err(unexpected(o)),
        }
    }

    pub fn keep(
        &mut self,
        project: &str,
        base: Option<Hash>,
        host: &str,
        manifest: &[u8],
    ) -> io::Result<Hash> {
        match self.call(
            &Request::Keep {
                project: project.into(),
                base,
                host: host.into(),
            },
            manifest,
        )? {
            Response::Committed { version, .. } => Ok(version),
            o => Err(unexpected(o)),
        }
    }

    pub fn settle(&mut self, project: &str, host: &str) -> io::Result<()> {
        self.call(
            &Request::Settle {
                project: project.into(),
                host: host.into(),
            },
            &[],
        )
        .map(|_| ())
    }

    pub fn trash(
        &mut self,
        project: &str,
        expected: Option<Hash>,
        host: &str,
    ) -> io::Result<Result<(), (Option<Hash>, bool)>> {
        match self.call(
            &Request::Trash {
                project: project.into(),
                expected,
                host: host.into(),
            },
            &[],
        )? {
            Response::Committed { .. } => Ok(Ok(())),
            Response::Moved { head, trashed } => Ok(Err((head, trashed))),
            o => Err(unexpected(o)),
        }
    }

    pub fn lock(
        &mut self,
        project: &str,
        host: &str,
        app: &str,
        ttl: i64,
    ) -> io::Result<(Lock, Option<Lock>)> {
        match self.call(
            &Request::Lock {
                project: project.into(),
                host: host.into(),
                app: app.into(),
                ttl,
            },
            &[],
        )? {
            Response::Locked { lock, previous } => Ok((lock, previous)),
            o => Err(unexpected(o)),
        }
    }

    pub fn unlock(&mut self, project: &str, host: &str) -> io::Result<()> {
        self.call(
            &Request::Unlock {
                project: project.into(),
                host: host.into(),
            },
            &[],
        )
        .map(|_| ())
    }

    pub fn du(&mut self) -> io::Result<DuInfo> {
        match self.call(&Request::Du, &[])? {
            Response::Du { info } => Ok(info),
            o => Err(unexpected(o)),
        }
    }

    pub fn prune(&mut self, dry: bool) -> io::Result<(u64, u64)> {
        match self.call(&Request::Prune { dry }, &[])? {
            Response::Pruned { versions, kept } => Ok((versions, kept)),
            o => Err(unexpected(o)),
        }
    }

    pub fn gc(&mut self, dry: bool) -> io::Result<(u64, u64)> {
        match self.call(&Request::Gc { dry }, &[])? {
            Response::Collected { objects, bytes } => Ok((objects, bytes)),
            o => Err(unexpected(o)),
        }
    }

    /// Start watching: the heads now. Then call `next_event`.
    pub fn watch(&mut self) -> io::Result<Vec<Head>> {
        self.send(&Request::Watch, &[])?;
        match self.recv()?.0 {
            Response::Heads { projects } => Ok(projects),
            o => Err(unexpected(o)),
        }
    }

    /// The next change while watching (heartbeats are skipped).
    pub fn next_event(&mut self) -> io::Result<Head> {
        loop {
            match self.recv()?.0 {
                Response::Event { head } => return Ok(head),
                Response::Ok => continue,
                o => return Err(unexpected(o)),
            }
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = write_frame(&mut self.w, &Request::Bye, &[]);
        let _ = self.w.flush();
        if let Some(mut c) = self.child.take() {
            // Closing stdin ends the server; reap without waiting forever.
            drop(std::mem::replace(
                &mut self.w,
                BufWriter::new(Box::new(io::sink())),
            ));
            for _ in 0..50 {
                if let Ok(Some(_)) = c.try_wait() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn unexpected(r: Response) -> io::Error {
    io::Error::other(format!("unexpected answer from the server: {r:?}"))
}
