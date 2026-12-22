//! `niruvault serve`: answers one client over standard input and output.

use crate::proto::{read_frame, write_frame, Request, Response, PROTOCOL};
use crate::store::{CommitResult, Store};
use crate::util::now;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

pub fn serve(store_path: &Path) -> io::Result<()> {
    let store = Store::open(store_path)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    // Fault injection for the tests: end after this many bytes in or out.
    let limit = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    };
    let mut r = Limited {
        inner: stdin.lock(),
        left: limit("NIRUVAULT_FAULT_READ"),
    };
    let mut w = Limited {
        inner: stdout.lock(),
        left: limit("NIRUVAULT_FAULT_WRITE"),
    };
    let mut br = BufReader::with_capacity(1 << 20, &mut r);
    let mut bw = BufWriter::with_capacity(1 << 20, &mut w);
    let res = serve_on(&store, &mut br, &mut bw, Some(0));
    drop(bw);
    res
}

struct Limited<T> {
    inner: T,
    left: u64,
}

impl<T: Read> Read for Limited<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            std::process::exit(3);
        }
        let n = (buf.len() as u64).min(self.left) as usize;
        let got = self.inner.read(&mut buf[..n])?;
        self.left -= got as u64;
        Ok(got)
    }
}

impl<T: Write> Write for Limited<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            let _ = self.inner.flush();
            std::process::exit(3);
        }
        let n = (buf.len() as u64).min(self.left) as usize;
        let got = self.inner.write(&buf[..n])?;
        self.left -= got as u64;
        Ok(got)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn err(e: impl ToString) -> Response {
    Response::Err { msg: e.to_string() }
}

/// The request loop. `input_fd` is polled while watching (None in tests:
/// the watch then ends after the first heads).
pub fn serve_on<R: Read, W: Write>(
    store: &Store,
    r: &mut R,
    w: &mut W,
    input_fd: Option<i32>,
) -> io::Result<()> {
    loop {
        let Some((req, data)) = read_frame::<_, Request>(r)? else {
            return Ok(());
        };
        let resp = match req {
            Request::Hello { protocol, .. } => {
                if protocol != PROTOCOL {
                    err(format!(
                        "protocol {protocol} is not {PROTOCOL}: update NIRUVAULT on both sides"
                    ))
                } else {
                    Response::Hello {
                        protocol: PROTOCOL,
                        version: env!("CARGO_PKG_VERSION").into(),
                        host: crate::util::hostname(),
                        time: now(),
                    }
                }
            }
            Request::Heads => Response::Heads {
                projects: store.heads(),
            },
            Request::Log { project } => Response::Log {
                entries: store.read_log(&project),
            },
            Request::Get { hashes } => {
                for h in hashes {
                    match store.get(&h) {
                        Ok(d) => write_frame(w, &Response::Object { hash: h }, &d)?,
                        Err(_) => write_frame(w, &Response::Missing { hash: h }, &[])?,
                    }
                }
                Response::Done
            }
            Request::Have { hashes } => Response::Lacking {
                hashes: hashes.into_iter().filter(|h| !store.has(h)).collect(),
            },
            Request::Put { hash } => match store.put(&hash, &data) {
                Ok(()) => Response::Ok,
                Err(e) => err(e),
            },
            Request::Commit {
                project,
                expected,
                kind,
                host,
                message,
                settles,
            } => match store.commit(&project, expected, &kind, &host, &message, settles, &data) {
                Ok(CommitResult::Done(seq, version)) => Response::Committed { seq, version },
                Ok(CommitResult::Moved(head, trashed)) => Response::Moved { head, trashed },
                Err(e) => err(e),
            },
            Request::Keep {
                project,
                base,
                host,
            } => match store.keep(&project, base, &host, &data) {
                Ok((seq, version)) => Response::Committed { seq, version },
                Err(e) => err(e),
            },
            Request::Settle { project, host } => match store.settle(&project, &host) {
                Ok(_) => Response::Ok,
                Err(e) => err(e),
            },
            Request::Lock {
                project,
                host,
                app,
                ttl,
            } => match store.set_lock(&project, &host, &app, ttl) {
                Ok((lock, previous)) => Response::Locked { lock, previous },
                Err(e) => err(e),
            },
            Request::Unlock { project, host } => match store.unlock(&project, &host) {
                Ok(()) => Response::Ok,
                Err(e) => err(e),
            },
            Request::Trash {
                project,
                expected,
                host,
            } => match store.trash(&project, expected, &host) {
                Ok(CommitResult::Done(seq, version)) => Response::Committed { seq, version },
                Ok(CommitResult::Moved(head, trashed)) => Response::Moved { head, trashed },
                Err(e) => err(e),
            },
            Request::Watch => {
                write_frame(
                    w,
                    &Response::Heads {
                        projects: store.heads(),
                    },
                    &[],
                )?;
                w.flush()?;
                match input_fd {
                    Some(fd) => return watch(store, w, fd),
                    None => continue,
                }
            }
            Request::Prune { dry } => match store.prune(dry) {
                Ok((versions, kept)) => Response::Pruned { versions, kept },
                Err(e) => err(e),
            },
            Request::Gc { dry } => match store.gc(dry) {
                Ok((objects, bytes)) => Response::Collected { objects, bytes },
                Err(e) => err(e),
            },
            Request::Du => match store.du() {
                Ok(info) => Response::Du { info },
                Err(e) => err(e),
            },
            Request::Bye => {
                write_frame(w, &Response::Ok, &[])?;
                w.flush()?;
                return Ok(());
            }
        };
        write_frame(w, &resp, &[])?;
        w.flush()?;
    }
}

