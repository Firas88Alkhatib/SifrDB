//! Host tests of the transport steps (against a fake common configuration that models a modern virtio-pci device's
//! status and feature handshake), the net constants and the ring layout. The queue itself is tested against a fake
//! device in `tests/queue.rs` and `tests/stress.rs`.

extern crate std;

use core::cell::{Cell, RefCell};
use std::vec::Vec;

use crate::{
    feature,
    net::{
        self, MAX_FRAME, MIN_FRAME, MIN_RX_BUFFER, NET_HDR_LEN, NetHdr, REQUIRED_FEATURES, RxLenError,
        SUPPORTED_FEATURES, net_feature, rx_frame_len, tx_buffer_len,
    },
    queue::{MAX_QUEUE_SIZE, RING_ALIGN, RingLayout},
    status,
    transport::{
        self, CommonCfg, InitError, NO_VECTOR, QueueAddrs, common, device_features, disable_config_msix, driver_ok,
        enable_queue, enable_queue_with_vector, negotiate, notify_offset, queue_size, read_config, reset,
        select_features,
    },
};

/// What QEMU 8–10's virtio-net-pci (modern, user networking) offers: VERSION_1, ACCESS_PLATFORM off, RING_PACKED
/// (since 6.x as an option, offered here to check it is refused), EVENT_IDX, INDIRECT_DESC, and most net features.
const QEMU_OFFER: u64 = feature::VERSION_1
    | feature::EVENT_IDX
    | feature::INDIRECT_DESC
    | feature::RING_PACKED
    | net_feature::CSUM
    | net_feature::GUEST_CSUM
    | net_feature::MAC
    | net_feature::GUEST_TSO4
    | net_feature::GUEST_TSO6
    | net_feature::GUEST_ECN
    | net_feature::GUEST_UFO
    | net_feature::HOST_TSO4
    | net_feature::HOST_TSO6
    | net_feature::HOST_ECN
    | net_feature::HOST_UFO
    | net_feature::MRG_RXBUF
    | net_feature::STATUS
    | net_feature::CTRL_VQ
    | net_feature::CTRL_RX
    | net_feature::CTRL_VLAN
    | net_feature::GUEST_ANNOUNCE
    | net_feature::MQ;

#[derive(Clone, Copy, Debug, Default)]
struct FakeQueue {
    max: u16,
    size: u16,
    desc: u64,
    driver: u64,
    device: u64,
    msix: u16,
    enable: u16,
    notify_off: u16,
}

/// A modern virtio-pci common configuration with the device's side of the handshake.
struct FakeCommon {
    offered: u64,
    status: Cell<u8>,
    device_select: Cell<u32>,
    driver_select: Cell<u32>,
    driver_features: Cell<u64>,
    queue_select: Cell<u16>,
    queues: RefCell<Vec<FakeQueue>>,
    config_msix: Cell<u16>,
    /// Status reads that still return the old value after a reset write.
    reset_delay: Cell<u32>,
    /// FEATURES_OK is refused whatever the driver wrote.
    reject_features: bool,
    /// MSI-X vector registers ignore writes.
    sticky_msix: bool,
    /// MSI-X table entries: a queue vector at or past this reads back `NO_VECTOR` (QEMU `msix_vector_use` fails).
    msix_entries: Option<u16>,
    /// A queue vector reads back one more than what was written (a broken device).
    msix_off_by_one: bool,
    /// DRIVER_OK makes the device report DEVICE_NEEDS_RESET.
    needs_reset_on_ok: bool,
    /// The device ignores DRIVER_OK (it never reads back).
    ignore_driver_ok: bool,
    /// Offset of the last write if it was the low half of a 64-bit queue address (the high half must follow it).
    pending_low: Cell<Option<u16>>,
    /// Feature halves (bit 0 low, bit 1 high) the driver wrote since the last reset.
    feature_halves: Cell<u8>,
    /// `config_generation` changes on this many of its reads, then stays.
    generation_changes: Cell<u32>,
    generation: Cell<u8>,
    /// Every write: (offset, value).
    writes: RefCell<Vec<(u16, u64)>>,
}

impl FakeCommon {
    fn new(offered: u64, queue_max: &[u16]) -> FakeCommon {
        let queues = queue_max
            .iter()
            .enumerate()
            .map(|(i, &max)| FakeQueue { max, msix: 0, notify_off: i as u16 * 3, ..FakeQueue::default() })
            .collect();
        FakeCommon {
            offered,
            status: Cell::new(status::ACKNOWLEDGE | status::DRIVER | status::DRIVER_OK),
            device_select: Cell::new(0),
            driver_select: Cell::new(0),
            driver_features: Cell::new(0),
            queue_select: Cell::new(0),
            queues: RefCell::new(queues),
            config_msix: Cell::new(0),
            reset_delay: Cell::new(0),
            reject_features: false,
            sticky_msix: false,
            msix_entries: None,
            msix_off_by_one: false,
            needs_reset_on_ok: false,
            ignore_driver_ok: false,
            pending_low: Cell::new(None),
            feature_halves: Cell::new(0),
            generation_changes: Cell::new(0),
            generation: Cell::new(0),
            writes: RefCell::new(Vec::new()),
        }
    }

    fn qemu() -> FakeCommon {
        FakeCommon::new(QEMU_OFFER, &[256, 256, 64])
    }

