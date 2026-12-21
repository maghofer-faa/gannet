//! Heap buffers aligned for unbuffered I/O.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;

/// Alignment used for all unbuffered I/O: buffer addresses, file offsets and
/// transfer sizes are multiples of this. 4 KiB covers 512-byte, 512e and 4Kn
/// drives on every supported OS.
pub const ALIGN: usize = 4096;

/// Round `n` up to a multiple of [`ALIGN`].
pub const fn align_up(n: usize) -> usize {
    n.div_ceil(ALIGN) * ALIGN
}

/// A zero-initialised, [`ALIGN`]-aligned heap buffer whose capacity is a
/// multiple of [`ALIGN`]. `len` tracks how many bytes are meaningful.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
    len: usize,
}

// SAFETY: AlignedBuf owns its allocation exclusively, like Vec<u8>.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared references only allow reading the bytes.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// Allocate a buffer of at least `cap` bytes (rounded up to [`ALIGN`]).
    ///
    /// # Panics
    /// If `cap` is zero or the allocation fails.
    pub fn new(cap: usize) -> Self {
        assert!(cap > 0, "AlignedBuf capacity must be non-zero");
        let cap = align_up(cap);
        let layout = Self::layout(cap);
        // SAFETY: layout has non-zero size (cap > 0) and a valid power-of-two
        // alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        Self { ptr, cap, len: 0 }
    }

    fn layout(cap: usize) -> Layout {
        Layout::from_size_align(cap, ALIGN).expect("valid layout")
    }

    /// Total capacity in bytes (a multiple of [`ALIGN`]).
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Number of meaningful bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no bytes are meaningful.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Set the number of meaningful bytes.
    ///
    /// # Panics
    /// If `len` exceeds the capacity.
    pub fn set_len(&mut self, len: usize) {
        assert!(len <= self.cap, "len {len} exceeds capacity {}", self.cap);
        self.len = len;
    }

    /// Meaningful bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.full()[..self.len]
    }

    /// The whole capacity, for reading into or filling.
    pub fn full(&self) -> &[u8] {
        // SAFETY: ptr is valid for cap initialised (zeroed) bytes for the
        // lifetime of self.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.cap) }
    }

    /// The whole capacity, mutable.
    pub fn full_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `full`, and &mut self guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.cap) }
    }

    /// Append bytes from `src`; returns how many fit.
    pub fn extend_from(&mut self, src: &[u8]) -> usize {
        let n = src.len().min(self.cap - self.len);
        let start = self.len;
        self.full_mut()[start..start + n].copy_from_slice(&src[..n]);
        self.len += n;
        n
    }

    /// Zero the bytes between `len` and the next [`ALIGN`] boundary and return
    /// that aligned length (the size to hand to an unbuffered write).
    pub fn pad_to_align(&mut self) -> usize {
        let padded = align_up(self.len);
        let len = self.len;
        self.full_mut()[len..padded].fill(0);
        padded
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: ptr was allocated in `new` with exactly this layout.
        unsafe { dealloc(self.ptr.as_ptr(), Self::layout(self.cap)) }
    }
}

impl std::fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlignedBuf")
            .field("cap", &self.cap)
            .field("len", &self.len)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_and_capacity() {
        for cap in [1, 4095, 4096, 4097, 1 << 20] {
            let b = AlignedBuf::new(cap);
            assert_eq!(b.full().as_ptr() as usize % ALIGN, 0);
            assert_eq!(b.capacity() % ALIGN, 0);
            assert!(b.capacity() >= cap);
            assert!(b.full().iter().all(|&x| x == 0));
        }
    }

    #[test]
    fn extend_and_pad() {
        let mut b = AlignedBuf::new(8192);
        assert_eq!(b.extend_from(&[7; 5000]), 5000);
        assert_eq!(b.pad_to_align(), 8192);
        assert_eq!(b.len(), 5000);
        assert!(b.full()[5000..].iter().all(|&x| x == 0));
        assert_eq!(b.extend_from(&[1; 10_000]), 3192);
        assert_eq!(b.len(), 8192);
    }
}

#[cfg(feature = "compio")]
mod compio_impl {
    use std::mem::MaybeUninit;

    use compio_buf::{IoBuf, IoBufMut, SetLen};

    use super::AlignedBuf;

    impl IoBuf for AlignedBuf {
        fn as_init(&self) -> &[u8] {
            self.as_slice()
        }
    }

    impl SetLen for AlignedBuf {
        unsafe fn set_len(&mut self, len: usize) {
            // The whole capacity is always initialised (zeroed on allocation),
            // so only the bound needs checking.
            AlignedBuf::set_len(self, len);
        }
    }

    impl IoBufMut for AlignedBuf {
        fn as_uninit(&mut self) -> &mut [MaybeUninit<u8>] {
            let full = self.full_mut();
            // SAFETY: MaybeUninit<u8> has the same layout as u8, and every
            // byte is initialised, so viewing it as possibly-uninitialised is
            // sound; writes through the view keep it initialised.
            unsafe { std::slice::from_raw_parts_mut(full.as_mut_ptr().cast(), full.len()) }
        }
    }
}
