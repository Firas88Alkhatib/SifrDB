//! KVM's paravirtual clock (roadmap 8.2b, ADR 0013): the two structures the hypervisor writes into guest memory, as
//! byte decoders, and the arithmetic on them. No hardware access: the kernel does the CPUID, the MSR writes and the
//! volatile reads (`kernel/src/time/wall.rs`).
//!
//! Source: Linux `Documentation/virt/kvm/x86/msr.rst` (`MSR_KVM_WALL_CLOCK_NEW`, `MSR_KVM_SYSTEM_TIME_NEW`) and
//! `Documentation/virt/kvm/x86/cpuid.rst`; the arithmetic is `pvclock_scale_delta` and `__pvclock_read_cycles` of
//! `arch/x86/include/asm/pvclock.h`.
//!
//! Both structures start with a version the hypervisor makes odd while it writes: a reader takes the version, the
//! fields and the version again, and retries if it was odd or changed ([`stable`]).

use crate::NANOS_PER_SEC;

/// EBX, ECX, EDX of KVM's signature leaf, as bytes in that order.
pub const KVM_SIGNATURE: [u8; 12] = *b"KVMKVMKVM\0\0\0";
/// The first leaf a hypervisor's signature can be at, the step to the next candidate and the end of the range
/// (exclusive): Linux `cpuid_base_hypervisor`. With Hyper-V enlightenments on, QEMU puts KVM's leaves at 0x40000100.
pub const HYPERVISOR_LEAF_FIRST: u32 = 0x4000_0000;
pub const HYPERVISOR_LEAF_STEP: u32 = 0x100;
pub const HYPERVISOR_LEAF_END: u32 = 0x4001_0000;
/// `KVM_FEATURE_CLOCKSOURCE2`: bit 3 of EAX of the features leaf (signature leaf + 1). The clock MSRs below exist.
pub const KVM_FEATURE_CLOCKSOURCE2: u32 = 1 << 3;

/// `MSR_KVM_WALL_CLOCK_NEW`: written with the guest-physical address (4-byte aligned) of a [`WallClock`], which the
/// hypervisor fills before the WRMSR returns.
pub const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
/// `MSR_KVM_SYSTEM_TIME_NEW`: written with the guest-physical address of a [`VcpuTime`] with bit 0 set, it makes the
/// hypervisor keep that structure up to date for this vCPU (the structure must not cross a 4 KiB page, or nothing is
/// written and nothing reports it); written with 0, it stops that.
pub const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
/// Bit 0 of the value written to [`MSR_KVM_SYSTEM_TIME_NEW`]: enable.
pub const SYSTEM_TIME_ENABLE: u64 = 1;

/// The leaf of KVM's signature if the hypervisor is KVM and offers the clock MSRs above (`KVM_FEATURE_CLOCKSOURCE2`),
/// else `None`. `cpuid(leaf)` returns EAX, EBX, ECX, EDX of `leaf`; call this only when CPUID.1:ECX[31] says a
/// hypervisor is present (on bare metal these leaves return whatever the highest basic leaf does).
///
/// The choice is by CPUID alone, never by trying an MSR: KVM raises #GP on a clock MSR it hides, and QEMU's TCG
/// ignores the write and reads 0.
pub fn kvm_clock_leaf(mut cpuid: impl FnMut(u32) -> [u32; 4]) -> Option<u32> {
    let mut base = HYPERVISOR_LEAF_FIRST;
    while base < HYPERVISOR_LEAF_END {
        let [eax, ebx, ecx, edx] = cpuid(base);
        let mut signature = [0; 12];
        signature[0..4].copy_from_slice(&ebx.to_le_bytes());
        signature[4..8].copy_from_slice(&ecx.to_le_bytes());
        signature[8..12].copy_from_slice(&edx.to_le_bytes());
        if signature == KVM_SIGNATURE {
            // EAX is the highest leaf of this range; old hosts report 0, which the documentation says to read as
            // "the features leaf exists".
            let has_features = eax == 0 || eax > base;
            return (has_features && cpuid(base + 1)[0] & KVM_FEATURE_CLOCKSOURCE2 != 0).then_some(base);
        }
        base += HYPERVISOR_LEAF_STEP;
    }
    None
}