    fn with_queue<R>(&self, f: impl FnOnce(&mut FakeQueue) -> R) -> Option<R> {
        self.queues.borrow_mut().get_mut(usize::from(self.queue_select.get())).map(f)
    }

    fn status_writes(&self) -> Vec<u8> {
        self.writes.borrow().iter().filter(|w| w.0 == common::DEVICE_STATUS).map(|w| w.1 as u8).collect()
    }

    /// Index in the write log of the first write to `offset` (after `from`).
    fn first_write(&self, offset: u16, from: usize) -> Option<usize> {
        self.writes.borrow().iter().skip(from).position(|w| w.0 == offset).map(|i| i + from)
    }

    fn queue(&self, i: usize) -> FakeQueue {
        self.queues.borrow()[i]
    }

    /// Logs a write; any write ends a pending 64-bit low half.
    fn log_write(&self, offset: u16, value: u64) {
        self.pending_low.set(None);
        self.writes.borrow_mut().push((offset, value));
    }

    /// Queue configuration happens after FEATURES_OK, before DRIVER_OK (3.1.1 step 7), on a queue not yet enabled.
    fn check_queue_config_window(&self, offset: u16) {
        let s = self.status.get();
        assert!(s & status::FEATURES_OK != 0, "queue register {offset:#x} written before FEATURES_OK");
        assert!(s & status::DRIVER_OK == 0, "queue register {offset:#x} written after DRIVER_OK");
        assert_ne!(self.with_queue(|q| q.enable), Some(1), "queue register {offset:#x} written after queue_enable");
    }

    /// Brings the fake to FEATURES_OK the way a driver would (tests of the queue steps start here).
    fn negotiated(self) -> FakeCommon {
        reset(&self, || true).unwrap();
        negotiate(&self, SUPPORTED_FEATURES, REQUIRED_FEATURES).unwrap();
        self
    }
}

impl CommonCfg for FakeCommon {
    fn read_u8(&self, offset: u16) -> u8 {
        match offset {
            common::DEVICE_STATUS => {
                let delay = self.reset_delay.get();
                if delay > 0 {
                    self.reset_delay.set(delay - 1);
                    return status::DRIVER_OK;
                }
                self.status.get()
            }
            common::CONFIG_GENERATION => {
                let left = self.generation_changes.get();
                if left > 0 {
                    self.generation_changes.set(left - 1);
                    self.generation.set(self.generation.get().wrapping_add(1));
                }
                self.generation.get()
            }
            _ => panic!("8-bit read of {offset:#x}"),
        }
    }

    fn read_u16(&self, offset: u16) -> u16 {
        match offset {
            common::CONFIG_MSIX_VECTOR => self.config_msix.get(),
            common::NUM_QUEUES => self.queues.borrow().len() as u16,
            common::QUEUE_SELECT => self.queue_select.get(),
            common::QUEUE_SIZE => self.with_queue(|q| if q.size != 0 { q.size } else { q.max }).unwrap_or(0),
            common::QUEUE_MSIX_VECTOR => self.with_queue(|q| q.msix).unwrap_or(NO_VECTOR),
            common::QUEUE_ENABLE => self.with_queue(|q| q.enable).unwrap_or(0),
            common::QUEUE_NOTIFY_OFF => self.with_queue(|q| q.notify_off).unwrap_or(0),
            _ => panic!("16-bit read of {offset:#x}"),
        }
    }

    fn read_u32(&self, offset: u16) -> u32 {
        match offset {
            common::DEVICE_FEATURE => match self.device_select.get() {
                0 => self.offered as u32,
                1 => (self.offered >> 32) as u32,
                _ => 0,
            },
            common::DEVICE_FEATURE_SELECT => self.device_select.get(),
            common::DRIVER_FEATURE_SELECT => self.driver_select.get(),
            _ => panic!("32-bit read of {offset:#x}"),
        }
    }

    fn write_u8(&self, offset: u16, value: u8) {
        self.log_write(offset, value.into());
        assert_eq!(offset, common::DEVICE_STATUS, "8-bit write of {offset:#x}");
        if value == 0 {
            // Reset: everything back to defaults (the delay models a device that takes a while).
            self.status.set(0);
            self.driver_features.set(0);
            self.feature_halves.set(0);
            for q in self.queues.borrow_mut().iter_mut() {
                *q = FakeQueue { max: q.max, notify_off: q.notify_off, ..FakeQueue::default() };
            }
            return;
        }
        // 3.1.1: the driver only ever adds status bits (FAILED included), each step after the one before it.
        let old = self.status.get();
        assert_eq!(value & old, old, "status write {value:#x} clears bits of {old:#x} without a reset");
        let new = value & !old;
        assert!(new & status::DRIVER == 0 || value & status::ACKNOWLEDGE != 0, "DRIVER before ACKNOWLEDGE");
        assert!(new & status::FEATURES_OK == 0 || value & status::DRIVER != 0, "FEATURES_OK before DRIVER");
        assert!(new & status::DRIVER_OK == 0 || value & status::FEATURES_OK != 0, "DRIVER_OK before FEATURES_OK");
        if value & status::FEATURES_OK != 0 && old & status::FEATURES_OK == 0 {
            assert_eq!(self.feature_halves.get(), 0b11, "FEATURES_OK before both driver feature halves were written");
        }
        let mut v = value;
        if v & status::FEATURES_OK != 0 {
            let ok = !self.reject_features && self.driver_features.get() & !self.offered == 0;
            if !ok {
                v &= !status::FEATURES_OK;
            }
        }
        if v & status::DRIVER_OK != 0 && self.needs_reset_on_ok {
            v |= status::DEVICE_NEEDS_RESET;
        }
        if self.ignore_driver_ok {
            v &= !status::DRIVER_OK;
        }
        self.status.set(v);
    }

