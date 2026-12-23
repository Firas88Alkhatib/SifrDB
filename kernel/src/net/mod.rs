//! The network stack (roadmap 4.2, ADR 0004): smoltcp over the virtio-net queue pair, one interface and socket set
//! per core, driven by that core's reactor (ADR 0003: polled; ADR 0009: an interrupt only while the core sleeps).
//!
//! # Pieces
//!
//! - [`device`]: the smoltcp `Device` adapter over a [`QueuePair`](crate::drivers::virtio_net::QueuePair), zero copy
//!   (frames stay in the DMA buffers the device reads and writes), one publish and notification per pass.
//! - [`config`]: our IPv4 address, prefix and gateway: from fw_cfg on a tap device (`--net tap`), else slirp's.
//! - [`Stack`]: the device, a smoltcp `Interface` (our MAC, the [`NetConfig`]'s address and default route, a random
//!   seed from RDRAND or the TSC, time from our TSC clock in µs) and a fixed `SocketSet`. [`Stack::poll`] is one
//!   bounded pass: at most [`RX_BUDGET`] received frames through smoltcp, the [`App`] (the socket handlers), smoltcp's
//!   egress (at most [`EGRESS_ROUNDS`] rounds, only when something happened or smoltcp's `poll_at` is due), then one
//!   flush.
//! - [`Served`]: a stack plus its app as a reactor [`DevicePoll`](crate::reactor::DevicePoll), so the owning core's
//!   loop runs one pass per loop pass (`reactor::set_device_poll`), and sleeps when idle with the receive queue's
//!   interrupt armed and a timer at smoltcp's or the app's next deadline (ADR 0009, [`Stack::arm`]).
//! - [`echo`]: the TCP echo server on port 7 (the kernel's normal boot starts it, `echo::serve_forever`).
//!
//! # Memory
//!
//! Each core has one [`StackMemory`]: the socket slots and every socket's receive and transmit buffer
//! ([`MAX_SOCKETS`] × 2 × 64 KiB), allocated from the heap by the first `Stack` on that core and reused by every later
//! one (never freed). A `Stack` claims its core's memory (`StackError::Busy` for a second stack on the same core) and
//! gives it back when dropped, after its sockets are gone. Nothing on the hot path allocates.
//!
//! # Rules
//!
//! A `Stack` is used by one core (neither `Send` nor `Sync`): create it on the core that will poll it (the device's
//! receive buffers come from that core's DMA pool); it is dropped there too (its memory slot is per core). Not from
//! interrupt handlers.
//!
//! # Why the sockets are only lent through closures
//!
//! The socket set borrows this core's memory as `'static` (it outlives every stack), but each stack only rents it:
//! the next stack on the core lends the same buffers to new sockets. So no `tcp::Socket<'static>` may outlive its
//! stack. Code outside the stack therefore never sees a `SocketSet<'static>` it could change: [`App::poll`] gets a
//! `&mut SocketSet<'_>` for any lifetime, and [`Stack::with_sockets`] / [`Stack::with_context_and_sockets`] lend one
//! to a closure that must work for every lifetime (`for<'s> FnOnce(&mut SocketSet<'s>)`). A socket taken out there
//! (`remove`, `mem::swap`) has a lifetime the caller cannot name, so it cannot be stored past the call; the stack's
//! drop removes whatever is still in the set. [`Stack::sockets`] gives read-only access.

pub mod config;
pub mod device;
pub mod echo;
pub mod forward;

#[cfg(test)]
mod tests;

use alloc::{alloc::Layout, boxed::Box};
use core::{
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, PollResult, SocketHandle, SocketSet, SocketStorage},
    socket::tcp,
    time::Instant,
    wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address},
};

use crate::{
    cpu::{get_cpu_id, smp::call::MAX_CPUS},
    drivers::virtio_net::{NetError, QueuePair, VirtioNet},
    reactor::{DevicePoll, DevicePollError, DeviceSleep},
    time,
};
pub use config::NetConfig;
pub use device::{NetDevice, PhyStats};

