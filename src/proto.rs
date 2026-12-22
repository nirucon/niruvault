//! The wire between a client and `niruvault serve`: frames of a JSON header
//! and optional bytes, over SSH's standard input and output (or a pipe).
//!
//! Frame: u32 LE header length, the JSON header, u64 LE data length, data.

use crate::hash::Hash;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const PROTOCOL: u32 = 1;
const MAX_HEADER: usize = 256 << 20;
const MAX_DATA: u64 = 1 << 30;

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, header: &T, data: &[u8]) -> io::Result<()> {
    let h = serde_json::to_vec(header).map_err(io::Error::other)?;
    w.write_all(&(h.len() as u32).to_le_bytes())?;
    w.write_all(&h)?;
    w.write_all(&(data.len() as u64).to_le_bytes())?;
    w.write_all(data)?;
    Ok(())
}

/// One frame, or None at a clean end of the stream.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(
    r: &mut R,
) -> io::Result<Option<(T, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame header too large",
        ));
    }
    let mut h = vec![0u8; n];
    r.read_exact(&mut h)?;
    let mut dl = [0u8; 8];
    r.read_exact(&mut dl)?;
    let d = u64::from_le_bytes(dl);
    if d > MAX_DATA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame data too large",
        ));
    }
    let mut data = vec![0u8; d as usize];
    r.read_exact(&mut data)?;
    let header = serde_json::from_slice(&h)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("frame: {e}")))?;
    Ok(Some((header, data)))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Hello {
        protocol: u32,
        host: String,
        version: String,
    },
    /// Every project with its head.
    Heads,
    Log {
        project: String,
    },
    /// Objects (chunks or manifests); answered with one `Object` frame per
    /// hash, then `Done`.
    Get {
        hashes: Vec<Hash>,
    },
    /// Which of these the server lacks.
    Have {
        hashes: Vec<Hash>,
    },
    /// One object; the data is the content.
    Put {
        hash: Hash,
    },
    /// A new version; the data is the manifest. `expected` is the head it
    /// was built on (None: the project must not exist or be trashed).
    Commit {
        project: String,
        expected: Option<Hash>,
        kind: String,
        host: String,
        #[serde(default)]
        message: String,
        /// For a resolve: the host whose conflict this settles.
        #[serde(default)]
        settles: Option<String>,
    },
    /// Keep this version beside the head (a conflict), data = manifest.
    Keep {
        project: String,
        base: Option<Hash>,
        host: String,
    },
    /// The conflict of `host` is settled without a new head.
    Settle {
        project: String,
        host: String,
    },
    Lock {
        project: String,
        host: String,
        app: String,
        ttl: i64,
    },
    Unlock {
        project: String,
        host: String,
    },
    /// Into the server's trash, if the head is still `expected`.
    Trash {
        project: String,
        expected: Option<Hash>,
        host: String,
    },
    /// Heads now, then an `Event` frame whenever a project changes.
    Watch,
    Prune {
        dry: bool,
    },
    Gc {
        dry: bool,
    },
    Du,
    Bye,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Lock {
    pub host: String,
    pub app: String,
    /// Server time, seconds.
    pub since: i64,
    pub expires: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct LogEntry {
    pub seq: u64,
    pub kind: String,
    #[serde(default)]
    pub v: Option<Hash>,
    #[serde(default)]
    pub parent: Option<Hash>,
    #[serde(default)]
    pub host: String,
    /// Server time, seconds.
    #[serde(default)]
    pub time: i64,
    /// The client's time, seconds (shown only).
    #[serde(default)]
    pub ctime: i64,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub msg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settles: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Conflict {
    pub host: String,
    pub v: Hash,
    pub base: Option<Hash>,
    pub time: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Head {
    pub project: String,
    pub head: Option<Hash>,
    /// The newest sequence number of the project's log.
    pub seq: u64,
    pub trashed: bool,
    pub host: String,
    pub time: i64,
    pub files: u64,
    pub bytes: u64,
    #[serde(default)]
    pub lock: Option<Lock>,
    #[serde(default)]
    pub conflicts: Vec<Conflict>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DuInfo {
    pub objects: u64,
    pub bytes: u64,
    pub projects: u64,
    pub versions: u64,
    pub free: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "r", rename_all = "kebab-case")]
pub enum Response {
    Hello {
        protocol: u32,
        version: String,
        host: String,
        time: i64,
    },
    Ok,
    Err {
        msg: String,
    },
    Heads {
        projects: Vec<Head>,
    },
    Log {
        entries: Vec<LogEntry>,
    },
    Object {
        hash: Hash,
    },
    Missing {
        hash: Hash,
    },
    Done,
    Lacking {
        hashes: Vec<Hash>,
    },
    Committed {
        seq: u64,
        version: Hash,
    },
    /// The head moved on (or the project is trashed/absent).
    Moved {
        head: Option<Hash>,
        trashed: bool,
    },
    Locked {
        lock: Lock,
        previous: Option<Lock>,
    },
    Event {
        head: Head,
    },
    Pruned {
        versions: u64,
        kept: u64,
    },
    Collected {
        objects: u64,
        bytes: u64,
    },
    Du {
        info: DuInfo,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_end_cleanly() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &Request::Put {
                hash: Hash::of(b"x"),
            },
            b"x",
        )
        .unwrap();
        write_frame(&mut buf, &Request::Heads, &[]).unwrap();
        let mut r = &buf[..];
        let (a, d): (Request, Vec<u8>) = read_frame(&mut r).unwrap().unwrap();
        assert_eq!(
            a,
            Request::Put {
                hash: Hash::of(b"x")
            }
        );
        assert_eq!(d, b"x");
        let (b, _): (Request, Vec<u8>) = read_frame(&mut r).unwrap().unwrap();
        assert_eq!(b, Request::Heads);
        assert!(read_frame::<_, Request>(&mut r).unwrap().is_none());
    }

    #[test]
    fn a_cut_frame_is_an_error_not_a_clean_end() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Request::Heads, b"abc").unwrap();
        buf.truncate(buf.len() - 1);
        assert!(read_frame::<_, Request>(&mut &buf[..]).is_err());
    }
}