    fn write_u16(&self, offset: u16, value: u16) {
        self.log_write(offset, value.into());
        if matches!(offset, common::QUEUE_SIZE | common::QUEUE_MSIX_VECTOR | common::QUEUE_ENABLE) {
            self.check_queue_config_window(offset);
        }
        match offset {
            common::CONFIG_MSIX_VECTOR if !self.sticky_msix => self.config_msix.set(value),
            common::CONFIG_MSIX_VECTOR => {}
            common::QUEUE_SELECT => self.queue_select.set(value),
            common::QUEUE_SIZE => {
                self.with_queue(|q| {
                    // 2.7: a split queue's size is a power of two, and at most what the device offers (4.1.4.3.2).
                    assert!(value.is_power_of_two() && value <= q.max, "queue_size {value} (device max {})", q.max);
                    q.size = value;
                });
            }
            common::QUEUE_MSIX_VECTOR => {
                let sticky = self.sticky_msix;
                let mapped = match self.msix_entries {
                    Some(n) if value != NO_VECTOR && value >= n => NO_VECTOR,
                    _ if self.msix_off_by_one && value != NO_VECTOR => value + 1,
                    _ => value,
                };
                self.with_queue(|q| {
                    if !sticky {
                        q.msix = mapped;
                    }
                });
            }
            common::QUEUE_ENABLE => {
                assert_eq!(value, 1, "4.1.4.3.2: the driver MUST NOT write a 0 to queue_enable");
                self.with_queue(|q| {
                    // Everything the device needs is configured before the queue is enabled (4.1.4.3.2).
                    assert!(q.size.is_power_of_two(), "queue enabled without a size");
                    assert!(q.desc != 0 && q.driver != 0 && q.device != 0, "queue enabled before its addresses");
                    assert!(q.desc % 16 == 0 && q.driver % 2 == 0 && q.device % 4 == 0, "misaligned ring (2.7)");
                    q.enable = value;
                });
            }
            _ => panic!("16-bit write of {offset:#x}"),
        }
    }

    fn write_u32(&self, offset: u16, value: u32) {
        let pending_low = self.pending_low.get();
        self.log_write(offset, value.into());
        let set_half = |old: u64, high: bool| {
            if high { old & 0xFFFF_FFFF | u64::from(value) << 32 } else { old & !0xFFFF_FFFF | u64::from(value) }
        };
        match offset {
            common::DEVICE_FEATURE_SELECT => self.device_select.set(value),
            common::DRIVER_FEATURE_SELECT => self.driver_select.set(value),
            common::DRIVER_FEATURE => {
                assert!(
                    self.status.get() & status::DRIVER != 0 && self.status.get() & status::FEATURES_OK == 0,
                    "driver features written outside the DRIVER..FEATURES_OK window"
                );
                let high = self.driver_select.get() == 1;
                let offered = if high { (self.offered >> 32) as u32 } else { self.offered as u32 };
                // 2.2.1: the driver MUST NOT accept a feature the device did not offer.
                assert_eq!(value & !offered, 0, "accepted features {value:#x} not offered (select {})", u8::from(high));
                self.feature_halves.set(self.feature_halves.get() | if high { 2 } else { 1 });
                self.driver_features.set(set_half(self.driver_features.get(), high));
            }
            o if (common::QUEUE_DESC..common::QUEUE_DEVICE + 8).contains(&o) => {
                let field = (o - common::QUEUE_DESC) / 8;
                let high = (o - common::QUEUE_DESC) % 8 == 4;
                self.check_queue_config_window(o);
                if high {
                    assert_eq!(pending_low, Some(o - 4), "high half of {:#x} not right after its low half", o - 4);
                } else {
                    self.pending_low.set(Some(o));
                }
                self.with_queue(|q| {
                    let slot = match field {
                        0 => &mut q.desc,
                        1 => &mut q.driver,
                        _ => &mut q.device,
                    };
                    *slot = set_half(*slot, high);
                });
            }
            _ => panic!("32-bit write of {offset:#x}"),
        }
    }
}

#[test]
fn common_cfg_struct_is_0x38_bytes_and_offsets_follow_the_spec() {
    assert_eq!(common::LEN, 0x38);
    assert_eq!(core::mem::align_of::<transport::CommonCfgLayout>(), 8);
}

#[test]
fn reset_waits_until_status_reads_zero() {
    let cfg = FakeCommon::qemu();
    cfg.reset_delay.set(3);
    let mut waits = 0;
    assert_eq!(
        reset(&cfg, || {
            waits += 1;
            true
        }),
        Ok(())
    );
    assert_eq!(waits, 3, "one wait per non-zero read");
    assert_eq!(cfg.status_writes(), [0]);
}

#[test]
fn reset_times_out_when_the_device_never_clears_its_status() {
    let cfg = FakeCommon::qemu();
    cfg.reset_delay.set(u32::MAX);
    let mut budget = 5;
    let r = reset(&cfg, || {
        budget -= 1;
        budget > 0
    });
    assert_eq!(r, Err(InitError::ResetTimeout));
    assert_eq!(budget, 0);
}