/// Our address on QEMU's user network (slirp hands 10.0.2.15 to the first guest): `NetConfig::SLIRP`, which the
/// kernel tests run on. A tap device's address comes from fw_cfg instead (`config`).
pub const OUR_IP: [u8; 4] = [10, 0, 2, 15];
/// slirp's gateway (and the host, seen from the guest).
pub const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];

/// Socket slots per stack (per core): the echo server's 6 and the Redis server's 16, and 2 spare.
pub const MAX_SOCKETS: usize = 24;
/// Bytes of each socket's receive buffer and of its transmit buffer. Above 64 KiB smoltcp scales its window.
pub const SOCKET_BUFFER: usize = 64 * 1024;
/// Most received frames one pass hands to smoltcp (the reactor's other inputs wait at most this long).
pub const RX_BUDGET: usize = 64;
/// Most egress rounds one pass runs; each sends at most one segment per socket.
pub const EGRESS_ROUNDS: usize = 64;

/// How long `Stack::announce_and_wait` waits for the gateway's ARP reply (QEMU answers in well under a millisecond
/// under KVM; TCG is far slower; on a tap device the host answers once its side of the tap is up). Bounds the boot:
/// without a reply the server starts anyway.
pub const ANNOUNCE_TIMEOUT: time::Duration = time::Duration::from_secs(2);

/// Why a stack operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackError {
    /// This core already has a stack (one per core: drop it first).
    Busy,
    /// The heap could not provide this core's stack memory (first stack on the core only).
    NoMemory,
    /// Every socket slot is taken.
    NoSocket,
    /// The device failed or refused a frame.
    Device(NetError),
    /// `announce_and_wait`: no ARP reply from the gateway before the deadline.
    NoArpReply,
    /// This core's id is beyond `MAX_CPUS` (no memory slot for it).
    NoCoreSlot,
    /// A socket refused to listen.
    Listen(tcp::ListenError),
    /// The reactor refused the stack as its device poll.
    Reactor(DevicePollError),
    /// Receive steering with several cores: the queue pair's index is not this core's (pair `i` serves core `i`).
    WrongCore { pair: usize, core: usize },
    /// Starting a stack on another core failed (`echo::serve_forever`): the control call, or the code it returned.
    Remote { core: usize, code: u64 },
}

/// `Stack::with_pair` refused: why, and the pair (hand it back to its device: `VirtioNet::return_pair`).
pub struct PairRefused {
    pub error: StackError,
    pub pair: Box<QueuePair>,
}

/// A zeroed `[u8; N]` on the heap, allocated zeroed in place: `Box::new([0; N])` builds the array in the caller's
/// stack frame first (in debug builds always). Large buffers in long-lived state live behind one of these, so that
/// state stays small wherever it is moved (the boot CPU's stack is the bootloader's, `BOOTLOADER_CONFIG`).
pub(crate) fn zeroed_array<const N: usize>() -> Box<[u8; N]> {
    match alloc::vec![0u8; N].into_boxed_slice().try_into() {
        Ok(array) => array,
        Err(_) => unreachable!("a boxed slice of N bytes converts to [u8; N]"),
    }
}

/// smoltcp's clock: our TSC clock (`time::now`, monotonic since boot) in µs.
#[inline]
pub fn now() -> Instant {
    Instant::from_micros((time::now().as_nanos() / 1000) as i64)
}

/// A seed for smoltcp (initial sequence numbers, ephemeral ports): RDRAND if the CPU has it (retried, as the SDM
/// advises), else the TSC. The TSC fallback is guessable (time since boot), and so are the initial sequence numbers
/// smoltcp derives from it: off-path TCP injection is easier on a CPU without RDRAND.
pub fn random_seed() -> u64 {
    rdrand64().unwrap_or_else(time::tsc::read)
}

