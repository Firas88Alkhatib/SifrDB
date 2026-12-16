//! The control queue (`virtio_core::ctrl`) against the simulated device of `common` (positions from the spec, not
//! from the crate): the two-descriptor chain, the ack, one command at a time across the ring's wrap, and every used
//! entry the device cannot legitimately write.

mod common;

use common::{Block, FakeDevice};
use virtio_core::{
    ctrl::{CtrlError, CtrlQueue},
    net::ctrl as net_ctrl,
    queue::{AVAIL_F_NO_INTERRUPT, RingLayout, UsedError, desc_flags},
};

struct Ctrl {
    queue: CtrlQueue,
    device: FakeDevice,
    _block: Block,
}

fn ctrl(size: u16) -> Ctrl {
    let layout = RingLayout::new(size).expect("power of two");
    let block = Block::new(layout.total());
    // SAFETY: page aligned, zeroed, `total()` bytes, outlives the queue (`Ctrl`'s field order); only the queue and the
    // fake device touch it.
    let queue = unsafe { CtrlQueue::new(block.ptr(), layout) }.expect("a queue of at least 2 entries");
    let device = FakeDevice::new(block.ptr(), layout);
    Ctrl { queue, device, _block: block }
}

const CMD: (u64, u32) = (0x1000, 4);
const ACK: (u64, u32) = (0x2000, 1);

#[test]
fn a_command_is_a_read_descriptor_chained_to_a_write_descriptor() {
    let mut c = ctrl(64);
    assert_eq!(c.device.avail_flags(), AVAIL_F_NO_INTERRUPT);
    assert!(!c.queue.in_flight());
    assert_eq!(c.queue.post(CMD, ACK), Ok(true), "the device did not ask for no notifications");
    assert!(c.queue.in_flight());
    let taken = c.device.take_avail();
    assert_eq!(taken.len(), 1, "one chain head per command");
    let (head, first) = taken[0];
    assert_eq!(head, 0);
    assert_eq!((first.addr, first.len, first.flags), (CMD.0, CMD.1, desc_flags::NEXT));
    let second = c.device.desc(first.next);
    assert_eq!((second.addr, second.len, second.flags), (ACK.0, ACK.1, desc_flags::WRITE));
    assert_eq!(c.queue.poll(), Ok(None), "no completion before the device answers");
    c.device.complete(&[(0, 1)]);
    assert_eq!(c.queue.poll(), Ok(Some(1)));
    assert!(!c.queue.in_flight());
    assert_eq!(c.queue.poll(), Ok(None), "a completion is returned once");
}

#[test]
fn one_command_at_a_time_and_bad_lengths_are_refused() {
    let mut c = ctrl(2);
    assert_eq!(c.queue.post(CMD, (ACK.0, 0)), Err(CtrlError::ZeroLength));
    assert_eq!(c.queue.post((CMD.0, 0), ACK), Err(CtrlError::ZeroLength));
    assert!(!c.queue.in_flight(), "a refused command left the queue busy");
    c.queue.post(CMD, ACK).unwrap();
    assert_eq!(c.queue.post(CMD, ACK), Err(CtrlError::Busy));
    assert_eq!(c.device.take_avail().len(), 1, "the refused command was published");
}

#[test]
fn no_notify_is_honoured() {
    let mut c = ctrl(4);
    c.device.set_no_notify(true);
    assert_eq!(c.queue.post(CMD, ACK), Ok(false));
}

/// More commands than ring entries: each takes the ring position after the last, across the 16-bit index wrap.
#[test]
fn commands_follow_each_other_around_the_ring_and_the_index_wrap() {
    let mut c = ctrl(4);
    // Under miri (slow: every access checked) the ring positions still wrap several times; the 16-bit index wrap is
    // left to the native run.
    let n: u32 = if cfg!(miri) { 40 } else { 70_000 };
    for i in 0..n {
        c.queue.post((CMD.0 + u64::from(i), CMD.1), ACK).unwrap();
        let taken = c.device.take_avail();
        assert_eq!(taken.len(), 1, "command {i}");
        assert_eq!(taken[0].1.addr, CMD.0 + u64::from(i));
        c.device.complete(&[(0, 1)]);
        assert_eq!(c.queue.poll(), Ok(Some(1)), "command {i}");
    }
    assert_eq!(c.device.avail_idx(), n as u16);
}