#[test]
fn negotiation_accepts_exactly_version_1_mac_and_status_from_qemus_offer() {
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    let accepted = negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES).unwrap();
    assert_eq!(accepted, feature::VERSION_1 | net_feature::MAC | net_feature::STATUS);
    assert_eq!(cfg.driver_features.get(), accepted, "both halves written");
    for refused in [
        net_feature::MRG_RXBUF,
        net_feature::CTRL_VQ,
        net_feature::MQ,
        net_feature::CSUM,
        net_feature::GUEST_TSO4,
        feature::EVENT_IDX,
        feature::INDIRECT_DESC,
        feature::RING_PACKED,
        feature::ACCESS_PLATFORM,
    ] {
        assert_eq!(accepted & refused, 0, "{refused:#x} accepted");
    }
    let s = status::ACKNOWLEDGE | status::DRIVER;
    assert_eq!(cfg.status_writes(), [0, status::ACKNOWLEDGE, s, s | status::FEATURES_OK]);
    assert_eq!(transport::device_status(&cfg), s | status::FEATURES_OK);
}

/// With multiqueue wanted, QEMU's `mq=on` offer adds exactly `CTRL_VQ | MQ`; its default offer (`ctrl_vq=on`,
/// `mq=off`) adds nothing (the control queue alone is of no use); a device breaking 5.1.3.1 (`MQ` without `CTRL_VQ`)
/// gets one pair; without multiqueue wanted nothing changes.
#[test]
fn multiqueue_takes_ctrl_vq_and_mq_together_or_neither() {
    let base = feature::VERSION_1 | net_feature::MAC | net_feature::STATUS;
    assert_eq!(net::accept_features(QEMU_OFFER, true), base | net_feature::CTRL_VQ | net_feature::MQ);
    assert_eq!(net::accept_features(QEMU_OFFER & !net_feature::MQ, true), base, "ctrl_vq alone");
    assert_eq!(net::accept_features(QEMU_OFFER & !net_feature::CTRL_VQ, true), base, "MQ without CTRL_VQ");
    assert_eq!(net::accept_features(QEMU_OFFER, false), base);
    assert_eq!(net::accept_features(0, true), 0);
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    let accepted = transport::negotiate_with(&cfg, |offered| {
        select_features(offered, net::accept_features(offered, true), REQUIRED_FEATURES)
    })
    .unwrap();
    assert_eq!(accepted, base | net::MQ_FEATURES);
    assert_eq!(cfg.driver_features.get(), accepted);
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    let refused = transport::negotiate_with(&cfg, |_| Err(InitError::MissingFeatures(1)));
    assert_eq!(refused, Err(InitError::MissingFeatures(1)));
    assert_ne!(transport::device_status(&cfg) & status::FAILED, 0, "a refusing select leaves the device FAILED");
}

/// Queue indices of 5.1.2, checked against Linux `virtio_net.c` (`rxq2vq(i) = 2i`, `txq2vq(i) = 2i + 1`, the control
/// queue last at `2 · max_queue_pairs`): the control queue follows the device's maximum, not the pairs in use.
#[test]
fn queue_indices_follow_the_spec_and_the_control_queue_follows_the_maximum() {
    assert_eq!((net::rx_queue(0), net::tx_queue(0)), (Some(net::RX_QUEUE), Some(net::TX_QUEUE)));
    assert_eq!((net::rx_queue(3), net::tx_queue(3)), (Some(6), Some(7)));
    assert_eq!((net::rx_queue(0x7FFF), net::tx_queue(0x7FFF)), (Some(0xFFFE), Some(0xFFFF)));
    assert_eq!((net::rx_queue(0x8000), net::tx_queue(0x8000)), (None, None));
    assert_eq!(net::ctrl_queue(4), Some(8));
    assert_eq!(net::ctrl_queue(1), Some(2));
    assert_eq!(net::ctrl_queue(0x7FFF), Some(0xFFFE));
    assert_eq!(net::ctrl_queue(0x8000), None, "index 0x10000 does not fit queue_select");
    assert_eq!(net::ctrl_queue(0), None, "0 pairs is not a valid maximum");
    assert!(net::valid_max_pairs(1) && net::valid_max_pairs(0x8000));
    assert!(!net::valid_max_pairs(0) && !net::valid_max_pairs(0x8001));
    assert_eq!(net::config::MAX_VIRTQUEUE_PAIRS, 8);
    assert_eq!(net::config::LEN_MQ, 10);
}

#[test]
fn pairs_to_use_is_the_wanted_count_capped_by_the_device_and_at_least_one() {
    assert_eq!(net::pairs_to_use(4, 4), 4);
    assert_eq!(net::pairs_to_use(4, 2), 2);
    assert_eq!(net::pairs_to_use(2, 8), 2);
    assert_eq!(net::pairs_to_use(4, 1), 1);
    assert_eq!(net::pairs_to_use(0, 8), 1);
    assert_eq!(net::pairs_to_use(4, 0), 1);
}

#[test]
fn negotiation_without_status_still_works() {
    let cfg = FakeCommon::new(QEMU_OFFER & !net_feature::STATUS, &[256, 256]);
    reset(&cfg, || true).unwrap();
    assert_eq!(negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES), Ok(feature::VERSION_1 | net_feature::MAC));
}

