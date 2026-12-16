//! Split-queue tests against the simulated device of `common`: publishing and notification suppression, full ring,
//! out-of-order and partial completion, the 16-bit index wrap, bogus used entries, draining, and a proptest model.

mod common;

use std::collections::{HashMap, HashSet};

use common::setup;
use proptest::prelude::*;
use virtio_core::queue::{AVAIL_F_NO_INTERRUPT, Completion, Direction, PushError, UsedError, desc_flags};

const BUF: u64 = 0x10_0000;

fn addr(token: u32) -> u64 {
    BUF + u64::from(token) * 0x800
}

#[test]
fn a_fresh_queue_is_empty_suppresses_interrupts_and_hands_out_ids_in_order() {
    let mut s = setup(8);
    assert_eq!((s.queue.size(), s.queue.num_free(), s.queue.outstanding()), (8, 8, 0));
    assert_eq!(s.device.avail_flags(), AVAIL_F_NO_INTERRUPT);
    assert_eq!(s.queue.pop_used(), Ok(None));
    for t in 0..8 {
        assert_eq!(s.queue.push(addr(t), 2048, Direction::DeviceWrites, t), Ok(t as u16));
    }
    assert_eq!(s.queue.push(addr(9), 2048, Direction::DeviceWrites, 9), Err(PushError::Full));
    assert_eq!((s.queue.num_free(), s.queue.outstanding()), (0, 8));
}

#[test]
fn pushed_buffers_are_invisible_until_published_once_for_the_batch() {
    let mut s = setup(8);
    s.queue.push(addr(1), 1000, Direction::DeviceWrites, 1).unwrap();
    s.queue.push(addr(2), 72, Direction::DeviceReads, 2).unwrap();
    assert_eq!(s.device.avail_idx(), 0, "visible before publish");
    assert_eq!(s.queue.unpublished(), 2);
    assert!(s.queue.publish(), "the device did not suppress notifications");
    assert_eq!(s.device.avail_idx(), 2);
    assert_eq!(s.queue.unpublished(), 0);
    let got = s.device.take_avail();
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].1.addr, got[0].1.len, got[0].1.flags, got[0].1.next), (addr(1), 1000, desc_flags::WRITE, 0));
    assert_eq!((got[1].1.addr, got[1].1.len, got[1].1.flags), (addr(2), 72, 0));
    assert!(!s.queue.publish(), "a publish with nothing new asks for a notification");
}

#[test]
fn no_notify_from_the_device_suppresses_the_notification() {
    let mut s = setup(4);
    s.device.set_no_notify(true);
    s.queue.push(addr(0), 64, Direction::DeviceReads, 0).unwrap();
    assert!(!s.queue.publish());
    assert_eq!(s.device.avail_idx(), 1, "suppression must not hold back the index");
    s.device.set_no_notify(false);
    s.queue.push(addr(1), 64, Direction::DeviceReads, 1).unwrap();
    assert!(s.queue.publish());
}

#[test]
fn zero_length_buffers_are_refused_without_taking_a_descriptor() {
    let mut s = setup(4);
    assert_eq!(s.queue.push(addr(0), 0, Direction::DeviceWrites, 0), Err(PushError::ZeroLength));
    assert_eq!(s.queue.num_free(), 4);
    assert_eq!(s.queue.unpublished(), 0);
}