/// Whether a structure read between two readings of its version (`before`, `after`) is consistent: the hypervisor
/// was not writing it (an odd version) and did not write it meanwhile (a changed one).
pub const fn stable(before: u32, after: u32) -> bool {
    before & 1 == 0 && before == after
}

const fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

const fn u64_at(b: &[u8], at: usize) -> u64 {
    (u32_at(b, at) as u64) | ((u32_at(b, at + 4) as u64) << 32)
}

/// `struct pvclock_wall_clock`: the wall-clock time at which the guest's system time ([`VcpuTime`]) was 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    /// 0 while the hypervisor never wrote the structure.
    pub version: u32,
    /// Seconds since the Unix epoch.
    pub sec: u32,
    pub nsec: u32,
}

impl WallClock {
    pub const SIZE: usize = 12;

    /// The layout: version `u32` at 0, sec `u32` at 4, nsec `u32` at 8, little-endian.
    pub const fn decode(b: &[u8; WallClock::SIZE]) -> WallClock {
        WallClock { version: u32_at(b, 0), sec: u32_at(b, 4), nsec: u32_at(b, 8) }
    }

    /// Nanoseconds since the Unix epoch (always fits: 2^32 seconds are 4.3e18 ns).
    pub const fn unix_ns(self) -> u64 {
        self.sec as u64 * NANOS_PER_SEC + self.nsec as u64
    }
}

/// `struct pvclock_vcpu_time_info`: the guest's system time (nanoseconds since the VM started, as the hypervisor
/// counts them) at one TSC value of this vCPU, and how TSC ticks since then scale to nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcpuTime {
    /// 0 while the hypervisor never wrote the structure.
    pub version: u32,
    pub tsc_timestamp: u64,
    /// Nanoseconds at `tsc_timestamp`.
    pub system_time: u64,
    pub tsc_to_system_mul: u32,
    pub tsc_shift: i8,
    pub flags: u8,
}

impl VcpuTime {
    pub const SIZE: usize = 32;

    /// The layout: version `u32` at 0, padding at 4, tsc_timestamp `u64` at 8, system_time `u64` at 16,
    /// tsc_to_system_mul `u32` at 24, tsc_shift `i8` at 28, flags `u8` at 29, padding to 32; little-endian.
    pub const fn decode(b: &[u8; VcpuTime::SIZE]) -> VcpuTime {
        VcpuTime {
            version: u32_at(b, 0),
            tsc_timestamp: u64_at(b, 8),
            system_time: u64_at(b, 16),
            tsc_to_system_mul: u32_at(b, 24),
            tsc_shift: b[28] as i8,
            flags: b[29],
        }
    }

    /// Whether the hypervisor filled the structure: it leaves the version and the multiplier 0 when the activation
    /// failed (a structure across a page boundary, a clock it does not offer).
    pub const fn is_valid(&self) -> bool {
        self.version != 0 && self.tsc_to_system_mul != 0
    }

    /// The system time in nanoseconds at the TSC value `tsc` of the same vCPU:
    /// `system_time + (((tsc - tsc_timestamp) shifted by tsc_shift) * tsc_to_system_mul >> 32)`, the shift to the left
    /// when positive, to the right when negative (Linux `pvclock_scale_delta`).
    ///
    /// `None` instead of a wrong time: a `tsc` before `tsc_timestamp`, a shift outside -63..=31 (a hypervisor uses
    /// about -31..=31; up to 31 the product below is exact in 128 bits, where Linux's 64-bit shift would drop bits),
    /// or a result past `u64::MAX`.
    pub const fn system_ns(&self, tsc: u64) -> Option<u64> {
        let Some(delta) = tsc.checked_sub(self.tsc_timestamp) else { return None };
        let shifted = match self.tsc_shift {
            s @ 0..=31 => (delta as u128) << s,
            s @ -63..=-1 => (delta >> s.unsigned_abs()) as u128,
            _ => return None,
        };
        // Below 2^95 times below 2^32: fits.
        let scaled = (shifted * self.tsc_to_system_mul as u128) >> 32;
        if scaled > u64::MAX as u128 {
            return None;
        }
        self.system_time.checked_add(scaled as u64)
    }
}

