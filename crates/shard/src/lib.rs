//! SifrDB's sharding logic (roadmap 4.5, ADR 0005): which core owns a key, and what a command is.
//!
//! - [`KeyHasher`]: a seeded 64-bit hash of a key (the wyhash v4 construction: folded 64×64→128 multiplies over 8-byte
//!   reads). One seed per boot, shared by every core, so every core routes a key the same way; the seed keeps
//!   clients from choosing keys that collide (hash flooding needs the seed).
//! - [`owner`]: the core that owns a hash, by multiply-shift reduction of bits 24..56 of the hash to the core count
//!   (no division). Those bits are not the ones a per-core `hashbrown` table uses: its bucket index takes the low bits
//!   and its control byte the top 7, so the keys one core owns still spread over its whole table.
//! - [`command`]: the command table (case-insensitive name lookup, Redis arity, key positions, subcommands) and the
//!   exact error texts Redis replies with.
//!
//! `no_std`, no allocation, no `unsafe`.

#![no_std]

pub mod command;

pub use command::{Cmd, CmdError, ErrText, Route, Spec, lookup};

const P0: u64 = 0xa076_1d64_78bd_642f;
const P1: u64 = 0xe703_7ed1_a0b4_28db;
const P2: u64 = 0x8ebc_6af0_9c88_c6e3;
const P3: u64 = 0x5899_65cc_7537_4cc3;

/// 64×64 → 128-bit multiply, both halves folded together.
#[inline(always)]
fn mix(a: u64, b: u64) -> u64 {
    let r = u128::from(a) * u128::from(b);
    (r as u64) ^ ((r >> 64) as u64)
}

/// 64×64 → 128-bit multiply: (low, high).
#[inline(always)]
fn mum(a: u64, b: u64) -> (u64, u64) {
    let r = u128::from(a) * u128::from(b);
    (r as u64, (r >> 64) as u64)
}

#[inline(always)]
fn r8(k: &[u8], i: usize) -> u64 {
    let mut b = [0; 8];
    b.copy_from_slice(&k[i..i + 8]);
    u64::from_le_bytes(b)
}

#[inline(always)]
fn r4(k: &[u8], i: usize) -> u64 {
    let mut b = [0; 4];
    b.copy_from_slice(&k[i..i + 4]);
    u64::from(u32::from_le_bytes(b))
}

/// The key hash of one boot: build it once from the boot's seed and share it (it is `Copy`, 8 bytes).
///
/// Also part of an on-disk format: `crates/sstable`'s bloom filters store their seed and probe with this hash, so a
/// change to the function needs a new SSTable format version (pinned by `crates/sstable`'s known-vector tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyHasher {
    /// The seed, pre-mixed (wyhash's per-seed setup).
    seed: u64,
}

impl KeyHasher {
    pub const fn new(seed: u64) -> KeyHasher {
        let r = (seed ^ P0) as u128 * P1 as u128;
        KeyHasher { seed: seed ^ ((r as u64) ^ ((r >> 64) as u64)) }
    }

    /// The hash of `key`.
    #[inline]
    pub fn hash(&self, key: &[u8]) -> u64 {
        let len = key.len();
        let mut seed = self.seed;
        let (a, b);
        if len <= 16 {
            if len >= 4 {
                let q = (len >> 3) << 2;
                a = (r4(key, 0) << 32) | r4(key, q);
                b = (r4(key, len - 4) << 32) | r4(key, len - 4 - q);
            } else if len > 0 {
                a = (u64::from(key[0]) << 16) | (u64::from(key[len >> 1]) << 8) | u64::from(key[len - 1]);
                b = 0;
            } else {
                a = 0;
                b = 0;
            }
        } else {
            let mut p = 0;
            let mut i = len;
            if i > 48 {
                let (mut s1, mut s2) = (seed, seed);
                while i > 48 {
                    seed = mix(r8(key, p) ^ P1, r8(key, p + 8) ^ seed);
                    s1 = mix(r8(key, p + 16) ^ P2, r8(key, p + 24) ^ s1);
                    s2 = mix(r8(key, p + 32) ^ P3, r8(key, p + 40) ^ s2);
                    p += 48;
                    i -= 48;
                }
                seed ^= s1 ^ s2;
            }
            while i > 16 {
                seed = mix(r8(key, p) ^ P1, r8(key, p + 8) ^ seed);
                p += 16;
                i -= 16;
            }
            a = r8(key, p + i - 16);
            b = r8(key, p + i - 8);
        }
        let (a, b) = mum(a ^ P1, b ^ seed);
        mix(a ^ P0 ^ len as u64, b ^ P1)
    }
}

/// The core (of `cores`, at least 1) that owns keys with hash `hash`: bits 24..56 of the hash scaled to `0..cores`
/// (module docs). Every core computes the same owner for the same hash and core count.
#[inline]
pub fn owner(hash: u64, cores: usize) -> usize {
    let mid = (hash >> 24) as u32;
    ((u64::from(mid) * cores as u64) >> 32) as usize
}

#[cfg(test)]
mod tests;