#[test]
fn out_of_order_completions_return_their_own_tokens_and_lengths() {
    let mut s = setup(8);
    for t in 0..5 {
        s.queue.push(addr(t), 2048, Direction::DeviceWrites, 100 + t).unwrap();
    }
    s.queue.publish();
    let ids: Vec<u16> = s.device.take_avail().iter().map(|d| d.0).collect();
    s.device.complete(&[(u32::from(ids[3]), 60), (u32::from(ids[0]), 1526), (u32::from(ids[4]), 12)]);
    let popped: Vec<Completion> = std::iter::from_fn(|| s.queue.pop_used().unwrap()).collect();
    assert_eq!(
        popped.iter().map(|c| (c.token, c.len, c.id)).collect::<Vec<_>>(),
        [(103, 60, ids[3]), (100, 1526, ids[0]), (104, 12, ids[4])]
    );
    assert_eq!((s.queue.num_free(), s.queue.outstanding()), (6, 2));
    // Partial completion: the other two come later.
    s.device.complete(&[(u32::from(ids[2]), 0), (u32::from(ids[1]), 2048)]);
    assert_eq!(s.queue.pop_used().unwrap().map(|c| c.token), Some(102));
    assert_eq!(s.queue.pop_used().unwrap().map(|c| c.token), Some(101));
    assert_eq!(s.queue.pop_used(), Ok(None));
    assert_eq!(s.queue.num_free(), 8);
}

#[test]
fn completed_descriptors_are_reused_most_recent_first() {
    let mut s = setup(4);
    for t in 0..4 {
        s.queue.push(addr(t), 64, Direction::DeviceReads, t).unwrap();
    }
    s.queue.publish();
    s.device.take_avail();
    s.device.complete(&[(2, 0), (0, 0)]);
    while s.queue.pop_used().unwrap().is_some() {}
    assert_eq!(s.queue.push(addr(7), 64, Direction::DeviceReads, 7), Ok(0), "last released first");
    assert_eq!(s.queue.push(addr(8), 64, Direction::DeviceReads, 8), Ok(2));
    assert_eq!(s.queue.push(addr(9), 64, Direction::DeviceReads, 9), Err(PushError::Full));
}

#[test]
fn a_full_ring_accepts_one_buffer_per_completion() {
    let mut s = setup(4);
    for t in 0..4 {
        s.queue.push(addr(t), 64, Direction::DeviceReads, t).unwrap();
    }
    s.queue.publish();
    assert_eq!(s.queue.push(addr(4), 64, Direction::DeviceReads, 4), Err(PushError::Full));
    let first = s.device.take_avail()[1].0;
    s.device.complete(&[(u32::from(first), 0)]);
    assert_eq!(s.queue.push(addr(4), 64, Direction::DeviceReads, 4), Err(PushError::Full), "not yet popped");
    assert_eq!(s.queue.pop_used().unwrap().map(|c| c.token), Some(1));
    assert_eq!(s.queue.push(addr(4), 64, Direction::DeviceReads, 4), Ok(first));
    assert_eq!(s.queue.push(addr(5), 64, Direction::DeviceReads, 5), Err(PushError::Full));
}

#[test]
fn used_idx_is_loaded_once_per_batch_of_completions() {
    let mut s = setup(8);
    for t in 0..4 {
        s.queue.push(addr(t), 64, Direction::DeviceWrites, t).unwrap();
    }
    s.queue.publish();
    s.device.take_avail();
    s.device.complete(&[(0, 1), (1, 1), (2, 1)]);
    assert!(s.queue.pop_used().unwrap().is_some());
    // A bogus index now: the two cached completions must still come out without a new load.
    s.device.store_used_idx(1000);
    assert!(s.queue.pop_used().unwrap().is_some());
    assert!(s.queue.pop_used().unwrap().is_some());
    assert!(matches!(s.queue.pop_used(), Err(UsedError::IndexOverrun { used_idx: 1000, last_used: 3, published: 4 })));
}

#[test]
fn an_index_beyond_the_published_entries_is_an_overrun_and_consumes_nothing() {
    let mut s = setup(8);
    s.queue.push(addr(0), 64, Direction::DeviceWrites, 0).unwrap();
    s.queue.publish();
    s.queue.push(addr(1), 64, Direction::DeviceWrites, 1).unwrap(); // pushed, not published
    s.device.take_avail();
    s.device.write_used(0, 0, 10);
    s.device.write_used(1, 1, 10);
    s.device.store_used_idx(2);
    let err = s.queue.pop_used().unwrap_err();
    assert_eq!(err, UsedError::IndexOverrun { used_idx: 2, last_used: 0, published: 1 });
    assert_eq!(s.queue.indices().1, 0, "consumed an entry");
    assert_eq!(s.queue.outstanding(), 2);
    // The device fixes its index: the legitimate completion comes out.
    s.device.store_used_idx(1);
    assert_eq!(s.queue.pop_used().unwrap().map(|c| (c.token, c.len)), Some((0, 10)));
}