#[test]
fn a_legacy_only_device_is_refused_and_marked_failed() {
    for missing in [feature::VERSION_1, net_feature::MAC, feature::VERSION_1 | net_feature::MAC] {
        let cfg = FakeCommon::new(QEMU_OFFER & !missing, &[256, 256]);
        reset(&cfg, || true).unwrap();
        assert_eq!(negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES), Err(InitError::MissingFeatures(missing)));
        assert!(transport::device_status(&cfg) & status::FAILED != 0);
        assert!(cfg.first_write(common::DRIVER_FEATURE, 0).is_none(), "features written after a refusal");
    }
}

#[test]
fn features_ok_not_sticking_is_an_error_and_marks_failed() {
    let mut cfg = FakeCommon::qemu();
    cfg.reject_features = true;
    reset(&cfg, || true).unwrap();
    assert_eq!(negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES), Err(InitError::FeaturesRejected));
    let s = transport::device_status(&cfg);
    assert!(s & status::FAILED != 0 && s & status::FEATURES_OK == 0, "status {s:#x}");
}

#[test]
fn device_features_reads_both_halves() {
    let cfg = FakeCommon::qemu();
    assert_eq!(device_features(&cfg), QEMU_OFFER);
}

#[test]
fn select_features_masks_and_checks_requirements() {
    assert_eq!(select_features(0b1110, 0b0110, 0b0100), Ok(0b0110));
    assert_eq!(select_features(0b1010, 0b0110, 0b0100), Err(InitError::MissingFeatures(0b0100)));
    assert_eq!(select_features(u64::MAX, 0, 0), Ok(0));
}

#[test]
fn queue_size_caps_at_our_maximum_and_rounds_down_to_a_power_of_two() {
    let cfg = FakeCommon::new(QEMU_OFFER, &[256, 1024, 100, 1, 0xFFFF, 0]).negotiated();
    assert_eq!(queue_size(&cfg, 0, 256), Ok(256));
    assert_eq!(queue_size(&cfg, 1, 256), Ok(256));
    assert_eq!(cfg.queue_select.get(), 1, "queue selected");
    assert_eq!(queue_size(&cfg, 1, 4096), Ok(1024));
    assert_eq!(queue_size(&cfg, 2, 256), Ok(64));
    assert_eq!(queue_size(&cfg, 3, 256), Ok(1));
    assert_eq!(queue_size(&cfg, 4, MAX_QUEUE_SIZE), Ok(MAX_QUEUE_SIZE));
    assert_eq!(queue_size(&cfg, 0, 200), Ok(128), "our maximum is rounded down too");
    assert_eq!(transport::device_status(&cfg) & status::FAILED, 0);
    assert_eq!(queue_size(&cfg, 5, 256), Err(InitError::QueueMissing(5)));
    assert!(transport::device_status(&cfg) & status::FAILED != 0);
}

#[test]
fn a_queue_past_num_queues_is_missing() {
    let cfg = FakeCommon::new(QEMU_OFFER, &[256, 256]).negotiated();
    assert_eq!(queue_size(&cfg, 7, 256), Err(InitError::QueueMissing(7)));
}

#[test]
fn enable_queue_writes_addresses_low_half_first_and_enables_last() {
    let cfg = FakeCommon::qemu().negotiated();
    let addrs = QueueAddrs { desc: 0x1_2345_6000, driver: 0x1_2345_7000, device: 0x2_0000_0040 };
    let start = cfg.writes.borrow().len();
    let notify_off = enable_queue(&cfg, 2, 64, addrs).unwrap();
    assert_eq!(notify_off, 6);
    let q = cfg.queue(2);
    assert_eq!(
        (q.size, q.desc, q.driver, q.device, q.msix, q.enable),
        (64, addrs.desc, addrs.driver, addrs.device, NO_VECTOR, 1)
    );
    let writes = cfg.writes.borrow()[start..].to_vec();
    assert_eq!(writes.first(), Some(&(common::QUEUE_SELECT, 2)), "selects the queue first");
    assert_eq!(writes.last(), Some(&(common::QUEUE_ENABLE, 1)), "queue_enable must be the last write");
    let lo = writes.iter().position(|w| *w == (common::QUEUE_DESC, addrs.desc & 0xFFFF_FFFF)).unwrap();
    let hi = writes.iter().position(|w| *w == (common::QUEUE_DESC + 4, addrs.desc >> 32)).unwrap();
    assert!(lo < hi, "low half first");
    assert!(writes.iter().all(|w| w.0 != common::DEVICE_STATUS));
    assert_eq!(cfg.queue(0).enable, 0, "other queues untouched");
}

#[test]
fn an_msix_vector_that_does_not_read_back_no_vector_fails_before_enable() {
    let cfg = FakeCommon { sticky_msix: true, ..FakeCommon::qemu() }.negotiated();
    let addrs = QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3000 };
    assert_eq!(enable_queue(&cfg, 0, 256, addrs), Err(InitError::MsixVector(Some(0))));
    assert_eq!(cfg.queue(0).enable, 0, "enabled despite the error");
    assert!(transport::device_status(&cfg) & status::FAILED != 0);
    let cfg2 = FakeCommon { sticky_msix: true, ..FakeCommon::qemu() };
    assert_eq!(disable_config_msix(&cfg2), Err(InitError::MsixVector(None)));
}