/// Nanoseconds since the Unix epoch when the system time is `system_ns`; `None` if it does not fit.
pub const fn unix_ns(wall: WallClock, system_ns: u64) -> Option<u64> {
    wall.unix_ns().checked_add(system_ns)
}

/// The Unix time in nanoseconds at which a monotonic clock read 0, from one moment at which the system time was
/// `system_ns` and that clock read `mono_ns`: `wall + system_ns - mono_ns`. `None` if a step does not fit (also a
/// monotonic clock that started before 1970).
pub const fn base_ns(wall: WallClock, system_ns: u64, mono_ns: u64) -> Option<u64> {
    match unix_ns(wall, system_ns) {
        Some(now) => now.checked_sub(mono_ns),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time_bytes(version: u32, tsc_timestamp: u64, system_time: u64, mul: u32, shift: i8, flags: u8) -> [u8; 32] {
        let mut b = [0xEE; 32]; // The padding is not zero: nothing may read it.
        b[0..4].copy_from_slice(&version.to_le_bytes());
        b[8..16].copy_from_slice(&tsc_timestamp.to_le_bytes());
        b[16..24].copy_from_slice(&system_time.to_le_bytes());
        b[24..28].copy_from_slice(&mul.to_le_bytes());
        b[28] = shift as u8;
        b[29] = flags;
        b
    }

    fn vcpu(tsc_timestamp: u64, system_time: u64, mul: u32, shift: i8) -> VcpuTime {
        VcpuTime::decode(&time_bytes(2, tsc_timestamp, system_time, mul, shift, 0))
    }

    #[test]
    fn decoders_read_the_documented_offsets() {
        let wall: [u8; 12] = [0x02, 0, 0, 0, 0x78, 0x56, 0x34, 0x12, 0xEF, 0xCD, 0xAB, 0x09];
        assert_eq!(WallClock::decode(&wall), WallClock { version: 2, sec: 0x1234_5678, nsec: 0x09AB_CDEF });
        let time: [u8; 32] = [
            0x06, 0x00, 0x00, 0x00, // version
            0xAA, 0xAA, 0xAA, 0xAA, // padding
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // tsc_timestamp
            0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // system_time
            0x24, 0x23, 0x22, 0x21, // tsc_to_system_mul
            0xFF, // tsc_shift = -1
            0x03, // flags
            0xBB, 0xBB, // padding
        ];
        assert_eq!(
            VcpuTime::decode(&time),
            VcpuTime {
                version: 6,
                tsc_timestamp: 0x0102_0304_0506_0708,
                system_time: 0x1112_1314_1516_1718,
                tsc_to_system_mul: 0x2122_2324,
                tsc_shift: -1,
                flags: 3,
            }
        );
        assert_eq!(VcpuTime::decode(&time_bytes(4, 1, 2, 3, -128, 0)).tsc_shift, -128);
        assert_eq!(VcpuTime::decode(&time_bytes(4, 1, 2, 3, 127, 0)).tsc_shift, 127);
    }

    #[test]
    fn a_structure_the_hypervisor_never_filled_is_invalid() {
        assert!(!VcpuTime::decode(&[0; 32]).is_valid());
        assert!(!VcpuTime::decode(&time_bytes(0, 5, 5, 5, 0, 0)).is_valid(), "version 0");
        assert!(!VcpuTime::decode(&time_bytes(2, 5, 5, 0, 0, 0)).is_valid(), "multiplier 0");
        assert!(VcpuTime::decode(&time_bytes(2, 0, 0, 1, 0, 0)).is_valid());
    }

    #[test]
    fn the_version_protocol() {
        assert!(stable(2, 2));
        assert!(stable(0, 0), "even and unchanged; an unfilled structure is told by `is_valid`");
        assert!(!stable(1, 1), "odd: the hypervisor is writing");
        assert!(!stable(2, 4), "changed while it was read");
        assert!(!stable(2, 3));
        assert!(!stable(3, 4));
        assert!(stable(u32::MAX - 1, u32::MAX - 1));
    }

    #[test]
    fn literal_scalings() {
        // mul = 2^31 with shift 1 is the identity: (d << 1) * 2^31 >> 32 = d.
        let identity = vcpu(1_000, 5_000_000, 0x8000_0000, 1);
        assert_eq!(identity.system_ns(1_000), Some(5_000_000));
        assert_eq!(identity.system_ns(1_001), Some(5_000_001));
        assert_eq!(identity.system_ns(1_000 + 123_456_789_012), Some(5_000_000 + 123_456_789_012));
        // A negative shift: (d >> 2) * 2^31 >> 32 = d / 8, the low bits dropped by the shift first.
        let eighth = vcpu(0, 7, 0x8000_0000, -2);
        assert_eq!(eighth.system_ns(800), Some(107));
        assert_eq!(eighth.system_ns(807), Some(107));
        assert_eq!(eighth.system_ns(3), Some(7), "3 >> 2 is 0");
        // A 2.5 GHz TSC as KVM describes it (0.4 ns per tick: shift -1, mul = 0.8 * 2^32 rounded down): one second
        // of ticks is one second, less the multiplier's rounding.
        let real = vcpu(10_000_000_000, 4_000_000_000, 0xCCCC_CCCC, -1);
        let got = real.system_ns(12_500_000_000).unwrap();
        assert!((4_999_999_999..=5_000_000_000).contains(&got), "{got}");
        // A 1 GHz TSC: one tick is one nanosecond (shift 0 needs mul = 2^32, which does not fit: KVM uses shift 1).
        assert_eq!(vcpu(0, 0, 0x8000_0000, 1).system_ns(u32::MAX as u64 + 17), Some(u32::MAX as u64 + 17));
        // Shift 0 with the largest multiplier: just under one.
        assert_eq!(vcpu(0, 0, u32::MAX, 0).system_ns(1 << 32), Some((1 << 32) - 1));
    }

    #[test]
    fn failures_are_none_never_a_wrong_time() {
        let t = vcpu(1_000, 5_000_000, 0x8000_0000, 1);
        assert_eq!(t.system_ns(999), None, "a TSC before the timestamp");
        assert_eq!(t.system_ns(0), None);
        assert_eq!(vcpu(0, u64::MAX, 0x8000_0000, 1).system_ns(1), None, "the sum overflows");
        assert_eq!(vcpu(0, u64::MAX, 0x8000_0000, 1).system_ns(0), Some(u64::MAX));
        assert_eq!(vcpu(0, 0, u32::MAX, 31).system_ns(u64::MAX), None, "the scaled delta overflows");
        for shift in [32, 33, 64, 127, -64, -65, -128] {
            assert_eq!(vcpu(0, 0, 0x8000_0000, shift).system_ns(1 << 40), None, "shift {shift}");
        }
        // The ends of the accepted range.
        assert_eq!(vcpu(0, 0, 0x8000_0000, 31).system_ns(3), Some(3 << 30));
        assert_eq!(vcpu(0, 0, 0x8000_0000, -63).system_ns(u64::MAX), Some(0), "(1 * 2^31) >> 32");
        assert_eq!(vcpu(0, 0, u32::MAX, -63).system_ns(u64::MAX), Some(0));
        assert_eq!(vcpu(0, 9, u32::MAX, -62).system_ns(u64::MAX), Some(9 + 2), "(3 * (2^32 - 1)) >> 32");
    }

    /// The scaling as exact rational arithmetic, without a shift: `floor(d / 2^-s)` or `d * 2^s`, times `mul`,
    /// divided by 2^32 rounded down. `None` where it does not fit a `u64`.
    fn model(t: &VcpuTime, tsc: u64) -> Option<u64> {
        let delta = u128::from(tsc.checked_sub(t.tsc_timestamp)?);
        let power = 2u128.pow(u32::from(t.tsc_shift.unsigned_abs()));
        let shifted = if t.tsc_shift < 0 { delta / power } else { delta * power };
        let scaled = shifted * u128::from(t.tsc_to_system_mul) / 4_294_967_296;
        u64::try_from(u128::from(t.system_time) + scaled).ok()
    }

    fn rng(state: &mut u64) -> u64 {
        // xorshift64*.
        *state ^= *state >> 12;
        *state ^= *state << 25;
        *state ^= *state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value with a random number of significant bits, so small, large and near-limit values all turn up.
    fn spread(state: &mut u64) -> u64 {
        let v = rng(state);
        match rng(state) % 8 {
            0 => 0,
            1 => u64::MAX - (v & 0xFF),
            _ => v >> (rng(state) % 64),
        }
    }

    /// Every shift in -31..=31 against the model, over random inputs (timeconv has no proptest; a seeded generator
    /// with the same coverage).
    #[test]
    fn scaling_matches_the_model_for_every_shift() {
        let mut state = 0x5EED_0FC1_0C00_u64;
        let mut some = 0;
        let mut none = 0;
        for shift in -31i8..=31 {
            for _ in 0..4_000 {
                let mul = match rng(&mut state) % 4 {
                    0 => u32::MAX,
                    1 => 1,
                    _ => (spread(&mut state) as u32).max(1),
                };
                let t = vcpu(spread(&mut state), spread(&mut state), mul, shift);
                let tsc = match rng(&mut state) % 4 {
                    0 => spread(&mut state),
                    _ => t.tsc_timestamp.saturating_add(spread(&mut state)),
                };
                let want = model(&t, tsc);
                assert_eq!(t.system_ns(tsc), want, "{t:?} at {tsc}");
                match want {
                    Some(_) => some += 1,
                    None => none += 1,
                }
            }
        }
        assert!(some > 50_000 && none > 5_000, "both outcomes were covered: {some} values, {none} failures");
    }

    #[test]
    fn scaling_is_monotonic_in_the_tsc() {
        let mut state = 77;
        for shift in [-31i8, -5, -1, 0, 1, 7, 31] {
            let t = vcpu(1 << 20, 1 << 30, (rng(&mut state) as u32) | 1, shift);
            let mut tsc = t.tsc_timestamp;
            let mut prev = t.system_ns(tsc).unwrap();
            for _ in 0..10_000 {
                tsc += rng(&mut state) % 1_000;
                let Some(now) = t.system_ns(tsc) else { break };
                assert!(now >= prev, "shift {shift}: went back at {tsc}");
                prev = now;
            }
        }
    }

    #[test]
    fn wall_plus_system_time() {
        let wall = WallClock { version: 2, sec: 1_798_639_387, nsec: 999_999_999 };
        assert_eq!(wall.unix_ns(), 1_798_639_387_999_999_999);
        assert_eq!(unix_ns(wall, 1), Some(1_798_639_388_000_000_000));
        let max = WallClock { version: 2, sec: u32::MAX, nsec: u32::MAX };
        assert_eq!(max.unix_ns(), u32::MAX as u64 * 1_000_000_000 + u32::MAX as u64);
        assert_eq!(unix_ns(max, u64::MAX - max.unix_ns()), Some(u64::MAX));
        assert_eq!(unix_ns(max, u64::MAX - max.unix_ns() + 1), None);
    }

    /// Large, distinct inputs: a wrong sign or a swapped argument gives another number.
    #[test]
    fn base_is_wall_plus_system_minus_monotonic() {
        let wall = WallClock { version: 2, sec: 1_798_000_000, nsec: 123_456_789 };
        let (system_ns, mono_ns) = (7_000_000_000_000, 4_000_000_000);
        assert_eq!(
            base_ns(wall, system_ns, mono_ns),
            Some(1_798_000_000_123_456_789 + 7_000_000_000_000 - 4_000_000_000)
        );
        assert_eq!(base_ns(wall, system_ns, mono_ns), Some(1_798_006_996_123_456_789));
        // The base plus the monotonic clock is the Unix time at that moment.
        assert_eq!(base_ns(wall, system_ns, mono_ns).unwrap() + mono_ns, unix_ns(wall, system_ns).unwrap());
        assert_eq!(base_ns(wall, 0, 0), Some(wall.unix_ns()));
        assert_eq!(base_ns(wall, 5, wall.unix_ns() + 5), Some(0));
        assert_eq!(base_ns(wall, 5, wall.unix_ns() + 6), None, "a monotonic clock older than the epoch");
        assert_eq!(base_ns(wall, u64::MAX, 0), None, "the sum does not fit");
    }

    /// The right shifts past the model test's range, down to the last one accepted (-63), and the first refused.
    #[test]
    fn scaling_matches_the_model_for_the_large_right_shifts() {
        let mut state = 0xC10C_5EED_u64;
        let mut nonzero = 0;
        for shift in -63i8..=-32 {
            for _ in 0..500 {
                let mul = if rng(&mut state) % 2 == 0 { u32::MAX } else { (rng(&mut state) as u32).max(1) };
                let t = vcpu(rng(&mut state) % 1_000, spread(&mut state) >> 1, mul, shift);
                // The top bits set, so the shifted delta is not always 0.
                let tsc = u64::MAX - (rng(&mut state) >> 3);
                let want = model(&t, tsc);
                assert!(want.is_some());
                assert_eq!(t.system_ns(tsc), want, "{t:?} at {tsc}");
                nonzero += usize::from(want != Some(t.system_time));
            }
        }
        assert!(nonzero > 1_000, "only {nonzero} cases scaled to more than 0");
        assert_eq!(vcpu(0, 0, u32::MAX, -64).system_ns(u64::MAX), None);
    }

    /// Each byte of the 32 belongs to exactly one field or to the padding: changing it changes that field alone.
    #[test]
    fn every_byte_of_the_structures_is_decoded_into_its_own_field_or_ignored() {
        let bytes = time_bytes(0x0403_0201, 0x1817_1615_1413_1211, 0x2827_2625_2423_2221, 0x3433_3231, 0x41, 0x51);
        let base = VcpuTime::decode(&bytes);
        for at in 0..VcpuTime::SIZE {
            let mut changed = bytes;
            changed[at] ^= 0xFF;
            let got = VcpuTime::decode(&changed);
            let want = match at {
                0..=3 => VcpuTime { version: base.version ^ (0xFF << (8 * at)), ..base },
                8..=15 => VcpuTime { tsc_timestamp: base.tsc_timestamp ^ (0xFF << (8 * (at - 8))), ..base },
                16..=23 => VcpuTime { system_time: base.system_time ^ (0xFF << (8 * (at - 16))), ..base },
                24..=27 => VcpuTime { tsc_to_system_mul: base.tsc_to_system_mul ^ (0xFF << (8 * (at - 24))), ..base },
                28 => VcpuTime { tsc_shift: !base.tsc_shift, ..base },
                29 => VcpuTime { flags: !base.flags, ..base },
                _ => base, // 4..=7 and 30..=31: padding.
            };
            assert_eq!(got, want, "byte {at}");
        }
        let bytes: [u8; 12] = [0x01, 0x02, 0x03, 0x04, 0x11, 0x12, 0x13, 0x14, 0x21, 0x22, 0x23, 0x24];
        let base = WallClock::decode(&bytes);
        assert_eq!(base, WallClock { version: 0x0403_0201, sec: 0x1413_1211, nsec: 0x2423_2221 });
        for at in 0..WallClock::SIZE {
            let mut changed = bytes;
            changed[at] ^= 0xFF;
            let flip = 0xFF << (8 * (at % 4));
            let want = match at / 4 {
                0 => WallClock { version: base.version ^ flip, ..base },
                1 => WallClock { sec: base.sec ^ flip, ..base },
                _ => WallClock { nsec: base.nsec ^ flip, ..base },
            };
            assert_eq!(WallClock::decode(&changed), want, "byte {at}");
        }
    }

    /// What KVM writes for a 3 GHz TSC (1/3 ns per tick: shift -1, mul = 2/3 * 2^32 rounded down), a minute after the
    /// timestamp: the direction of the shift and the multiply both show (the other shift gives 4x the time).
    #[test]
    fn a_three_ghz_tsc_as_kvm_describes_it() {
        let t = vcpu(77_000_000_000, 9_000_000_000, 0xAAAA_AAAA, -1);
        let got = t.system_ns(77_000_000_000 + 180_000_000_000).unwrap();
        // 60 s less the multiplier's rounding (2^-32 of 2/3 per tick pair: under 14 ns over 90e9 pairs).
        assert!((69_000_000_000 - 14..=69_000_000_000).contains(&got), "{got}");
        assert_eq!(got, 9_000_000_000 + ((90_000_000_000u128 * 0xAAAA_AAAA) >> 32) as u64);
        // An odd delta: the shift drops the low bit before the multiply.
        assert_eq!(t.system_ns(77_000_000_000 + 7), Some(9_000_000_000 + 1), "(7 >> 1) * 2/3 = 1.99..");
    }

    /// `base_ns` against signed 128-bit arithmetic over random inputs of every size: the sum's sign and order, and
    /// `None` exactly when the result is negative or does not fit.
    #[test]
    fn base_matches_wide_signed_arithmetic() {
        let mut state = 0xBA5E_u64;
        let (mut some, mut none) = (0, 0);
        for _ in 0..50_000 {
            let wall = WallClock {
                version: 2,
                sec: spread(&mut state) as u32,
                nsec: (rng(&mut state) % 1_000_000_000) as u32,
            };
            let (system_ns, mono_ns) = (spread(&mut state), spread(&mut state));
            let sum = wall.sec as i128 * 1_000_000_000 + wall.nsec as i128 + system_ns as i128;
            // The sum itself must fit (`unix_ns`), then the difference must not be negative.
            let want = u64::try_from(sum).ok().and_then(|_| u64::try_from(sum - mono_ns as i128).ok());
            assert_eq!(base_ns(wall, system_ns, mono_ns), want, "{wall:?} + {system_ns} - {mono_ns}");
            match want {
                Some(_) => some += 1,
                None => none += 1,
            }
        }
        assert!(some > 5_000 && none > 5_000, "{some} values, {none} failures");
    }

    /// CPUID of a guest: `leaves` are (leaf, [EAX, EBX, ECX, EDX]); any other leaf reads as zeros.
    fn cpuid(leaves: &[(u32, [u32; 4])]) -> impl FnMut(u32) -> [u32; 4] + '_ {
        move |leaf| leaves.iter().find(|(l, _)| *l == leaf).map_or([0; 4], |(_, r)| *r)
    }

    fn signature(max_leaf: u32, s: &[u8; 12]) -> [u32; 4] {
        let word = |at: usize| u32::from_le_bytes([s[at], s[at + 1], s[at + 2], s[at + 3]]);
        [max_leaf, word(0), word(4), word(8)]
    }

    #[test]
    fn kvm_is_found_by_its_signature_and_the_clock_by_its_feature_bit() {
        let kvm = signature(0x4000_0001, &KVM_SIGNATURE);
        // As Linux spells it: "KVMK", "VMKV", "M\0\0\0".
        assert_eq!(kvm, [0x4000_0001, 0x4b4d_564b, 0x564b_4d56, 0x0000_004d]);
        let features = [0x0100_7AFB, 0, 0, 0]; // A typical value under QEMU: bit 3 among others.
        assert_eq!(kvm_clock_leaf(cpuid(&[(0x4000_0000, kvm), (0x4000_0001, features)])), Some(0x4000_0000));
        // Without the feature bit (`-cpu host,-kvmclock`): every other bit set.
        let hidden = [!KVM_FEATURE_CLOCKSOURCE2, 0, 0, 0];
        assert_eq!(kvm_clock_leaf(cpuid(&[(0x4000_0000, kvm), (0x4000_0001, hidden)])), None);
        // Only the old clock bit (bit 0, `KVM_FEATURE_CLOCKSOURCE`: other MSR numbers).
        assert_eq!(kvm_clock_leaf(cpuid(&[(0x4000_0000, kvm), (0x4000_0001, [1, 0, 0, 0])])), None);
        // An old host: EAX of the signature leaf is 0, the features leaf exists all the same.
        let old = signature(0, &KVM_SIGNATURE);
        assert_eq!(kvm_clock_leaf(cpuid(&[(0x4000_0000, old), (0x4000_0001, features)])), Some(0x4000_0000));
        // A signature leaf that says it is the last one: the features leaf is not read.
        let last = signature(0x4000_0000, &KVM_SIGNATURE);
        assert_eq!(kvm_clock_leaf(cpuid(&[(0x4000_0000, last), (0x4000_0001, features)])), None);
    }

    #[test]
    fn kvm_behind_hyper_v_enlightenments_is_found_at_the_next_base() {
        let hyperv = signature(0x4000_000A, b"Microsoft Hv");
        let kvm = signature(0x4000_0101, &KVM_SIGNATURE);
        let features = [KVM_FEATURE_CLOCKSOURCE2, 0, 0, 0];
        let leaves = [
            (0x4000_0000, hyperv),
            (0x4000_0001, [u32::MAX; 4]), // Hyper-V's own leaf 1: not KVM's features.
            (0x4000_0100, kvm),
            (0x4000_0101, features),
        ];
        assert_eq!(kvm_clock_leaf(cpuid(&leaves)), Some(0x4000_0100));
        // The last candidate of the range, and one past it.
        let last = [(0x4000_FF00, signature(0x4000_FF01, &KVM_SIGNATURE)), (0x4000_FF01, features)];
        assert_eq!(kvm_clock_leaf(cpuid(&last)), Some(0x4000_FF00));
        let past = [(0x4001_0000, signature(0x4001_0001, &KVM_SIGNATURE)), (0x4001_0001, features)];
        assert_eq!(kvm_clock_leaf(cpuid(&past)), None);
    }

    #[test]
    fn other_hypervisors_have_no_kvm_clock() {
        let all_features = [u32::MAX, 0, 0, 0];
        for sig in [b"TCGTCGTCGTCG", b"VMwareVMware", b"Microsoft Hv", b"KVMKVMKVMKVM", b"\0\0\0\0\0\0\0\0\0\0\0\0"] {
            let leaves = [(0x4000_0000, signature(0x4000_0001, sig)), (0x4000_0001, all_features)];
            assert_eq!(kvm_clock_leaf(cpuid(&leaves)), None, "{sig:?}");
        }
        // Every candidate leaf is looked at exactly once, in order, and nothing else.
        let mut asked = std::vec::Vec::new();
        assert_eq!(
            kvm_clock_leaf(|leaf| {
                asked.push(leaf);
                [0; 4]
            }),
            None
        );
        assert_eq!(asked.len(), 256);
        assert!(asked.iter().enumerate().all(|(i, &leaf)| leaf == 0x4000_0000 + 0x100 * i as u32));
    }

    #[test]
    fn msr_numbers() {
        // "KVM" in the high bytes (Linux `arch/x86/include/uapi/asm/kvm_para.h`).
        assert_eq!(MSR_KVM_WALL_CLOCK_NEW.to_be_bytes(), [b'K', b'V', b'M', 0]);
        assert_eq!(MSR_KVM_SYSTEM_TIME_NEW.to_be_bytes(), [b'K', b'V', b'M', 1]);
    }
}