#[test]
fn a_used_id_out_of_range_is_an_error_not_a_wild_access() {
    let mut s = setup(8);
    s.queue.push(addr(0), 64, Direction::DeviceWrites, 0).unwrap();
    s.queue.publish();
    for bad in [8, 9, 0xFFFF, 0x1_0000, u32::MAX] {
        s.device.complete(&[(bad, 1)]);
        assert_eq!(s.queue.pop_used(), Err(UsedError::BadId { id: bad }));
        // Keep the published count ahead of the bogus completions.
        s.queue.push(addr(1), 64, Direction::DeviceWrites, 1).unwrap();
        s.queue.publish();
    }
    assert_eq!(s.queue.outstanding(), 6, "a bad id must not free a descriptor");
}

#[test]
fn a_completion_of_a_free_descriptor_or_a_double_completion_is_refused() {
    let mut s = setup(4);
    s.queue.push(addr(0), 64, Direction::DeviceWrites, 0).unwrap();
    s.queue.push(addr(1), 64, Direction::DeviceWrites, 1).unwrap();
    s.queue.push(addr(2), 64, Direction::DeviceWrites, 2).unwrap();
    s.queue.publish();
    s.device.complete(&[(0, 5), (0, 5), (3, 5)]);
    assert_eq!(s.queue.pop_used().unwrap().map(|c| c.token), Some(0));
    assert_eq!(s.queue.pop_used(), Err(UsedError::NotOutstanding { id: 0 }), "double completion");
    assert_eq!(s.queue.pop_used(), Err(UsedError::NotOutstanding { id: 3 }), "never posted");
    assert_eq!(s.queue.outstanding(), 2);
    assert_eq!(s.queue.num_free(), 2, "free stack corrupted by a refused completion");
}

#[test]
fn a_length_beyond_the_buffer_is_reported_with_the_token_and_frees_the_descriptor() {
    let mut s = setup(4);
    s.queue.push(addr(0), 2048, Direction::DeviceWrites, 77).unwrap();
    s.queue.push(addr(1), 2048, Direction::DeviceWrites, 78).unwrap();
    s.queue.publish();
    s.device.complete(&[(0, 2049), (1, 2048)]);
    assert_eq!(s.queue.pop_used(), Err(UsedError::BadLen { token: 77, len: 2049, posted: 2048 }));
    assert_eq!(s.queue.num_free(), 3, "the descriptor stays lost");
    assert_eq!(s.queue.pop_used().unwrap().map(|c| (c.token, c.len)), Some((78, 2048)), "exactly the buffer is fine");
}

#[test]
fn drain_returns_every_outstanding_token_once() {
    let mut s = setup(8);
    for t in 0..6 {
        s.queue.push(addr(t), 64, Direction::DeviceWrites, 500 + t).unwrap();
    }
    s.queue.publish();
    s.device.take_avail();
    s.device.complete(&[(1, 1), (4, 1)]);
    while s.queue.pop_used().unwrap().is_some() {}
    let mut drained = Vec::new();
    s.queue.drain_outstanding(|t| drained.push(t));
    drained.sort_unstable();
    assert_eq!(drained, [500, 502, 503, 505]);
    assert_eq!((s.queue.num_free(), s.queue.outstanding()), (8, 0));
    s.queue.drain_outstanding(|t| panic!("token {t} drained twice"));
}

