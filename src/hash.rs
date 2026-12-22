//! BLAKE3 hashes as 32 bytes, written as 64 lower-case hex digits.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Hash(pub [u8; 32]);

/// The size of a chunk: files are cut in pieces of this many bytes.
pub const CHUNK: usize = 4 << 20;

impl Hash {
    pub fn of(data: &[u8]) -> Self {
        Hash(*blake3::hash(data).as_bytes())
    }

    pub fn hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
            s.push(char::from_digit((b & 15) as u32, 16).unwrap_or('0'));
        }
        s
    }

    /// The first ten digits, for people.
    pub fn short(&self) -> String {
        self.hex()[..10].to_string()
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        let bytes = s.as_bytes();
        for (i, o) in out.iter_mut().enumerate() {
            let hi = (bytes[2 * i] as char).to_digit(16)?;
            let lo = (bytes[2 * i + 1] as char).to_digit(16)?;
            *o = (hi * 16 + lo) as u8;
        }
        Some(Hash(out))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.short())
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl Serialize for Hash {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Hash::parse(&s).ok_or_else(|| serde::de::Error::custom("bad hash"))
    }
}

/// Hashes a stream as a whole and per chunk in one pass.
pub struct Hasher {
    whole: blake3::Hasher,
    chunk: blake3::Hasher,
    in_chunk: usize,
    pub chunks: Vec<Hash>,
    pub size: u64,
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    pub fn new() -> Self {
        Self {
            whole: blake3::Hasher::new(),
            chunk: blake3::Hasher::new(),
            in_chunk: 0,
            chunks: Vec::new(),
            size: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.whole.update(data);
        self.size += data.len() as u64;
        while !data.is_empty() {
            let take = (CHUNK - self.in_chunk).min(data.len());
            self.chunk.update(&data[..take]);
            self.in_chunk += take;
            data = &data[take..];
            if self.in_chunk == CHUNK {
                self.chunks.push(Hash(*self.chunk.finalize().as_bytes()));
                self.chunk = blake3::Hasher::new();
                self.in_chunk = 0;
            }
        }
    }

    /// The file hash and its chunks. A file of at most one chunk has no
    /// chunk list: its one chunk is the file hash. An empty file has the
    /// hash of nothing and no chunks.
    pub fn finish(mut self) -> (Hash, Vec<Hash>) {
        if self.in_chunk > 0 {
            self.chunks.push(Hash(*self.chunk.finalize().as_bytes()));
        }
        let whole = Hash(*self.whole.finalize().as_bytes());
        if self.chunks.len() <= 1 {
            (whole, Vec::new())
        } else {
            (whole, self.chunks)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let h = Hash::of(b"niruvault");
        assert_eq!(Hash::parse(&h.hex()), Some(h));
        assert_eq!(h.short().len(), 10);
        assert!(Hash::parse("zz").is_none());
    }

    #[test]
    fn a_small_file_is_its_own_chunk() {
        let mut h = Hasher::new();
        h.update(b"hello");
        let (whole, chunks) = h.finish();
        assert_eq!(whole, Hash::of(b"hello"));
        assert!(chunks.is_empty());
    }

    #[test]
    fn chunks_cut_at_the_chunk_size_in_any_write_pattern() {
        let data: Vec<u8> = (0..(CHUNK * 2 + 77))
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let mut a = Hasher::new();
        a.update(&data);
        let mut b = Hasher::new();
        for piece in data.chunks(65_537) {
            b.update(piece);
        }
        let (wa, ca) = a.finish();
        let (wb, cb) = b.finish();
        assert_eq!(wa, wb);
        assert_eq!(ca, cb);
        assert_eq!(ca.len(), 3);
        assert_eq!(ca[0], Hash::of(&data[..CHUNK]));
        assert_eq!(ca[2], Hash::of(&data[CHUNK * 2..]));
        assert_eq!(wa, Hash::of(&data));
    }
}