#[test]
fn a_queue_vector_the_device_takes_is_returned_and_set_before_enable() {
    let cfg = FakeCommon { msix_entries: Some(3), ..FakeCommon::qemu() }.negotiated();
    let addrs = QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3000 };
    let start = cfg.writes.borrow().len();
    assert_eq!(enable_queue_with_vector(&cfg, 2, 64, addrs, 2), Ok((6, Some(2))));
    assert_eq!((cfg.queue(2).msix, cfg.queue(2).enable), (2, 1));
    let writes = cfg.writes.borrow()[start..].to_vec();
    let vector = writes.iter().position(|w| *w == (common::QUEUE_MSIX_VECTOR, 2)).unwrap();
    assert!(vector < writes.len() - 1 && writes.last() == Some(&(common::QUEUE_ENABLE, 1)), "vector before enable");
    assert_eq!(transport::device_status(&cfg) & status::FAILED, 0);
}

#[test]
fn a_queue_vector_the_device_cannot_map_leaves_the_queue_without_interrupts() {
    // 4.1.4.3 / 4.1.5.1.2: past the table the device answers NO_VECTOR; the queue still works, polled.
    let cfg = FakeCommon { msix_entries: Some(2), ..FakeCommon::qemu() }.negotiated();
    let addrs = QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3000 };
    assert_eq!(enable_queue_with_vector(&cfg, 1, 64, addrs, 2), Ok((3, None)));
    assert_eq!((cfg.queue(1).msix, cfg.queue(1).enable), (NO_VECTOR, 1));
    assert_eq!(transport::device_status(&cfg) & status::FAILED, 0);
}

#[test]
fn a_queue_vector_read_back_as_another_value_fails_before_enable() {
    let addrs = QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3000 };
    let cfg = FakeCommon { msix_off_by_one: true, ..FakeCommon::qemu() }.negotiated();
    assert_eq!(enable_queue_with_vector(&cfg, 0, 64, addrs, 0), Err(InitError::MsixVector(Some(0))));
    assert_eq!(cfg.queue(0).enable, 0);
    assert!(transport::device_status(&cfg) & status::FAILED != 0);
    // A device that keeps an old vector when told NO_VECTOR fails too (`enable_queue`'s rule).
    let cfg = FakeCommon { sticky_msix: true, ..FakeCommon::qemu() }.negotiated();
    assert_eq!(enable_queue_with_vector(&cfg, 0, 64, addrs, NO_VECTOR), Err(InitError::MsixVector(Some(0))));
}

#[test]
fn config_msix_is_disabled() {
    let cfg = FakeCommon::qemu();
    assert_eq!(disable_config_msix(&cfg), Ok(()));
    assert_eq!(cfg.config_msix.get(), NO_VECTOR);
}

#[test]
fn driver_ok_sets_the_bit_and_reports_a_device_that_needs_reset() {
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES).unwrap();
    assert_eq!(driver_ok(&cfg), Ok(()));
    let all = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK;
    assert_eq!(transport::device_status(&cfg), all);

    let mut cfg = FakeCommon::qemu();
    cfg.needs_reset_on_ok = true;
    reset(&cfg, || true).unwrap();
    negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES).unwrap();
    let e = driver_ok(&cfg).unwrap_err();
    assert_eq!(e, InitError::DeviceError(all | status::DEVICE_NEEDS_RESET));
    assert!(transport::device_status(&cfg) & status::FAILED != 0);
}

#[test]
fn the_whole_sequence_follows_3_1_1_in_order() {
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES).unwrap();
    disable_config_msix(&cfg).unwrap();
    for (i, base) in [(0u16, 0x10_0000u64), (1, 0x20_0000)] {
        let size = queue_size(&cfg, i, 256).unwrap();
        enable_queue(&cfg, i, size, QueueAddrs { desc: base, driver: base + 0x1000, device: base + 0x2000 }).unwrap();
    }
    driver_ok(&cfg).unwrap();
    let writes = cfg.writes.borrow().clone();
    let pos = |w: (u16, u64)| writes.iter().position(|x| *x == w).unwrap_or_else(|| panic!("{w:?} not written"));
    let features_ok =
        pos((common::DEVICE_STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK)));
    let first_queue = cfg.first_write(common::QUEUE_SELECT, 0).unwrap();
    let ok = writes.iter().rposition(|w| w.0 == common::DEVICE_STATUS).unwrap();
    assert!(features_ok < first_queue, "queues configured before FEATURES_OK");
    assert_eq!(writes[ok].1 as u8 & status::DRIVER_OK, status::DRIVER_OK);
    assert!(writes.iter().rposition(|w| w.0 == common::QUEUE_ENABLE).unwrap() < ok, "DRIVER_OK before a queue");
    assert_eq!(cfg.queue(0).enable + cfg.queue(1).enable, 2);
    assert_eq!(cfg.queue(2).enable, 0);
}

#[test]
fn read_config_retries_until_the_generation_is_stable() {
    let cfg = FakeCommon::qemu();
    let mut reads = 0;
    assert_eq!(
        read_config(&cfg, || {
            reads += 1;
            reads
        }),
        Ok(1)
    );
    cfg.generation_changes.set(2);
    reads = 0;
    // The generation changes on the two reads around value 1; the second try is stable.
    let v = read_config(&cfg, || {
        reads += 1;
        reads
    });
    assert_eq!(v, Ok(2));
    cfg.generation_changes.set(1);
    reads = 0;
    // One change, seen by the first try's "before" read only: that try is already stable.
    let v = read_config(&cfg, || {
        reads += 1;
        reads
    });
    assert_eq!(v, Ok(1));
    cfg.generation_changes.set(u32::MAX);
    assert_eq!(read_config(&cfg, || ()), Err(InitError::ConfigUnstable));
}