/// Runs `rounds` rounds of push/publish/complete (reversed)/pop on a 4-entry queue: the 16-bit indices wrap
/// (65536 entries) and the ring position wraps every 4.
fn churn(rounds: u32) {
    let mut s = setup(4);
    let mut next_token = 0u32;
    for round in 0..rounds {
        let batch = round % 4 + 1;
        let mut tokens = HashMap::new();
        for _ in 0..batch {
            let id = s.queue.push(addr(next_token % 64), 64, Direction::DeviceWrites, next_token).unwrap();
            tokens.insert(id, next_token);
            next_token = next_token.wrapping_add(1);
        }
        s.queue.publish();
        let mut avail = s.device.take_avail();
        assert_eq!(avail.len(), batch as usize);
        avail.reverse();
        let elems: Vec<(u32, u32)> = avail.iter().map(|(id, _)| (u32::from(*id), round % 64 + 1)).collect();
        s.device.complete(&elems);
        for (id, _) in &avail {
            let c = s.queue.pop_used().unwrap().expect("completion missing");
            assert_eq!((c.id, c.token, c.len), (*id, tokens[id], round % 64 + 1), "round {round}");
        }
        assert_eq!(s.queue.pop_used(), Ok(None));
    }
    let (avail, used) = s.queue.indices();
    assert_eq!(avail, used);
    assert_eq!(s.device.avail_idx(), avail);
}

#[test]
#[cfg_attr(miri, ignore = "65536+ entries take minutes under miri; the stress test covers the memory model")]
fn indices_wrap_past_65535() {
    // 2.5 entries per round on average: 28,000 rounds pass index 65535.
    churn(28_000);
}

#[test]
fn short_churn_keeps_tokens_matched() {
    churn(if cfg!(miri) { 40 } else { 1000 });
}

/// Operations per proptest case.
const MAX_OPS: usize = 200;

#[derive(Clone, Debug)]
enum Op {
    Push(u32),
    Publish,
    /// The device takes what is published and completes the `n`-th oldest outstanding of its taken buffers.
    Complete(usize, u32),
    Pop,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1u32..3000).prop_map(Op::Push),
        2 => Just(Op::Publish),
        3 => (0usize..16, 0u32..3000).prop_map(|(n, len)| Op::Complete(n, len)),
        3 => Just(Op::Pop),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Against a model: every token comes back exactly once, with the length the device reported, or as `BadLen`
    /// when that exceeds what was posted; free counts and outstanding sets match.
    #[test]
    #[cfg_attr(miri, ignore = "proptest is slow under miri (7 s); the targeted tests and the stress test cover the \
                               same code there")]
    fn queue_matches_a_model(size_shift in 0u32..4, ops in proptest::collection::vec(op(), 1..MAX_OPS)) {
        let size = 1u16 << size_shift;
        let mut s = setup(size);
        let mut posted: HashMap<u16, (u32, u32)> = HashMap::new(); // id -> (token, len)
        let mut taken: Vec<u16> = Vec::new(); // ids the device holds, oldest first
        let mut completed: std::collections::VecDeque<(u16, u32)> = Default::default(); // (id, len) not yet popped
        let mut next_token = 0u32;
        let mut seen_tokens = HashSet::new();
        for op in ops {
            match op {
                Op::Push(len) => {
                    let r = s.queue.push(addr(next_token % 256), len, Direction::DeviceWrites, next_token);
                    if posted.len() == usize::from(size) {
                        prop_assert_eq!(r, Err(PushError::Full));
                    } else {
                        let id = r.unwrap();
                        prop_assert!(posted.insert(id, (next_token, len)).is_none(), "id {} handed out twice", id);
                        next_token += 1;
                    }
                }
                Op::Publish => {
                    s.queue.publish();
                }
                Op::Complete(n, len) => {
                    for (id, desc) in s.device.take_avail() {
                        prop_assert_eq!(desc.len, posted[&id].1);
                        taken.push(id);
                    }
                    if !taken.is_empty() {
                        let id = taken.remove(n % taken.len());
                        s.device.complete(&[(u32::from(id), len)]);
                        completed.push_back((id, len));
                    }
                }
                Op::Pop => {
                    let r = s.queue.pop_used();
                    match completed.pop_front() {
                        None => prop_assert_eq!(r, Ok(None)),
                        Some((id, len)) => {
                            let (token, posted_len) = posted.remove(&id).unwrap();
                            prop_assert!(seen_tokens.insert(token));
                            if len > posted_len {
                                prop_assert_eq!(r, Err(UsedError::BadLen { token, len, posted: posted_len }));
                            } else {
                                prop_assert_eq!(r, Ok(Some(Completion { token, len, id })));
                            }
                        }
                    }
                }
            }
            prop_assert_eq!(s.queue.outstanding(), posted.len());
            prop_assert_eq!(s.queue.num_free(), usize::from(size) - posted.len());
        }
        let mut drained = Vec::new();
        s.queue.drain_outstanding(|t| drained.push(t));
        let mut expected: Vec<u32> = posted.values().map(|p| p.0).collect();
        drained.sort_unstable();
        expected.sort_unstable();
        prop_assert_eq!(drained, expected);
    }
}