const IN_MASK: u32 = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_CREATE;

/// Send an `Event` whenever a project's log or lock changes, until the
/// client closes its side. A heartbeat every ten minutes finds a vanished
/// client.
fn watch<W: Write>(store: &Store, w: &mut W, input_fd: i32) -> io::Result<()> {
    // SAFETY: plain syscalls; results checked.
    let ifd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if ifd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ifd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(ifd) };
    let mut wds: HashMap<i32, String> = HashMap::new();
    let projects = store.root.join("projects");
    let add = |path: &Path, wds: &mut HashMap<i32, String>, key: String| {
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap_or_default();
        // SAFETY: valid fd and NUL-terminated path.
        let wd = unsafe {
            libc::inotify_add_watch(ifd.as_raw_fd(), c.as_ptr(), IN_MASK | libc::IN_ONLYDIR)
        };
        if wd >= 0 {
            wds.insert(wd, key);
        }
    };
    add(&projects, &mut wds, String::new());
    if let Ok(rd) = std::fs::read_dir(&projects) {
        for e in rd.flatten() {
            add(
                &e.path(),
                &mut wds,
                e.file_name().to_string_lossy().to_string(),
            );
        }
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: ifd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: input_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: valid pollfd array.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 600_000) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            write_frame(w, &Response::Ok, &[])?;
            w.flush()?;
            continue;
        }
        if fds[1].revents != 0 {
            // The client spoke (Bye) or left: the watch ends.
            return Ok(());
        }
        // Let a burst settle, then read everything.
        std::thread::sleep(std::time::Duration::from_millis(80));
        let mut changed: BTreeSet<String> = BTreeSet::new();
        loop {
            // SAFETY: buffer is valid for its length.
            let got = unsafe { libc::read(ifd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if got <= 0 {
                break;
            }
            let mut off = 0usize;
            while off + 16 <= got as usize {
                let wd = i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]));
                let mask = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap_or([0; 4]));
                let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap_or([0; 4]))
                    as usize;
                let name = String::from_utf8_lossy(&buf[off + 16..off + 16 + len])
                    .trim_end_matches('\0')
                    .to_string();
                off += 16 + len;
                match wds.get(&wd).cloned() {
                    Some(k) if k.is_empty() => {
                        if mask & libc::IN_ISDIR != 0 && !name.is_empty() {
                            add(&projects.join(&name), &mut wds, name.clone());
                            changed.insert(name);
                        }
                    }
                    Some(k) => {
                        changed.insert(k);
                    }
                    None => {}
                }
            }
        }
        for key in changed {
            if let Some(name) = store.name_of_key(&key) {
                if store.root.join("projects").join(&key).join("log").exists() {
                    write_frame(
                        w,
                        &Response::Event {
                            head: store.head(&name),
                        },
                        &[],
                    )?;
                }
            }
        }
        w.flush()?;
    }
}