#[test]
fn notify_offsets_follow_the_multiplier_and_stay_inside_the_capability() {
    assert_eq!(notify_offset(0x3000, 0x1000, 4, 0), Some(0x3000));
    assert_eq!(notify_offset(0x3000, 0x1000, 4, 1), Some(0x3004));
    assert_eq!(notify_offset(0x3000, 0x1000, 4, 0x3FF), Some(0x3FFC));
    assert_eq!(notify_offset(0x3000, 0x1000, 4, 0x400), None, "past the capability");
    assert_eq!(notify_offset(0x3000, 2, 0, 0xFFFF), Some(0x3000), "multiplier 0: one shared register");
    assert_eq!(notify_offset(0x3000, 1, 0, 0), None, "a 2-byte register in a 1-byte capability");
    assert_eq!(notify_offset(u32::MAX, u32::MAX, u32::MAX, u16::MAX), None);
    assert_eq!(notify_offset(u32::MAX - 1, 2, 4, 0), Some(u64::from(u32::MAX - 1)), "no u32 overflow");
}

#[test]
fn net_header_is_12_bytes_with_num_buffers_last() {
    assert_eq!(NET_HDR_LEN, 12);
    assert_eq!(core::mem::offset_of!(NetHdr, hdr_len), 2);
    assert_eq!(core::mem::offset_of!(NetHdr, csum_offset), 8);
    assert_eq!(core::mem::offset_of!(NetHdr, num_buffers), 10);
    assert_eq!(MIN_RX_BUFFER, 1526);
    assert_eq!((net::config::MAC, net::config::STATUS), (0, 6));
    assert_eq!((net::RX_QUEUE, net::TX_QUEUE), (0, 1));
}

#[test]
fn transmit_lengths_pad_runts_and_refuse_oversized_frames() {
    assert_eq!(tx_buffer_len(0), Some(NET_HDR_LEN + MIN_FRAME));
    assert_eq!(tx_buffer_len(42), Some(72), "an ARP request is padded to 60");
    assert_eq!(tx_buffer_len(59), Some(72));
    assert_eq!(tx_buffer_len(60), Some(72));
    assert_eq!(tx_buffer_len(61), Some(73));
    assert_eq!(tx_buffer_len(MAX_FRAME), Some(1526));
    assert_eq!(tx_buffer_len(MAX_FRAME + 1), None);
}

#[test]
fn receive_lengths_need_a_header_and_fit_the_buffer() {
    assert_eq!(rx_frame_len(12, 2048), Ok(0));
    assert_eq!(rx_frame_len(12 + 60, 2048), Ok(60));
    assert_eq!(rx_frame_len(2048, 2048), Ok(2036));
    assert_eq!(rx_frame_len(2049, 2048), Err(RxLenError::Overflow));
    assert_eq!(rx_frame_len(11, 2048), Err(RxLenError::NoHeader));
    assert_eq!(rx_frame_len(0, 2048), Err(RxLenError::NoHeader));
    assert_eq!(rx_frame_len(u32::MAX, 2048), Err(RxLenError::Overflow));
}

#[test]
fn ring_layout_of_256_entries_matches_the_spec_sizes() {
    let l = RingLayout::new(256).unwrap();
    assert_eq!(l.size(), 256);
    assert_eq!(l.desc_offset(), 0);
    assert_eq!(l.avail_offset(), 16 * 256, "descriptor table: 16 bytes each");
    // avail: flags, idx, ring[256], used_event = 6 + 2·256 = 518 bytes, ends at 4614; used on the next line.
    assert_eq!(l.used_offset(), 4672);
    assert_eq!(l.device_bytes(), 4672 + 6 + 8 * 256);
    assert!(l.total() >= l.device_bytes() + 10 * 256, "bookkeeping after the rings");
    assert!(l.total() <= 3 * 4096, "fits three pages");
}

#[test]
fn ring_layouts_are_aligned_disjoint_and_only_for_powers_of_two() {
    for shift in 0..=15 {
        let n = 1u16 << shift;
        let l = RingLayout::new(n).unwrap();
        let n = usize::from(n);
        assert_eq!(l.avail_offset() % 2, 0);
        assert_eq!(l.used_offset() % RING_ALIGN, 0, "used ring on its own line");
        assert!(l.avail_offset() >= 16 * n);
        assert!(l.used_offset() >= l.avail_offset() + 6 + 2 * n, "avail and used overlap at {n}");
        assert!(l.total() >= l.device_bytes() + 10 * n);
        assert!(l.used_offset() / 64 > (l.avail_offset() + 6 + 2 * n - 1) / 64, "used shares avail's line at {n}");
    }
    for bad in [0, 3, 100, 255, 257, 0xFFFF] {
        assert_eq!(RingLayout::new(bad), None, "{bad}");
    }
    assert!(RingLayout::new(MAX_QUEUE_SIZE).is_some());
}

#[test]
fn a_zero_maximum_of_ours_is_a_missing_queue_not_a_zero_sized_one() {
    let cfg = FakeCommon::qemu().negotiated();
    assert_eq!(queue_size(&cfg, 0, 0), Err(InitError::QueueMissing(0)));
    assert!(transport::device_status(&cfg) & status::FAILED != 0);
}

#[test]
fn reset_of_a_device_that_reads_zero_at_once_never_waits() {
    let cfg = FakeCommon::qemu();
    assert_eq!(reset(&cfg, || panic!("waited although the status read 0")), Ok(()));
}