/// Advances a fresh queue's free-running indices to `target` with one-buffer round trips (nothing outstanding after).
fn advance_to(s: &mut common::Setup, target: u16) {
    while s.queue.indices().0 != target {
        let id = s.queue.push(addr(0), 64, Direction::DeviceWrites, 0).unwrap();
        s.queue.publish();
        s.device.take_avail();
        s.device.complete(&[(u32::from(id), 1)]);
        assert!(s.queue.pop_used().unwrap().is_some());
    }
    assert_eq!(s.queue.indices(), (target, target));
    assert_eq!(s.queue.outstanding(), 0);
}

#[test]
#[cfg_attr(miri, ignore = "65,000 round trips take minutes under miri")]
fn outstanding_entries_straddling_the_index_wrap_complete_out_of_order() {
    let mut s = setup(8);
    advance_to(&mut s, 65_533);
    // Eight buffers at indices 65533..=65540 (mod 65536: 65533, 65534, 65535, 0, 1, 2, 3, 4), ring positions 5..=12.
    for t in 0..8 {
        s.queue.push(addr(t), 2048, Direction::DeviceWrites, 1000 + t).unwrap();
    }
    assert_eq!(s.queue.unpublished(), 8, "unpublished count across the wrap");
    assert!(s.queue.publish());
    assert_eq!(s.device.avail_idx(), 5, "avail.idx wrapped");
    let avail = s.device.take_avail();
    assert_eq!(avail.len(), 8, "the device saw every entry across the wrap");
    // The device completes the post-wrap half first, in reverse, then the rest; used.idx crosses 65535 in the first
    // batch.
    let elems: Vec<(u32, u32)> = avail.iter().rev().map(|(id, _)| (u32::from(*id), 60)).collect();
    s.device.complete(&elems[..5]);
    assert_eq!(s.device.used_idx, 2);
    // One more than published, across the wrap: an overrun, nothing consumed.
    s.device.store_used_idx(6);
    assert_eq!(s.queue.pop_used(), Err(UsedError::IndexOverrun { used_idx: 6, last_used: 65_533, published: 5 }));
    s.device.store_used_idx(2);
    let tokens: Vec<u32> = std::iter::from_fn(|| s.queue.pop_used().unwrap()).map(|c| c.token).collect();
    assert_eq!(tokens, [1007, 1006, 1005, 1004, 1003]);
    assert_eq!(s.queue.outstanding(), 3);
    s.device.complete(&elems[5..]);
    let tokens: Vec<u32> = std::iter::from_fn(|| s.queue.pop_used().unwrap()).map(|c| c.token).collect();
    assert_eq!(tokens, [1002, 1001, 1000]);
    assert_eq!(s.queue.indices(), (5, 5));
    assert_eq!(s.queue.num_free(), 8);
}