/// RDRAND, up to 10 tries (Intel's DRNG guide: a failure means the entropy pool is briefly empty).
fn rdrand64() -> Option<u64> {
    let has_rdrand = raw_cpuid::CpuId::new().get_feature_info().is_some_and(|f| f.has_rdrand());
    if !has_rdrand {
        return None;
    }
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: CPUID says RDRAND exists; it only writes the output register and CF.
        unsafe {
            core::arch::asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok,
                options(nomem, nostack));
        }
        // All ones with CF set is a known RDRAND failure mode (AMD family 15h/16h after resume): not random.
        if ok != 0 && value != u64::MAX {
            return Some(value);
        }
    }
    None
}

/// The socket handlers of a stack: run inside [`Stack::poll`] after the received frames, before egress.
pub trait App {
    /// Works on the sockets; whether it did anything (then egress runs this pass, and the app runs again next pass).
    /// The set's lifetime is not `'static` here, so no socket can be kept past the stack (module docs).
    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool;

    /// When the app wants to run next even if no frame arrives (its own timers), as of its last `poll`.
    fn poll_at(&self) -> Option<Instant> {
        None
    }
}

/// An app on the heap (large app state moves as one pointer during setup).
impl<A: App + ?Sized> App for Box<A> {
    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
        (**self).poll(sockets, now)
    }

    fn poll_at(&self) -> Option<Instant> {
        (**self).poll_at()
    }
}

/// An app that may be absent (the Redis server when the key-value service refused to start).
impl<A: App> App for Option<A> {
    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
        self.as_mut().is_some_and(|a| a.poll(sockets, now))
    }

    fn poll_at(&self) -> Option<Instant> {
        self.as_ref().and_then(App::poll_at)
    }
}

