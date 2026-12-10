use core::fmt::{self, Arguments, Write};
use spin::Mutex;
use uart_16550::{Config, Uart16550Tty, backend::PioBackend};
use x86_64::instructions::port::Port;

const COM1: u16 = 0x3F8;

static SERIAL: Mutex<Option<Uart16550Tty<PioBackend>>> = Mutex::new(None);

#[macro_export]
macro_rules! s_print {
    ($($arg:tt)*) => {
        $crate::drivers::serial::_print(::core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! s_println {
    () => ($crate::s_print!("\n"));
    ($($arg:tt)*) => ($crate::s_print!("{}\n", ::core::format_args!($($arg)*)));
}

/// `s_println!` for panic handlers: never blocks on the serial lock (see `_panic_print`).
#[macro_export]
macro_rules! s_panic_println {
    ($($arg:tt)*) => {
        $crate::drivers::serial::_panic_print(::core::format_args!("{}\n", ::core::format_args!($($arg)*)))
    };
}

macro_rules! info {
    () => (s_print!("\n"));
    ($($arg:tt)*) => {
        s_println!("[INFO] {}", format_args!($($arg)*));
    };
}

macro_rules! warn {
    ($($arg:tt)*) => {
        s_println!("[WARN] {}", format_args!($($arg)*));
    };
}

#[allow(unused_macros)]
macro_rules! error {
    () => (s_print!("\n"));
    ($($arg:tt)*) => {
        s_println!("[ERROR] {}", format_args!($($arg)*));
    };
}

pub fn init() {
    let port = unsafe { Uart16550Tty::new_port(COM1, Config::default()).expect("Failed to initialize COM1") };
    *SERIAL.lock() = Some(port);
}

#[doc(hidden)]
pub fn _print(args: Arguments) {
    // Disable interrupts to avoid dead locks.
    x86_64::instructions::interrupts::without_interrupts(|| {
        if let Some(ref mut serial) = *SERIAL.lock() {
            serial.write_fmt(args).expect("Failed to write to serial port");
        }
    });
}

/// Print path for panic handlers. It never touches the `SERIAL` lock: the panic may have happened while this core held
/// it (e.g. inside `_print`, or in a fault handler that interrupted it), and spinning on it would hang forever. It
/// doesn't use `Uart16550Tty` either, whose writes wait for the UART without a limit.
///
/// Always writes straight to the COM1 ports through `RawCom1`, which bounds every wait, so this returns even if the
/// UART is missing or stuck. If another core (or the code this panic interrupted) is printing at the same time, the
/// two outputs may interleave. Interrupts are disabled first and stay disabled: the caller never returns from the
/// panic path.
#[doc(hidden)]
pub fn _panic_print(args: Arguments) {
    x86_64::instructions::interrupts::disable();
    // `RawCom1::write_str` never fails.
    let _ = RawCom1.write_fmt(args);
}

/// A lock-free writer on COM1's data and line-status ports, used only on the panic path.
///
/// It relies on the UART configuration done by `init` (or the firmware's), and doesn't touch it. If another core (or
/// the interrupted code on this one) is writing at the same time, bytes from both may interleave; that is acceptable
/// for a panic message.
struct RawCom1;

impl RawCom1 {
    /// Line Status Register offset and its "transmitter holding register empty" bit.
    const LSR: u16 = 5;
    const LSR_THR_EMPTY: u8 = 1 << 5;
    /// Upper bound on polls per byte, so a missing or stuck UART can't hang the panic path.
    const MAX_SPINS: u32 = 10_000;

    fn send(&mut self, byte: u8) {
        let mut lsr = Port::<u8>::new(COM1 + Self::LSR);
        let mut data = Port::<u8>::new(COM1);
        for _ in 0..Self::MAX_SPINS {
            // SAFETY: the port is the standard 16550 COM1 LSR at 0x3FD. Reading it touches no memory; its only side
            // effect is clearing the latched line-error bits (overrun, parity, framing, break), which nothing uses.
            if unsafe { lsr.read() } & Self::LSR_THR_EMPTY != 0 {
                break;
            }
            core::hint::spin_loop();
        }
        // SAFETY: writing COM1's data register only queues a byte for transmission; it touches no memory.
        unsafe { data.write(byte) };
    }
}

impl Write for RawCom1 {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            // Same newline translation as `Uart16550Tty`.
            if byte == b'\n' {
                self.send(b'\r');
            }
            self.send(byte);
        }
        Ok(())
    }
}