#[test]
fn a_batch_of_pushes_is_one_publish_one_notification_and_one_index_step() {
    let mut s = setup(16);
    for t in 0..16 {
        s.queue.push(addr(t), 64, Direction::DeviceReads, t).unwrap();
    }
    assert_eq!(s.device.avail_idx(), 0);
    assert!(s.queue.publish(), "the batch wants one notification");
    assert_eq!(s.device.avail_idx(), 16, "one index store covering the whole batch");
    assert!(!s.queue.publish(), "a second publish of the same batch notifies again");
    let ids: Vec<u16> = s.device.take_avail().iter().map(|d| d.0).collect();
    assert_eq!(ids, (0..16).collect::<Vec<u16>>());
}

#[test]
fn no_notify_set_between_push_and_publish_is_respected_and_clearing_it_brings_notifications_back() {
    let mut s = setup(4);
    s.queue.push(addr(0), 64, Direction::DeviceReads, 0).unwrap();
    s.device.set_no_notify(true); // after the push: `publish` must read the flag, not a cached copy
    assert!(!s.queue.publish());
    s.device.set_no_notify(false);
    s.queue.push(addr(1), 64, Direction::DeviceReads, 1).unwrap();
    s.device.set_no_notify(true);
    s.device.set_no_notify(false);
    assert!(s.queue.publish(), "a cleared NO_NOTIFY must bring the notification back");
}

#[test]
fn a_full_ring_is_its_own_error_and_leaves_every_index_alone() {
    let mut s = setup(2);
    s.queue.push(addr(0), 64, Direction::DeviceReads, 0).unwrap();
    s.queue.push(addr(1), 64, Direction::DeviceReads, 1).unwrap();
    let before = (s.queue.indices(), s.queue.unpublished(), s.queue.num_free());
    assert_eq!(s.queue.push(addr(2), 64, Direction::DeviceReads, 2), Err(PushError::Full));
    assert_ne!(PushError::Full, PushError::ZeroLength);
    assert_eq!((s.queue.indices(), s.queue.unpublished(), s.queue.num_free()), before);
}

/// A device that completes a descriptor the driver pushed but has not published yet (its index is within the
/// published count because another buffer was published) is refused: `Unpublished`, no token comes back, the
/// descriptor stays outstanding (its ring entry is published later), and the legitimate completion still works.
#[test]
fn a_completion_of_a_pushed_but_unpublished_descriptor_is_refused() {
    let mut s = setup(4);
    let a = s.queue.push(addr(0), 2048, Direction::DeviceWrites, 10).unwrap();
    s.queue.publish();
    let b = s.queue.push(addr(1), 2048, Direction::DeviceWrites, 11).unwrap(); // not published
    s.device.take_avail();
    s.device.complete(&[(u32::from(b), 100)]); // the device "completes" b instead of a
    assert_eq!(s.queue.pop_used(), Err(UsedError::Unpublished { id: b }));
    assert_eq!(s.queue.outstanding(), 2, "b was released (its token would be handed out while still pending)");
    assert_eq!(s.queue.num_free(), 2);
    // The bogus entry used up one entry of the device's budget; once b is published, the completion of a still
    // works (the queue pair is reset after any device error in practice).
    s.queue.publish();
    s.device.take_avail();
    s.device.complete(&[(u32::from(a), 1)]);
    assert_eq!(s.queue.pop_used().unwrap().map(|c| (c.token, c.id)), Some((10, a)));
    assert_eq!(s.queue.outstanding(), 1, "b stays outstanding until a reset drains it");
}

