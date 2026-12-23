//! Streaming content hashes. The default is XXH3-128, which ASC MHL supports,
//! so MHL export can reuse the transfer hash.

use std::io;
use std::path::Path;
use std::sync::mpsc::sync_channel;

use gannet_sys::aligned::AlignedBuf;
use gannet_sys::direct::DirectFile;

/// Read all of the file at `path` in blocks of `block` bytes, from the disk
/// and not from this PC's cache where the platform allows it, and return its
/// length. `each` gets every block and can end it with an error.
pub fn read_from_disk(
    path: &Path,
    block: usize,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let file = DirectFile::open_read(path)?;
    let mut buf = AlignedBuf::new(block);
    let mut len = 0u64;
    loop {
        let n = file.read_at(&mut buf, len)?;
        len += n as u64;
        each(buf.as_slice())?;
        if n < buf.capacity() {
            return Ok(len);
        }
    }
}

/// As [`read_from_disk`], but the next block is read while `each` has one:
/// a slow hash does not keep the disk waiting.
pub fn read_ahead(
    path: &Path,
    block: usize,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let file = DirectFile::open_read(path)?;
    let mut buf = AlignedBuf::new(block);
    let first = file.read_at(&mut buf, 0)?;
    if first < buf.capacity() {
        // Most files: not worth a thread.
        each(buf.as_slice())?;
        return Ok(first as u64);
    }
    let (filled, blocks) = sync_channel::<io::Result<AlignedBuf>>(1);
    let (empty, spare) = sync_channel(2);
    std::thread::scope(move |s| {
        s.spawn(move || {
            let mut at = first as u64;
            // Ends with the file, or when nobody wants more of it.
            while let Ok(mut buf) = spare.recv() {
                let read = file.read_at(&mut buf, at);
                let last = !matches!(read, Ok(n) if n == buf.capacity());
                at += *read.as_ref().unwrap_or(&0) as u64;
                if filled.send(read.map(|_| buf)).is_err() || last {
                    return;
                }
            }
        });
        let _ = empty.send(AlignedBuf::new(block));
        let mut len = 0;
        loop {
            len += buf.len() as u64;
            each(buf.as_slice())?;
            let last = buf.len() < buf.capacity();
            let _ = empty.send(buf);
            if last {
                return Ok(len);
            }
            buf = (blocks.recv()).map_err(|_| io::Error::other("reading ended early"))??;
        }
    })
}

/// A 128-bit content digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 16]);

/// Incremental XXH3-128 hasher.
#[derive(Clone)]
pub struct Hasher(xxhash_rust::xxh3::Xxh3);

impl std::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hasher(xxh3-128)")
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self(xxhash_rust::xxh3::Xxh3::new())
    }
}

impl Hasher {
    /// Feed more bytes.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Finish and return the digest.
    pub fn finish(&self) -> Digest {
        Digest(self.0.digest128().to_be_bytes())
    }

    /// Hash a whole buffer.
    pub fn digest(data: &[u8]) -> Digest {
        let mut h = Self::default();
        h.update(data);
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_read_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        for len in [0, 1, 4096, 8192, 10_000, 16_384, 50_000] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &data).unwrap();
            let mut got = Vec::new();
            let read = read_from_disk(&path, 8192, |b| {
                got.extend_from_slice(b);
                Ok(())
            });
            assert_eq!((read.unwrap(), &got), (len as u64, &data));
            let mut got = Vec::new();
            let read = read_ahead(&path, 8192, |b| {
                got.extend_from_slice(b);
                Ok(())
            });
            assert_eq!((read.unwrap(), got), (len as u64, data));
        }
        let mut blocks = 0;
        let stop = read_ahead(&path, 4096, |_| {
            blocks += 1;
            if blocks == 3 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
        assert_eq!(stop.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let stop = read_from_disk(&path, 4096, |_| Err(io::ErrorKind::Interrupted.into()));
        assert_eq!(stop.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn streaming_matches_one_shot() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut h = Hasher::default();
        for chunk in data.chunks(777) {
            h.update(chunk);
        }
        assert_eq!(h.finish(), Hasher::digest(&data));
        assert_ne!(Hasher::digest(b"a"), Hasher::digest(b"b"));
    }
}