#[test]
fn a_device_that_completes_more_than_was_posted_is_an_index_overrun() {
    let mut c = ctrl(8);
    c.device.complete(&[(0, 1)]);
    assert!(matches!(c.queue.poll(), Err(UsedError::IndexOverrun { .. })), "a completion with nothing in flight");
    let mut c = ctrl(8);
    c.queue.post(CMD, ACK).unwrap();
    c.device.complete(&[(0, 1), (0, 1)]);
    assert!(matches!(c.queue.poll(), Err(UsedError::IndexOverrun { .. })));
}

#[test]
fn another_head_or_a_longer_ack_is_an_error() {
    let mut c = ctrl(8);
    c.queue.post(CMD, ACK).unwrap();
    c.device.complete(&[(1, 1)]);
    assert_eq!(c.queue.poll(), Err(UsedError::BadId { id: 1 }));
    let mut c = ctrl(8);
    c.queue.post(CMD, ACK).unwrap();
    c.device.complete(&[(0, 2)]);
    assert_eq!(c.queue.poll(), Err(UsedError::BadLen { token: 0, len: 2, posted: 1 }));
}

#[test]
fn a_queue_of_one_entry_cannot_hold_a_chain() {
    let layout = RingLayout::new(1).unwrap();
    let block = Block::new(layout.total());
    // SAFETY: as in `ctrl`.
    assert!(unsafe { CtrlQueue::new(block.ptr(), layout) }.is_none());
}

/// The bytes of `VQ_PAIRS_SET` as Linux's `virtnet_set_queues` sends them (`struct virtio_net_ctrl_mq` after the
/// `virtio_net_ctrl_hdr`: class 4, cmd 0, le16 pairs).
#[test]
fn vq_pairs_set_encodes_class_command_and_le16_pairs() {
    assert_eq!(net_ctrl::mq_vq_pairs_set(4), Some([4, 0, 4, 0]));
    assert_eq!(net_ctrl::mq_vq_pairs_set(0x0102), Some([4, 0, 0x02, 0x01]));
    assert_eq!(net_ctrl::mq_vq_pairs_set(1), Some([4, 0, 1, 0]));
    assert_eq!(net_ctrl::mq_vq_pairs_set(0x8000), Some([4, 0, 0, 0x80]));
    assert_eq!(net_ctrl::mq_vq_pairs_set(0), None);
    assert_eq!(net_ctrl::mq_vq_pairs_set(0x8001), None);
    assert_eq!((net_ctrl::ACK_OK, net_ctrl::ACK_ERR), (0, 1));
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): a device that refuses `VQ_PAIRS_SET` or never answers, with real command and ack buffers.

/// The device side of one command: the bytes it reads through the chain's first descriptor, and the ack it writes
/// through the second (host addresses: the tests pass pointers as device addresses).
fn device_answers(device: &mut FakeDevice, ack: Option<u8>) -> Vec<u8> {
    let taken = device.take_avail();
    assert_eq!(taken.len(), 1);
    let (head, first) = taken[0];
    assert_eq!(first.flags & desc_flags::NEXT, desc_flags::NEXT);
    assert_eq!(first.flags & desc_flags::WRITE, 0, "the command is device-readable only");
    // SAFETY: `first.addr` is the test's command buffer (alive for the whole test), `first.len` bytes.
    let cmd = unsafe { std::slice::from_raw_parts(first.addr as *const u8, first.len as usize) }.to_vec();
    let second = device.desc(first.next);
    assert_eq!(second.flags, desc_flags::WRITE, "the ack is the last, device-writable descriptor");
    match ack {
        Some(byte) => {
            // SAFETY: `second.addr` is the test's ack byte, alive for the whole test, not referenced meanwhile.
            unsafe { (second.addr as *mut u8).write_volatile(byte) };
            device.complete(&[(u32::from(head), 1)]);
        }
        None => device.complete(&[(u32::from(head), 0)]),
    }
    cmd
}

fn post_pairs_set(c: &mut Ctrl, pairs: u16, cmd: &mut [u8; 4], ack: &mut u8) {
    *cmd = net_ctrl::mq_vq_pairs_set(pairs).expect("a valid pair count");
    *ack = 0xFF;
    c.queue.post((cmd.as_ptr() as u64, 4), (std::ptr::from_mut(ack) as u64, 1)).expect("post");
}

