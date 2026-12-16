//! Property tests of the queue bookkeeping and the entry codecs: a simulated controller consumes submission entries
//! in order and posts completions with the phase tag of QEMU's `nvme_post_cqes` (starts at 1, inverts on wrap), over
//! many wraps of both rings and with completions in any order; plus round trips of CC, commands and completions, and
//! the Identify parsers on arbitrary bytes.

use std::collections::VecDeque;

use nvme_core::{
    cmd::{Command, cns},
    cqe::{Completion, Status},
    identify::{self, IdController, IdNamespace},
    regs::Cc,
    ring::{CqRing, RingError, SqRing},
};
use proptest::prelude::*;

/// A controller's side of one SQ/CQ pair: entries it fetched and not yet completed, and the CQ it writes.
struct Device {
    sq_head: u32,
    sq_size: u32,
    cq: Vec<[u32; 4]>,
    cq_tail: u32,
    phase: bool,
    in_flight: VecDeque<u16>,
    /// Posted entries the driver has not consumed (the device must never overrun the CQ).
    unread: u32,
}

impl Device {
    fn new(sq_size: u32, cq_size: u32) -> Device {
        Device {
            sq_head: 0,
            sq_size,
            cq: vec![[0; 4]; cq_size as usize],
            cq_tail: 0,
            phase: true,
            in_flight: VecDeque::new(),
            unread: 0,
        }
    }

    /// Fetches every entry up to the doorbell `tail`.
    fn fetch(&mut self, sq: &[u16], tail: u16) {
        while self.sq_head != u32::from(tail) {
            self.in_flight.push_back(sq[self.sq_head as usize]);
            self.sq_head = (self.sq_head + 1) % self.sq_size;
        }
    }

