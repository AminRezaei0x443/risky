//! Randomness given to the guest through `getrandom` and `AT_RANDOM`.
//!
//! [`LinuxLike`](crate::LinuxLike) takes its random bytes from an
//! [`Entropy`] source. The default, [`Zeros`], returns zero bytes, so runs
//! are reproducible but the guest's stack canaries and hash seeds are
//! predictable. [`OsEntropy`] reads the host's random number generator, and
//! [`Seeded`] gives a reproducible stream that is not all zeros.
//!
//! ```
//! use risky_syscall::LinuxLike;
//! use risky_syscall::entropy::{Entropy, OsEntropy, Seeded};
//!
//! let mut handler = LinuxLike::new().with_entropy(OsEntropy);
//!
//! // The same seed gives the same bytes.
//! let (mut a, mut b) = (Seeded::new(7), Seeded::new(7));
//! let (mut x, mut y) = ([0u8; 32], [0u8; 32]);
//! a.fill(&mut x);
//! b.fill(&mut y);
//! assert_eq!(x, y);
//! ```

/// A source of random bytes for the guest.
pub trait Entropy: Send {
    /// Fill `buf` with random bytes.
    fn fill(&mut self, buf: &mut [u8]);
}

impl<E: Entropy + ?Sized> Entropy for Box<E> {
    fn fill(&mut self, buf: &mut [u8]) {
        (**self).fill(buf);
    }
}

/// Every byte is zero. Runs are reproducible, and the guest's randomness
/// is fully predictable. This is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Zeros;

impl Entropy for Zeros {
    fn fill(&mut self, buf: &mut [u8]) {
        buf.fill(0);
    }
}

/// The host operating system's random number generator (`getrandom(2)` on
/// Linux, the platform equivalent elsewhere), through the
/// [`getrandom`](https://crates.io/crates/getrandom) crate.
///
/// # Panics
///
/// [`fill`](Entropy::fill) panics if the host generator fails, which on
/// supported platforms happens only if it is unavailable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsEntropy;

impl Entropy for OsEntropy {
    fn fill(&mut self, buf: &mut [u8]) {
        getrandom::getrandom(buf).expect("host random number generator failed");
    }
}

/// A reproducible stream determined by a 64-bit seed.
///
/// It uses SplitMix64, which is fast and well distributed but not
/// cryptographically secure: anyone who sees some output can predict the
/// rest. Use it to test guests that need non-zero randomness without
/// giving up reproducibility, and [`OsEntropy`] when the guest relies on
/// its randomness being secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seeded {
    state: u64,
}

impl Seeded {
    /// A stream that starts from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Entropy for Seeded {
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_streams_depend_only_on_the_seed() {
        let mut a = Seeded::new(1);
        let mut b = Seeded::new(1);
        let mut c = Seeded::new(2);
        let (mut x, mut y, mut z) = ([0u8; 20], [0u8; 20], [0u8; 20]);
        a.fill(&mut x);
        b.fill(&mut y[..7]);
        b.fill(&mut y[7..]);
        c.fill(&mut z);
        // Whole 8-byte words: chunked fills only match on word boundaries.
        assert_eq!(x[..7], y[..7]);
        assert_ne!(x, z);
        assert_ne!(x, [0; 20]);
    }

    #[test]
    fn os_entropy_is_not_constant() {
        let (mut x, mut y) = ([0u8; 32], [0u8; 32]);
        OsEntropy.fill(&mut x);
        OsEntropy.fill(&mut y);
        assert_ne!(x, y);
    }

    #[test]
    fn zeros_are_zeros() {
        let mut x = [1u8; 9];
        Zeros.fill(&mut x);
        assert_eq!(x, [0; 9]);
    }
}
