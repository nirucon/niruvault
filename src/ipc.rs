//! Talking to the agent: `$XDG_RUNTIME_DIR/niruvault/agent.sock`, one JSON
//! object per line each way (docs/DESIGN.md, "Socket protocol").

use crate::engine::View;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub fn socket_path() -> PathBuf {
    crate::util::runtime_dir().join("agent.sock")
}

pub fn bar_path() -> PathBuf {
    crate::util::runtime_dir().join("bar.json")
}

pub fn connect() -> io::Result<UnixStream> {
    UnixStream::connect(socket_path())
}

/// Whether an agent answers.
pub fn agent_running() -> bool {
    request(&json!({"cmd": "ping"}), Duration::from_secs(2)).is_ok()
}

/// One request, one answer. An answer with `"ok": false` is an error.
pub fn request(req: &Value, timeout: Duration) -> io::Result<Value> {
    let mut s = connect()?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_vec(req).map_err(io::Error::other)?;
    line.push(b'\n');
    s.write_all(&line)?;
    let mut r = BufReader::new(s);
    let mut answer = String::new();
    r.read_line(&mut answer).map_err(|e| {
        if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "the agent is busy (still working on it)",
            )
        } else {
            e
        }
    })?;
    let v: Value =
        serde_json::from_str(answer.trim()).map_err(|e| io::Error::other(format!("agent: {e}")))?;
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(io::Error::other(
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("failed")
                .to_string(),
        ));
    }
    Ok(v)
}

/// The agent's picture, or the bar file's when the agent is busy.
pub fn status() -> io::Result<View> {
    let v = request(&json!({"cmd": "status"}), Duration::from_secs(3))?;
    serde_json::from_value(v.get("state").cloned().unwrap_or(Value::Null)).map_err(io::Error::other)
}

/// A live feed of the agent's picture, for the window.
pub struct Feed {
    s: UnixStream,
    buf: Vec<u8>,
}

impl Feed {
    pub fn open() -> io::Result<(Feed, View)> {
        let mut s = connect()?;
        s.write_all(b"{\"cmd\":\"subscribe\"}\n")?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut first = Vec::new();
        let mut b = [0u8; 1];
        loop {
            let n = s.read(&mut b)?;
            if n == 0 {
                return Err(io::Error::other("the agent closed the feed"));
            }
            if b[0] == b'\n' {
                break;
            }
            first.push(b[0]);
        }
        let v: Value = serde_json::from_slice(&first).map_err(io::Error::other)?;
        let view = serde_json::from_value(v.get("state").cloned().unwrap_or(Value::Null))
            .map_err(io::Error::other)?;
        s.set_nonblocking(true)?;
        Ok((Feed { s, buf: Vec::new() }, view))
    }

    pub fn fd(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.s.as_raw_fd()
    }

    /// The newest picture that arrived, if any. Err: the agent went away.
    pub fn poll(&mut self) -> io::Result<Option<View>> {
        let mut tmp = [0u8; 65536];
        loop {
            match self.s.read(&mut tmp) {
                Ok(0) => return Err(io::Error::other("the agent stopped")),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let mut newest = None;
        while let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                if let Some(st) = v.get("state") {
                    if let Ok(view) = serde_json::from_value::<View>(st.clone()) {
                        newest = Some(view);
                    }
                }
            }
        }
        Ok(newest)
    }
}