    /// Completes the in-flight command at `pick` (any order).
    fn complete(&mut self, pick: usize) {
        assert!(self.unread < self.cq.len() as u32 - 1, "the completion queue would overflow");
        self.unread += 1;
        let cid = self.in_flight.remove(pick % self.in_flight.len()).unwrap();
        let c = Completion {
            result: u32::from(cid),
            dw1: 0,
            sq_head: self.sq_head as u16,
            sq_id: 1,
            cid,
            phase: self.phase,
            status: Status::SUCCESS,
        };
        self.cq[self.cq_tail as usize] = c.to_dwords();
        self.cq_tail += 1;
        if self.cq_tail as usize == self.cq.len() {
            self.cq_tail = 0;
            self.phase = !self.phase;
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Every submitted command completes exactly once, the driver sees exactly the posted entries (never a stale
    /// one, across many phase inversions), never more than `size - 1` are outstanding, and the SQ head the
    /// completions report is always accepted.
    #[test]
    fn rings_against_a_device(
        sq_size in 2u32..12, cq_extra in 0u32..6, ops in prop::collection::vec((0u8..3, any::<usize>()), 1..600),
    ) {
        let cq_size = sq_size + cq_extra;
        let mut sq = SqRing::new(sq_size).unwrap();
        let mut cq = CqRing::new(cq_size).unwrap();
        let mut dev = Device::new(sq_size, cq_size);
        let mut sq_mem = vec![0u16; sq_size as usize];
        let mut next_cid = 0u16;
        let mut outstanding = std::collections::BTreeSet::new();
        let mut completed = 0u64;
        for (op, arg) in ops {
            match op {
                // The driver bounds commands in flight by the CQ (SQ slots free when fetched, not when completed).
                0 if outstanding.len() as u32 >= cq_size - 1 => {}
                0 => match sq.push() {
                    Ok(slot) => {
                        sq_mem[slot as usize] = next_cid;
                        outstanding.insert(next_cid);
                        next_cid = next_cid.wrapping_add(1);
                        dev.fetch(&sq_mem, sq.tail());
                    }
                    Err(e) => {
                        prop_assert_eq!(e, RingError::Full);
                        prop_assert_eq!(sq.outstanding(), sq_size - 1);
                    }
                },
                1 if !dev.in_flight.is_empty() => dev.complete(arg),
                _ => {
                    // Drain what is new.
                    loop {
                        let dw = dev.cq[cq.head() as usize];
                        if !cq.is_new(dw[3]) {
                            break;
                        }
                        let c = Completion::from_dwords(dw);
                        prop_assert!(outstanding.remove(&c.cid), "cid {} completed twice or never sent", c.cid);
                        prop_assert_eq!(c.result, u32::from(c.cid));
                        sq.set_head(c.sq_head).unwrap();
                        cq.advance();
                        dev.unread -= 1;
                        completed += 1;
                    }
                }
            }
            prop_assert!(sq.outstanding() < sq_size);
        }
        // Finish: complete and drain everything.
        while !dev.in_flight.is_empty() {
            dev.complete(0);
        }
        loop {
            let dw = dev.cq[cq.head() as usize];
            if !cq.is_new(dw[3]) {
                break;
            }
            let c = Completion::from_dwords(dw);
            prop_assert!(outstanding.remove(&c.cid));
            sq.set_head(c.sq_head).unwrap();
            cq.advance();
            dev.unread -= 1;
            completed += 1;
        }
        prop_assert!(outstanding.is_empty(), "{} never completed", outstanding.len());
        prop_assert!(sq.is_empty());
        prop_assert_eq!(completed, u64::from(next_cid));
    }

    #[test]
    fn sq_head_accepts_exactly_the_submitted_range(
        size in 2u32..64, pushes in 0u32..64, done in 0u32..64, h in any::<u16>(),
    ) {
        let mut sq = SqRing::new(size).unwrap();
        let pushes = pushes.min(size - 1);
        for _ in 0..pushes {
            sq.push().unwrap();
        }
        let done = done.min(pushes);
        sq.set_head(done as u16).unwrap();
        // Model: valid heads are done..=pushes (no wrap: started at 0).
        let ok = u32::from(h) >= done && u32::from(h) <= pushes;
        prop_assert_eq!(sq.set_head(h).is_ok(), ok, "head {} reported {}", done, h);
    }

    #[test]
    fn cc_round_trips(enable in any::<bool>(), css in 0u8..8, mps in 0u8..16, ams in 0u8..8, shn in 0u8..4,
                      iosqes in 0u8..16, iocqes in 0u8..16) {
        let c = Cc { enable, css, mps, ams, shn, iosqes, iocqes };
        prop_assert_eq!(Cc::decode(c.encode()), c);
        // Reserved bits (3:1, 31:24) stay clear.
        prop_assert_eq!(c.encode() & 0xFF00_000E, 0);
    }

    #[test]
    fn completion_round_trips(dw in any::<[u32; 4]>()) {
        let c = Completion::from_dwords(dw);
        prop_assert_eq!(c.to_dwords(), dw);
        prop_assert_eq!(c.status, Status((dw[3] >> 17) as u16));
    }

    #[test]
    fn command_fields(opcode in any::<u8>(), nsid in any::<u32>(), cid in any::<u16>(), prp1 in any::<u64>(),
                      prp2 in any::<u64>()) {
        let c = Command::new(opcode, nsid).with_prps(prp1, prp2).with_cid(cid);
        prop_assert_eq!((c.opcode(), c.nsid(), c.cid(), c.prp1(), c.prp2()), (opcode, nsid, cid, prp1, prp2));
        prop_assert_eq!((c.fuse(), c.psdt()), (0, 0));
        let b = c.to_bytes();
        prop_assert_eq!(u64::from_le_bytes(b[24..32].try_into().unwrap()), prp1);
        prop_assert_eq!(u64::from_le_bytes(b[32..40].try_into().unwrap()), prp2);
        let id = Command::identify(cns::ACTIVE_NAMESPACES, nsid, prp1);
        prop_assert_eq!((id.opcode(), id.dw[10], id.nsid()), (0x06, 2, nsid));
    }

    /// The parsers never panic, and whatever they accept satisfies their documented checks.
    #[test]
    fn identify_parsers_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 4096), lbads in 0u8..16) {
        if let Ok(id) = IdController::parse(&bytes) {
            prop_assert!(id.nn >= 1 && id.sqes & 0xF <= 6 && id.sqes >> 4 >= 6);
            prop_assert!(id.cqes & 0xF <= 4 && id.cqes >> 4 >= 4);
        }
        let mut ns = bytes.clone();
        ns[130] = lbads; // format 0's LBADS, when FLBAS selects it
        if let Ok(n) = IdNamespace::parse(&ns) {
            prop_assert!((9..=12).contains(&n.lbads) && n.nsze >= 1 && n.ncap <= n.nsze && n.nuse <= n.ncap);
            prop_assert!(n.format <= n.nlbaf);
        }
        if let Ok(ids) = identify::active_namespaces(&bytes) {
            let v: Vec<u32> = ids.collect();
            prop_assert!(v.windows(2).all(|w| w[0] < w[1]) && v.iter().all(|&i| i != 0) && v.len() <= 1024);
        }
    }
}

/// Drains every new entry at the CQ head (as the driver's `wait` does: phase tag first), returning the command
/// identifiers in order; afterwards the entry at the head must not look new (a stale entry is never consumed).
fn drain(dev: &mut Device, sq: &mut SqRing, cq: &mut CqRing) -> Vec<u16> {
    let mut got = Vec::new();
    while cq.is_new(dev.cq[cq.head() as usize][3]) {
        let c = Completion::from_dwords(dev.cq[cq.head() as usize]);
        sq.set_head(c.sq_head).unwrap();
        cq.advance();
        dev.unread -= 1;
        got.push(c.cid);
    }
    assert!(!cq.is_new(dev.cq[cq.head() as usize][3]), "stale entry at head {} looks new", cq.head());
    got
}

/// The admin queue at both AQA extremes (2 and 4096 entries), and the driver's size: one command in flight at a time
/// (as the kernel's admin path), many times the queue size, so the phase inverts many times. Each completion is seen
/// exactly once, in order, and the head slot never holds a stale entry that looks new.
#[test]
fn admin_queue_extremes_wrap_one_command_at_a_time() {
    for size in [2u32, 3, 32, 4096] {
        let mut sq = SqRing::new(size).unwrap();
        let mut cq = CqRing::new(size).unwrap();
        let mut dev = Device::new(size, size);
        let mut sq_mem = vec![0u16; size as usize];
        let rounds = 3 * size + 1;
        let mut phase_flips = 0;
        for i in 0..rounds {
            let cid = i as u16;
            // Before the device answers, the head entry (zeroed or from the previous pass) is stale.
            assert!(!cq.is_new(dev.cq[cq.head() as usize][3]), "size {size} round {i}: stale entry looks new");
            let slot = sq.push().unwrap();
            assert_eq!(u32::from(slot), i % size, "size {size}: SQ slot");
            sq_mem[slot as usize] = cid;
            dev.fetch(&sq_mem, sq.tail());
            dev.complete(0);
            let phase = cq.phase();
            assert_eq!(drain(&mut dev, &mut sq, &mut cq), [cid], "size {size} round {i}");
            phase_flips += u32::from(phase != cq.phase());
            assert!(sq.is_empty());
        }
        assert_eq!(phase_flips, rounds / size, "size {size}: the phase inverts once per pass");
        assert_eq!(u32::from(cq.head()), rounds % size);
    }
}

/// The same extremes with the queues kept as full as the driver may (`size − 1` in flight), completed in reverse
/// order, over three passes.
#[test]
fn admin_queue_extremes_wrap_full_batches() {
    for size in [2u32, 4096] {
        let mut sq = SqRing::new(size).unwrap();
        let mut cq = CqRing::new(size).unwrap();
        let mut dev = Device::new(size, size);
        let mut sq_mem = vec![0u16; size as usize];
        let mut next = 0u16;
        let mut seen = 0u64;
        while seen < 3 * u64::from(size) {
            let mut batch = Vec::new();
            while !sq.is_full() {
                let slot = sq.push().unwrap();
                sq_mem[slot as usize] = next;
                batch.push(next);
                next = next.wrapping_add(1);
            }
            assert_eq!(sq.push(), Err(RingError::Full));
            assert_eq!(batch.len() as u32, size - 1);
            dev.fetch(&sq_mem, sq.tail());
            while !dev.in_flight.is_empty() {
                let last = dev.in_flight.len() - 1;
                dev.complete(last);
            }
            let got = drain(&mut dev, &mut sq, &mut cq);
            batch.reverse();
            assert_eq!(got, batch, "size {size}");
            seen += got.len() as u64;
            assert!(sq.is_empty());
        }
    }
}

/// A stale entry carrying the command identifier the driver waits for, and the phase of the previous pass, is not
/// taken for the completion.
#[test]
fn stale_entry_with_the_awaited_cid_is_not_new() {
    let mut cq = CqRing::new(4).unwrap();
    let stale =
        |phase: bool| Completion { result: 0, dw1: 0, sq_head: 0, sq_id: 0, cid: 9, phase, status: Status::SUCCESS };
    // First pass: expected phase 1, a phase-0 entry (zeroed memory or garbage with the right cid) is stale.
    assert!(!cq.is_new(stale(false).to_dwords()[3]));
    for _ in 0..4 {
        cq.advance();
    }
    // Second pass: what the first pass wrote (phase 1) is stale now.
    assert!(!cq.phase());
    assert!(!cq.is_new(stale(true).to_dwords()[3]));
    assert!(cq.is_new(stale(false).to_dwords()[3]));
    // Status bits never leak into the phase decision.
    let noisy = Completion { status: Status(0x7FFF), ..stale(true) };
    assert!(!cq.is_new(noisy.to_dwords()[3]));
}

/// Every status code type and code (with every CRD, M and DNR and either phase) decodes to its fields, and only
/// SCT 0 / SC 0 is success. Plus the statuses QEMU posts, by class (`include/block/nvme.h`).
#[test]
fn every_status_decodes() {
    let mut checked = 0u32;
    for sct in 0..8u16 {
        for sc in 0..=255u16 {
            for crd in 0..4u16 {
                for (m, dnr) in [(0u16, 0u16), (1, 0), (0, 1), (1, 1)] {
                    let status = sc | sct << 8 | crd << 11 | m << 13 | dnr << 14;
                    for phase in [0u32, 1] {
                        let dw3 = 0xBEEF | phase << 16 | u32::from(status) << 17;
                        let c = Completion::from_dwords([0, 0, 0, dw3]);
                        let s = c.status;
                        assert_eq!((s.sct(), s.sc(), s.crd()), (sct as u8, sc as u8, crd as u8), "{status:#x}");
                        assert_eq!((s.more(), s.dnr()), (m == 1, dnr == 1), "{status:#x}");
                        assert_eq!((c.cid, c.phase), (0xBEEF, phase == 1));
                        assert_eq!(s.is_success(), sct == 0 && sc == 0, "{status:#x}");
                        checked += 1;
                    }
                }
            }
        }
    }
    assert_eq!(checked, 8 * 256 * 4 * 4 * 2);
    // QEMU's statuses by class: generic, command specific, media, path; vendor specific for completeness.
    for (raw, sct, sc, text) in [
        (0x4001u16, 0, 0x01, "SCT 0x0 SC 0x01 DNR"), // NVME_INVALID_OPCODE | NVME_DNR
        (0x4002, 0, 0x02, "SCT 0x0 SC 0x02 DNR"),    // NVME_INVALID_FIELD | NVME_DNR
        (0x400B, 0, 0x0B, "SCT 0x0 SC 0x0b DNR"),    // NVME_INVALID_NSID | NVME_DNR
        (0x0100, 1, 0x00, "SCT 0x1 SC 0x00"),        // NVME_INVALID_CQID
        (0x4101, 1, 0x01, "SCT 0x1 SC 0x01 DNR"),    // NVME_INVALID_QID | NVME_DNR
        (0x0102, 1, 0x02, "SCT 0x1 SC 0x02"),        // NVME_MAX_QSIZE_EXCEEDED
        (0x0281, 2, 0x81, "SCT 0x2 SC 0x81"),        // NVME_UNRECOVERED_READ
        (0x0280, 2, 0x80, "SCT 0x2 SC 0x80"),        // NVME_WRITE_FAULT
        (0x0371, 3, 0x71, "SCT 0x3 SC 0x71"),        // path: host aborted (Base 2.0 figure 104)
        (0x07FF, 7, 0xFF, "SCT 0x7 SC 0xff"),        // vendor specific
        (0x6000, 0, 0x00, "SCT 0x0 SC 0x00 DNR M"),  // success with M and DNR: still success
    ] {
        let s = Status(raw);
        assert_eq!((s.sct(), s.sc()), (sct, sc), "{raw:#x}");
        assert_eq!(s.is_success(), sct == 0 && sc == 0, "{raw:#x}");
        assert_eq!(s.to_string(), text);
    }
    assert_eq!(Status::INVALID_NAMESPACE_DNR, Status(0x400B));
    assert_eq!(Status::INVALID_OPCODE_DNR, Status(0x4001));
    assert_eq!(Status::INVALID_FIELD_DNR, Status(0x4002));
}