/// Two apps on one stack (the echo and Redis servers): both run every time, the first first.
impl<A: App, B: App> App for (A, B) {
    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
        let a = self.0.poll(sockets, now);
        let b = self.1.poll(sockets, now);
        a | b
    }

    fn poll_at(&self) -> Option<Instant> {
        match (self.0.poll_at(), self.1.poll_at()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// One core's socket memory (module docs). Built in place by `claim_memory`, never freed.
pub struct StackMemory {
    sockets: [SocketStorage<'static>; MAX_SOCKETS],
    rx: [[u8; SOCKET_BUFFER]; MAX_SOCKETS],
    tx: [[u8; SOCKET_BUFFER]; MAX_SOCKETS],
}

/// A core's memory slot: written only by that core (atomics only so the static is `Sync`).
#[repr(C, align(64))]
struct MemorySlot {
    memory: AtomicPtr<StackMemory>,
    claimed: AtomicBool,
}

static MEMORY: [MemorySlot; MAX_CPUS] =
    [const { MemorySlot { memory: AtomicPtr::new(ptr::null_mut()), claimed: AtomicBool::new(false) } }; MAX_CPUS];

/// This core's claim on its `StackMemory`; released (on the same core) when dropped.
struct MemoryClaim {
    cpu: usize,
    memory: *mut StackMemory,
    /// The socket slots were lent (`sockets`, once per claim).
    slots_lent: bool,
}

impl MemoryClaim {
    fn take() -> Result<MemoryClaim, StackError> {
        let cpu = get_cpu_id();
        let slot = MEMORY.get(cpu).ok_or(StackError::NoCoreSlot)?;
        if slot.claimed.swap(true, Ordering::Relaxed) {
            return Err(StackError::Busy);
        }
        let mut memory = slot.memory.load(Ordering::Relaxed);
        if memory.is_null() {
            let layout = Layout::new::<StackMemory>();
            // SAFETY: `layout` has a nonzero size. Zeroed bytes are valid buffers; the socket slots are written below.
            memory = unsafe { alloc::alloc::alloc_zeroed(layout) }.cast::<StackMemory>();
            if memory.is_null() {
                slot.claimed.store(false, Ordering::Relaxed);
                return Err(StackError::NoMemory);
            }
            slot.memory.store(memory, Ordering::Relaxed);
        }
        // Every slot empty. A previous stack emptied them when it was dropped (`Stack::drop`), but they are written
        // anyway: the first time, the zeroed bytes are not a valid `SocketStorage`.
        for i in 0..MAX_SOCKETS {
            // SAFETY: `memory` is this core's block (allocated above or by an earlier claim, never freed), and the
            // claim is exclusive: no reference into it is live (the last stack's sockets were removed before its
            // claim was released). `write` does not drop the old (emptied or never initialized) value.
            unsafe { ptr::addr_of_mut!((*memory).sockets[i]).write(SocketStorage::EMPTY) };
        }
        Ok(MemoryClaim { cpu, memory, slots_lent: false })
    }

    /// The socket slots, for the stack's `SocketSet`; once per claim (a second borrow would alias the first).
    fn sockets(&mut self) -> &'static mut [SocketStorage<'static>] {
        assert!(!core::mem::replace(&mut self.slots_lent, true), "net: socket slots lent twice in one claim");
        // SAFETY: claimed exclusively (`take`) until this claim drops, which happens after the `SocketSet` holding this
        // borrow (field order of `Stack`). Lent once per claim (checked above); disjoint from the buffers.
        unsafe { &mut *ptr::addr_of_mut!((*self.memory).sockets) }
    }

    /// Socket `i`'s receive and transmit buffers. Each `i` is taken at most once per claim (`Stack::tcp_socket`).
    fn buffers(&mut self, i: usize) -> (&'static mut [u8], &'static mut [u8]) {
        assert!(i < MAX_SOCKETS, "net: socket buffer {i} out of range");
        // SAFETY: as in `sockets`; buffer `i` is lent to one socket per claim, and that socket is removed from the set
        // before the claim drops.
        unsafe { (&mut *ptr::addr_of_mut!((*self.memory).rx[i]), &mut *ptr::addr_of_mut!((*self.memory).tx[i])) }
    }
}

impl Drop for MemoryClaim {
    fn drop(&mut self) {
        debug_assert_eq!(get_cpu_id(), self.cpu, "net: a stack dropped on another core than it was made on");
        if let Some(slot) = MEMORY.get(self.cpu) {
            slot.claimed.store(false, Ordering::Release);
        }
    }
}

/// Counters of one stack (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StackStats {
    pub passes: u64,
    /// Frames smoltcp processed.
    pub ingress: u64,
    /// Passes that ran egress, and the rounds they ran.
    pub egress_passes: u64,
    pub egress_rounds: u64,
    /// Passes that ran the app.
    pub app_runs: u64,
    /// Passes that received something, their total and their longest time from the pass start to after the flush
    /// (ns): the guest's own time per round trip, next to what a client measures.
    pub rx_passes: u64,
    pub rx_pass_ns: u64,
    pub rx_pass_max_ns: u64,
}

/// A smoltcp interface over a virtio-net device, with its sockets (module docs). Neither `Send` nor `Sync` (the memory
/// claim is per core): it lives and dies on the core that made it.
pub struct Stack {
    // Field order is drop order: the device (reset) first, then the sockets, then the memory claim.
    dev: NetDevice,
    iface: Interface,
    /// Our address, prefix and gateway (fixed for the stack's life).
    config: NetConfig,
    sockets: SocketSet<'static>,
    /// Handles of the sockets added, in buffer order.
    handles: [Option<SocketHandle>; MAX_SOCKETS],
    used: usize,
    /// smoltcp's next deadline (`Interface::poll_at`); `None` = only on input.
    next_poll: Option<Instant>,
    /// Run the app and egress next pass: the app did something last pass, egress changed a socket, or the owner
    /// touched the sockets between passes (`with_sockets`, `with_context_and_sockets`).
    dirty: bool,
    stats: StackStats,
    memory: MemoryClaim,
}

impl Stack {
    /// A stack over `net` on this core: our MAC, `config`'s address and prefix, default route via its gateway, no
    /// sockets yet.
    pub fn new(net: VirtioNet, config: NetConfig) -> Result<Stack, StackError> {
        let memory = MemoryClaim::take()?;
        Stack::build(memory, NetDevice::new(net), config)
    }

    /// A stack over a queue pair another core's device lent (`VirtioNet::take_pair`), on this core: the device's
    /// `mac`, `config`'s address, receive steering over `cores` serving cores. Refused, with the pair handed back
    /// (for `VirtioNet::return_pair`), with `WrongCore` unless the pair's index is this core's when `cores > 1`, or
    /// when this core's stack memory is not available.
    pub fn with_pair(pair: QueuePair, mac: [u8; 6], config: NetConfig, cores: usize) -> Result<Stack, PairRefused> {
        let core = get_cpu_id();
        let index = usize::from(pair.index());
        let refuse = |error, pair| PairRefused { error, pair: Box::new(pair) };
        if cores > 1 && index != core {
            return Err(refuse(StackError::WrongCore { pair: index, core }, pair));
        }
        let memory = match MemoryClaim::take() {
            Ok(memory) => memory,
            Err(e) => return Err(refuse(e, pair)),
        };
        // `build` refuses only a pair of another core, checked above with the same core id: the device (and with it
        // the pair) would be dropped there, which leaks a lent pair (`NetDevice::with_pair`).
        Stack::build(memory, NetDevice::with_pair(pair, mac, cores), config)
            .map_err(|error| unreachable!("net: a checked pair refused: {error:?}"))
    }

    fn build(mut memory: MemoryClaim, mut dev: NetDevice, config: NetConfig) -> Result<Stack, StackError> {
        let (me, cores) = dev.steering();
        if cores > 1 && me != memory.cpu {
            return Err(StackError::WrongCore { pair: me, core: memory.cpu });
        }
        let mut iface_config = Config::new(HardwareAddress::Ethernet(EthernetAddress(dev.mac())));
        iface_config.random_seed = random_seed();
        let mut iface = Interface::new(iface_config, &mut dev, now());
        iface.update_ip_addrs(|addrs| {
            // The vector holds `IFACE_MAX_ADDR_COUNT` (2) addresses and is empty: this push cannot fail.
            let _ = addrs.push(IpCidr::new(Ipv4Address::from_octets(config.ip).into(), config.prefix));
        });
        // Room for 2 routes (smoltcp's default `IFACE_MAX_ROUTE_COUNT`) and none taken: cannot fail.
        let _ = iface.routes_mut().add_default_ipv4_route(Ipv4Address::from_octets(config.gateway));
        let sockets = SocketSet::new(memory.sockets());
        Ok(Stack {
            dev,
            iface,
            config,
            sockets,
            handles: [None; MAX_SOCKETS],
            used: 0,
            next_poll: None,
            dirty: true,
            stats: StackStats::default(),
            memory,
        })
    }

    /// A new TCP socket with this core's next pair of 64 KiB buffers; `NoSocket` once all `MAX_SOCKETS` buffers are
    /// taken (a removed socket's buffers come back only with the next stack) or the set is full.
    pub fn tcp_socket(&mut self) -> Result<SocketHandle, StackError> {
        // The set can be fuller than `used` says if an app added sockets of its own (`add` panics on a full set).
        if self.used >= MAX_SOCKETS || self.sockets.iter().count() >= MAX_SOCKETS {
            return Err(StackError::NoSocket);
        }
        let (rx, tx) = self.memory.buffers(self.used);
        let socket = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
        let handle = self.sockets.add(socket);
        self.handles[self.used] = Some(handle);
        self.used += 1;
        Ok(handle)
    }

    /// Free room left for `tcp_socket`.
    pub fn sockets_left(&self) -> usize {
        (MAX_SOCKETS - self.used).min(MAX_SOCKETS - self.sockets.iter().count())
    }

    /// Removes a socket `tcp_socket` made, if it is still in the set (an app may have removed it); whether it was.
    /// Its buffers stay taken until the stack is dropped: another socket may still hold them if an app moved sockets
    /// around in the set.
    pub fn remove_socket(&mut self, handle: SocketHandle) -> bool {
        let Some(slot) = self.handles.iter_mut().find(|h| **h == Some(handle)) else { return false };
        *slot = None;
        self.dirty = true;
        if !self.sockets.iter().any(|(h, _)| h == handle) {
            return false;
        }
        let _ = self.sockets.remove(handle);
        true
    }

    /// The sockets, read only.
    pub fn sockets(&self) -> &SocketSet<'static> {
        &self.sockets
    }

    /// Lends the sockets to `f` between passes (the next pass then runs the app and egress, so e.g. a `listen` takes
    /// effect at once). The set's lifetime is hidden from `f`, so no socket can outlive the stack (module docs).
    pub fn with_sockets<R>(&mut self, f: impl for<'s> FnOnce(&mut SocketSet<'s>) -> R) -> R {
        self.dirty = true;
        f(&mut self.sockets)
    }

    /// `with_sockets` with smoltcp's context (for `tcp::Socket::connect`).
    pub fn with_context_and_sockets<R>(
        &mut self,
        f: impl for<'s> FnOnce(&mut smoltcp::iface::Context, &mut SocketSet<'s>) -> R,
    ) -> R {
        self.dirty = true;
        f(self.iface.context(), &mut self.sockets)
    }

    pub fn device(&mut self) -> &mut NetDevice {
        &mut self.dev
    }

    pub fn stats(&self) -> StackStats {
        self.stats
    }

    /// Our address, prefix and gateway.
    pub fn config(&self) -> NetConfig {
        self.config
    }

    /// smoltcp's next deadline as of the last pass.
    pub fn next_poll(&self) -> Option<Instant> {
        self.next_poll
    }

    /// Announces us on the link: an ARP request for the gateway (the gateway learns our MAC from it), then passes
    /// (with `app`) until its reply arrived and smoltcp took it (filling its neighbor cache), or `ANNOUNCE_TIMEOUT`.
    pub fn announce_and_wait(&mut self, app: &mut impl App) -> Result<[u8; 6], StackError> {
        self.announce_and_wait_for(self.config.gateway, ANNOUNCE_TIMEOUT, app)
    }

    /// `announce_and_wait` for any `target` and `timeout` (tests ask for an address nobody has).
    pub(crate) fn announce_and_wait_for(
        &mut self,
        target: [u8; 4],
        timeout: time::Duration,
        app: &mut impl App,
    ) -> Result<[u8; 6], StackError> {
        let deadline = self.announce(target, timeout)?;
        loop {
            if let Some(result) = self.announce_step(app, deadline) {
                return result;
            }
            core::hint::spin_loop();
        }
    }

    /// The first half of `announce_and_wait_for`: sends the ARP request for `target`; returns the deadline for the
    /// reply. Follow with `announce_step` until it returns `Some`.
    pub(crate) fn announce(&mut self, target: [u8; 4], timeout: time::Duration) -> Result<time::Instant, StackError> {
        self.dev.announce(self.config.ip, target).map_err(StackError::Device)?;
        Ok(time::now() + timeout)
    }

    /// One pass of the announce wait (with `app`): `Some` once the reply arrived (the gateway's MAC), the device failed
    /// or `deadline` passed (then the watch is stopped), `None` to go on. The boot runs these passes inside the
    /// reactor (`echo::start`), so frames other cores forward here (the reply may land on another core's queue) reach
    /// this stack.
    pub(crate) fn announce_step(
        &mut self,
        app: &mut impl App,
        deadline: time::Instant,
    ) -> Option<Result<[u8; 6], StackError>> {
        self.poll(app);
        let result = if let Some(mac) = self.dev.arp_reply() {
            Ok(mac)
        } else if let Some(e) = self.dev.error() {
            Err(StackError::Device(e))
        } else if time::now() >= deadline {
            Err(StackError::NoArpReply)
        } else {
            return None;
        };
        // A reply ends the watch itself; on failure stop it, so every later frame skips the check.
        self.dev.stop_arp_watch();
        Some(result)
    }

    /// Before this core sleeps (ADR 0009, the reactor's `DevicePoll::arm`): `Busy` if the stack has work for its next
    /// pass (`dirty`), `Poll` if its device cannot interrupt; otherwise the device's receive interrupt is armed and
    /// the stack must run again at smoltcp's next deadline or `app`'s, whichever is first (retransmits, keep-alives,
    /// the app's timers).
    pub fn arm(&mut self, app: &impl App) -> DeviceSleep {
        if self.dirty {
            return DeviceSleep::Busy;
        }
        if !self.dev.arm_interrupt() {
            return DeviceSleep::Poll;
        }
        let at = match (self.next_poll, app.poll_at()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // smoltcp's clock is `time::now` in µs (`now()`).
        DeviceSleep::Until(
            at.map(|at| time::Instant::from_nanos((at.total_micros().max(0) as u64).saturating_mul(1000))),
        )
    }

    /// One bounded pass (module docs): received frames → smoltcp → `app` → smoltcp egress → one flush. Whether it did
    /// anything.
    pub fn poll(&mut self, app: &mut impl App) -> bool {
        let start = time::now();
        let now = Instant::from_micros((start.as_nanos() / 1000) as i64);
        self.stats.passes += 1;
        let mut ingress = 0;
        while ingress < RX_BUDGET {
            match self.iface.poll_ingress_single(now, &mut self.dev, &mut self.sockets) {
                PollIngressSingleResult::None => break,
                PollIngressSingleResult::PacketProcessed | PollIngressSingleResult::SocketStateChanged => ingress += 1,
            }
        }
        self.stats.ingress += ingress as u64;
        let due = self.next_poll.is_some_and(|at| at <= now) || app.poll_at().is_some_and(|at| at <= now);
        let mut worked = ingress != 0;
        let dirty = core::mem::take(&mut self.dirty);
        if worked || due || dirty {
            self.stats.app_runs += 1;
            self.dirty = app.poll(&mut self.sockets, now);
            worked |= self.dirty;
        }
        if worked || due || dirty {
            self.stats.egress_passes += 1;
            for _ in 0..EGRESS_ROUNDS {
                self.stats.egress_rounds += 1;
                match self.iface.poll_egress(now, &mut self.dev, &mut self.sockets) {
                    PollResult::None => break,
                    PollResult::SocketStateChanged => {
                        worked = true;
                        // A sent segment may have changed a socket's state (a FIN, a timeout's RST): run the app once
                        // more next pass.
                        self.dirty = true;
                    }
                }
            }
        }
        // Frames this pass steered to their owner cores are work too (the pass may have handed smoltcp nothing).
        worked |= self.dev.forwarded_in_pass() != 0;
        self.dev.flush();
        if worked || due || dirty {
            self.next_poll = self.iface.poll_at(now, &self.sockets);
        }
        if ingress != 0 {
            // The guest's share of a round trip: from taking the first frame to the flush of the answer (and the
            // deadline bookkeeping), one clock read more on passes with input only.
            let took = time::now().as_nanos().saturating_sub(start.as_nanos());
            self.stats.rx_passes += 1;
            self.stats.rx_pass_ns += took;
            self.stats.rx_pass_max_ns = self.stats.rx_pass_max_ns.max(took);
        }
        worked
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // Empty the socket slots while their borrows are still valid, so the next claim finds no live socket. Every
        // socket still in the set, not only the ones `tcp_socket` made: an app may have removed, moved or added some.
        let mut present = [None; MAX_SOCKETS];
        for (slot, (handle, _)) in present.iter_mut().zip(self.sockets.iter()) {
            *slot = Some(handle);
        }
        for handle in present.into_iter().flatten() {
            let _ = self.sockets.remove(handle);
        }
        debug_assert_eq!(self.sockets.iter().count(), 0, "net: a socket outlived its stack");
    }
}

/// A stack and its app as the reactor's device poll (`reactor::set_device_poll`): one `Stack::poll` per loop pass.
pub struct Served<A: App> {
    pub stack: Stack,
    pub app: A,
}

impl<A: App> DevicePoll for Served<A> {
    #[inline]
    fn poll(&mut self) -> bool {
        self.stack.poll(&mut self.app)
    }

    fn arm(&mut self) -> DeviceSleep {
        self.stack.arm(&self.app)
    }

    fn has_pending(&self) -> bool {
        self.stack.dev.interrupt_pending()
    }

    fn disarm(&mut self) {
        self.stack.dev.disarm_interrupt();
    }
}