/// The published window wraps with the 16-bit indices: a descriptor pushed just before `avail.idx` wraps is believed
/// once published, and one pushed after the wrap but unpublished is still refused.
#[test]
#[cfg_attr(miri, ignore = "65534 entries take minutes under miri; the check itself is covered by the test above")]
fn the_unpublished_check_survives_the_index_wrap() {
    let mut s = setup(4);
    // Advance both indices to 65534.
    for round in 0..(65534u32 / 2) {
        for t in 0..2 {
            s.queue.push(addr(t), 64, Direction::DeviceReads, round * 2 + t).unwrap();
        }
        s.queue.publish();
        let ids: Vec<(u32, u32)> = s.device.take_avail().iter().map(|x| (u32::from(x.0), 0)).collect();
        s.device.complete(&ids);
        while s.queue.pop_used().unwrap().is_some() {}
    }
    assert_eq!(s.queue.indices(), (65534, 65534));
    let a = s.queue.push(addr(0), 64, Direction::DeviceReads, 1).unwrap(); // position 65534
    let b = s.queue.push(addr(1), 64, Direction::DeviceReads, 2).unwrap(); // position 65535
    s.queue.publish();
    let c = s.queue.push(addr(2), 64, Direction::DeviceReads, 3).unwrap(); // position 0, unpublished
    s.device.take_avail();
    // Two completions (within the two published): b, pushed at 65535, is believed; c, at 0 after the wrap, is not.
    s.device.complete(&[(u32::from(b), 0), (u32::from(c), 0)]);
    assert_eq!(s.queue.pop_used().unwrap().map(|x| x.token), Some(2));
    assert_eq!(s.queue.pop_used(), Err(UsedError::Unpublished { id: c }));
    assert_eq!(s.queue.outstanding(), 2, "a and c");
    let _ = a;
}

/// A descriptor the device holds while many newer ones cycle (out of order) is still believed when it finally
/// completes: "published" is tracked per descriptor, not as a window of recent ring positions (a window check would
/// refuse it once more than `size` entries were published after it).
#[test]
fn a_long_held_descriptor_is_believed_after_many_newer_ones() {
    let mut s = setup(4);
    let held = s.queue.push(addr(0), 64, Direction::DeviceWrites, 7).unwrap();
    s.queue.publish();
    s.device.take_avail();
    for round in 0..100u32 {
        let id = s.queue.push(addr(1), 64, Direction::DeviceWrites, 1000 + round).unwrap();
        s.queue.publish();
        s.device.take_avail();
        s.device.complete(&[(u32::from(id), 1)]);
        assert_eq!(s.queue.pop_used().unwrap().map(|c| c.token), Some(1000 + round));
    }
    s.device.complete(&[(u32::from(held), 5)]);
    assert_eq!(s.queue.pop_used().unwrap().map(|c| (c.token, c.len)), Some((7, 5)));
}

#[test]
fn interrupts_toggle_the_avail_flag_only() {
    let mut s = setup(4);
    assert!(!s.queue.interrupts_enabled());
    s.queue.enable_interrupts();
    assert_eq!(s.device.avail_flags(), 0);
    assert!(s.queue.interrupts_enabled());
    assert_eq!((s.device.avail_idx(), s.queue.num_free()), (0, 4), "nothing else changed");
    s.queue.disable_interrupts();
    assert_eq!(s.device.avail_flags(), AVAIL_F_NO_INTERRUPT);
    assert!(!s.queue.interrupts_enabled());
}

#[test]
fn has_used_sees_completions_until_every_one_is_popped() {
    let mut s = setup(8);
    assert!(!s.queue.has_used());
    for t in 0..3 {
        s.queue.push(addr(t), 2048, Direction::DeviceWrites, t).unwrap();
    }
    s.queue.publish();
    assert!(!s.queue.has_used(), "published buffers are not completions");
    let ids: Vec<u16> = s.device.take_avail().iter().map(|d| d.0).collect();
    s.device.complete(&[(u32::from(ids[0]), 60), (u32::from(ids[1]), 60)]);
    assert!(s.queue.has_used());
    // One popped: the other is cached (`used_seen`), still waiting.
    assert!(s.queue.pop_used().unwrap().is_some());
    assert!(s.queue.has_used(), "a completion seen by the last load but not yet popped");
    assert!(s.queue.pop_used().unwrap().is_some());
    assert!(!s.queue.has_used());
    s.device.complete(&[(u32::from(ids[2]), 1)]);
    assert!(s.queue.has_used());
    assert!(s.queue.pop_used().unwrap().is_some());
    assert!(!s.queue.has_used());
}
