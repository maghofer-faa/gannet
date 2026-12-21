//! Streaming content hashes. The default is XXH3-128, which ASC MHL supports,
//! so MHL export can reuse the transfer hash.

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