#[test]
fn a_reset_timeout_writes_only_the_reset_and_leaves_failed_clear() {
    let cfg = FakeCommon::qemu();
    cfg.reset_delay.set(u32::MAX);
    assert_eq!(reset(&cfg, || false), Err(InitError::ResetTimeout));
    assert_eq!(cfg.status_writes(), [0], "a timed-out reset must not write FAILED (the device still runs)");
}

#[test]
fn a_device_that_does_not_take_driver_ok_is_an_error_and_marked_failed() {
    let cfg = FakeCommon { ignore_driver_ok: true, ..FakeCommon::qemu() }.negotiated();
    let s = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK;
    assert_eq!(driver_ok(&cfg), Err(InitError::DeviceError(s)));
    assert_eq!(transport::device_status(&cfg), s | status::FAILED);
}

#[test]
fn a_failed_device_is_reset_and_negotiates_again() {
    let cfg = FakeCommon { reject_features: true, ..FakeCommon::qemu() };
    reset(&cfg, || true).unwrap();
    assert_eq!(negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES), Err(InitError::FeaturesRejected));
    let cfg = FakeCommon { reject_features: false, ..cfg };
    reset(&cfg, || true).unwrap();
    assert_eq!(transport::device_status(&cfg), 0, "reset keeps FAILED");
    assert_eq!(negotiate(&cfg, SUPPORTED_FEATURES, REQUIRED_FEATURES), Ok(SUPPORTED_FEATURES));
    disable_config_msix(&cfg).unwrap();
    let size = queue_size(&cfg, 0, 256).unwrap();
    enable_queue(&cfg, 0, size, QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3040 }).unwrap();
    assert_eq!(driver_ok(&cfg), Ok(()));
}

#[test]
fn the_whole_sequence_satisfies_the_strict_fake_for_every_queue_size() {
    for max in [1u16, 2, 3, 100, 255, 256, 257, 1024, 0xFFFF] {
        let cfg = FakeCommon::new(QEMU_OFFER, &[max, max]).negotiated();
        disable_config_msix(&cfg).unwrap();
        for i in 0..2u16 {
            let size = queue_size(&cfg, i, 256).unwrap();
            assert!(size.is_power_of_two() && size <= max.min(256), "size {size} for device max {max}");
            assert!(u32::from(size) * 2 > u32::from(max.min(256)), "{size} is not the largest power of two");
            let base = 0x10_0000 * (u64::from(i) + 1) + 0x1_0000_0000;
            enable_queue(&cfg, i, size, QueueAddrs { desc: base, driver: base + 0x1000, device: base + 0x2000 })
                .unwrap();
        }
        driver_ok(&cfg).unwrap();
    }
}

// The fake's spec checks are live: a driver that breaks each rule panics in the fake.

#[test]
#[should_panic(expected = "queue enabled before its addresses")]
fn fake_rejects_enable_before_the_addresses() {
    let cfg = FakeCommon::qemu().negotiated();
    cfg.write_u16(common::QUEUE_SELECT, 0);
    cfg.write_u16(common::QUEUE_SIZE, 256);
    cfg.write_u16(common::QUEUE_ENABLE, 1);
}

#[test]
#[should_panic(expected = "not right after its low half")]
fn fake_rejects_a_high_half_first() {
    let cfg = FakeCommon::qemu().negotiated();
    cfg.write_u16(common::QUEUE_SELECT, 0);
    cfg.write_u32(common::QUEUE_DESC + 4, 1);
}

#[test]
#[should_panic(expected = "queue_size 100")]
fn fake_rejects_a_size_that_is_not_a_power_of_two() {
    let cfg = FakeCommon::qemu().negotiated();
    cfg.write_u16(common::QUEUE_SELECT, 0);
    cfg.write_u16(common::QUEUE_SIZE, 100);
}

#[test]
#[should_panic(expected = "not offered")]
fn fake_rejects_unoffered_features() {
    let cfg = FakeCommon::new(feature::VERSION_1 | net_feature::MAC, &[256]);
    reset(&cfg, || true).unwrap();
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE);
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE | status::DRIVER);
    cfg.write_u32(common::DRIVER_FEATURE_SELECT, 0);
    cfg.write_u32(common::DRIVER_FEATURE, net_feature::STATUS as u32);
}

#[test]
#[should_panic(expected = "written after DRIVER_OK")]
fn fake_rejects_queue_setup_after_driver_ok() {
    let cfg = FakeCommon::qemu().negotiated();
    driver_ok(&cfg).unwrap();
    cfg.write_u16(common::QUEUE_SELECT, 0);
    cfg.write_u16(common::QUEUE_SIZE, 256);
}

#[test]
#[should_panic(expected = "written before FEATURES_OK")]
fn fake_rejects_queue_setup_before_features_ok() {
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    let _ = enable_queue(&cfg, 0, 256, QueueAddrs { desc: 0x1000, driver: 0x2000, device: 0x3000 });
}

#[test]
#[should_panic(expected = "FEATURES_OK before both driver feature halves")]
fn fake_rejects_features_ok_without_the_feature_writes() {
    let cfg = FakeCommon::qemu();
    reset(&cfg, || true).unwrap();
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE);
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE | status::DRIVER);
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK);
}

#[test]
#[should_panic(expected = "clears bits")]
fn fake_rejects_clearing_status_bits_without_a_reset() {
    let cfg = FakeCommon::qemu().negotiated();
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE);
}