/// The device reads exactly the 4 command bytes through the chain and its `ACK_ERR` reaches the driver's ack byte:
/// the driver sees one written byte and can tell a refusal from success; the queue is free for the next command.
#[test]
fn a_refused_vq_pairs_set_reaches_the_ack_byte_and_frees_the_queue() {
    let mut c = ctrl(16);
    let (mut cmd, mut ack) = ([0u8; 4], 0u8);
    post_pairs_set(&mut c, 8, &mut cmd, &mut ack);
    assert_eq!(device_answers(&mut c.device, Some(net_ctrl::ACK_ERR)), [4, 0, 8, 0]);
    assert_eq!(c.queue.poll(), Ok(Some(1)));
    // SAFETY: the device completed the chain; nothing writes the byte any more.
    assert_eq!(unsafe { std::ptr::from_ref(&ack).read_volatile() }, net_ctrl::ACK_ERR);
    assert!(!c.queue.in_flight());
    // The next command (a smaller count) goes out and is acknowledged.
    post_pairs_set(&mut c, 2, &mut cmd, &mut ack);
    assert_eq!(device_answers(&mut c.device, Some(net_ctrl::ACK_OK)), [4, 0, 2, 0]);
    assert_eq!(c.queue.poll(), Ok(Some(1)));
    // SAFETY: as above.
    assert_eq!(unsafe { std::ptr::from_ref(&ack).read_volatile() }, net_ctrl::ACK_OK);
}

/// A device that returns the chain without writing the ack: 0 bytes written, and the driver's sentinel is untouched
/// (the kernel then reports `Refused(0xFF)`, never success).
#[test]
fn a_completion_without_an_ack_byte_reports_zero_bytes() {
    let mut c = ctrl(4);
    let (mut cmd, mut ack) = ([0u8; 4], 0u8);
    post_pairs_set(&mut c, 4, &mut cmd, &mut ack);
    device_answers(&mut c.device, None);
    assert_eq!(c.queue.poll(), Ok(Some(0)));
    // SAFETY: as above.
    assert_eq!(unsafe { std::ptr::from_ref(&ack).read_volatile() }, 0xFF);
}

/// A device that never answers: every poll reports nothing (the caller's bounded wait gives up), no second command
/// may be posted while the first is out (its buffers stay lent), and a late answer is still taken exactly once.
#[test]
fn a_device_that_does_not_answer_keeps_the_command_in_flight_until_it_does() {
    let mut c = ctrl(16);
    let (mut cmd, mut ack) = ([0u8; 4], 0u8);
    post_pairs_set(&mut c, 4, &mut cmd, &mut ack);
    for _ in 0..10_000 {
        assert_eq!(c.queue.poll(), Ok(None));
    }
    assert!(c.queue.in_flight());
    assert_eq!(c.queue.post(CMD, ACK), Err(CtrlError::Busy), "a second command while the first is out");
    assert_eq!(c.device.avail_idx(), 1, "the refused command was published");
    assert_eq!(device_answers(&mut c.device, Some(net_ctrl::ACK_OK)), [4, 0, 4, 0]);
    assert_eq!(c.queue.poll(), Ok(Some(1)));
    assert_eq!(c.queue.poll(), Ok(None));
    assert!(!c.queue.in_flight());
}

/// A two-entry queue (the smallest that holds a chain) across the 16-bit index wrap: every command uses descriptors 0
/// and 1 and its own available-ring slot, and the used entry is read at the slot the device wrote.
#[test]
fn the_smallest_queue_keeps_working_across_the_index_wrap() {
    let mut c = ctrl(2);
    let (mut cmd, mut ack) = ([0u8; 4], 0u8);
    // Under miri the ring positions still wrap many times; the 16-bit index wrap is left to the native run (and to
    // `commands_follow_each_other_around_the_ring_and_the_index_wrap`).
    let n: u32 = if cfg!(miri) { 24 } else { 66_000 };
    for i in 0..n {
        let pairs = (i % 0x8000) as u16 + 1;
        post_pairs_set(&mut c, pairs, &mut cmd, &mut ack);
        let answer = if i % 3 == 0 { net_ctrl::ACK_ERR } else { net_ctrl::ACK_OK };
        assert_eq!(device_answers(&mut c.device, Some(answer)), [4, 0, pairs as u8, (pairs >> 8) as u8], "cmd {i}");
        assert_eq!(c.queue.poll(), Ok(Some(1)), "command {i}");
        // SAFETY: as above.
        assert_eq!(unsafe { std::ptr::from_ref(&ack).read_volatile() }, answer, "command {i}");
    }
    assert_eq!(c.device.avail_idx(), n as u16);
}
