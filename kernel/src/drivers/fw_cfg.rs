//! QEMU's firmware configuration device (fw_cfg), legacy I/O-port interface, read-only and small: enough to look up a
//! named file (e.g. `opt/sifrdb/test-filter`, set by `-fw_cfg name=...,string=...`) and read its bytes.
//!
//! Spec: QEMU `docs/specs/fw_cfg.rst`. On x86 the selector register is the 16-bit I/O port 0x510 and the data register
//! the 8-bit port 0x511. Writing a key to the selector resets the data offset to 0; each data read returns the next
//! byte (0 past the end). Key 0x0000 holds the signature `QEMU`; key 0x0019 holds the file directory: a big-endian
//! `u32` count, then `count` entries of `{ be32 size; be16 select; be16 reserved; char name[56]; }`.
//!
//! Not on any hot path: every access takes a lock, because select-then-read is a sequence that another core must not
//! interleave.

use spin::Mutex;
use x86_64::instructions::port::Port;

const SELECTOR_PORT: u16 = 0x510;
const DATA_PORT: u16 = 0x511;

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_FILE_DIR: u16 = 0x0019;

const SIGNATURE: [u8; 4] = *b"QEMU";

/// Bytes in a file-directory entry, and in its NUL-padded name field.
const DIR_ENTRY_LEN: usize = 64;
pub const MAX_NAME_LEN: usize = 56;

/// Serializes select-then-read sequences.
static LOCK: Mutex<()> = Mutex::new(());

/// A file in the fw_cfg directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct File {
    /// Its length in bytes.
    pub size: u32,
    /// The key that selects it.
    pub key: u16,
}

/// Port access, only through the lock (`Device` exists only while `LOCK` is held).
struct Device {
    selector: Port<u16>,
    data: Port<u8>,
}

impl Device {
    fn select(&mut self, key: u16) {
        // SAFETY: QEMU-only assumption: SifrDB runs under QEMU, where I/O port 0x510 is either fw_cfg's selector
        // register (its fixed address for the legacy x86 interface) or unclaimed. Writing a key only changes which
        // item the data port reads and touches no memory; an unclaimed port ignores the write. On other hardware the
        // port could belong to another device, so `present` must not be called there. The caller holds `LOCK`, so no other core's select-then-read sequence is in progress.
        unsafe { self.selector.write(key) }
    }

    fn read(&mut self, buf: &mut [u8]) {
        for byte in buf {
            // SAFETY: 0x511 is fw_cfg's data register; a read returns the next byte of the selected item (0 past its
            // end, 0xff without the device) and has no other effect. `LOCK` is held (see `select`).
            *byte = unsafe { self.data.read() };
        }
    }
}

fn with_device<R>(f: impl FnOnce(&mut Device) -> R) -> R {
    let _guard = LOCK.lock();
    f(&mut Device { selector: Port::new(SELECTOR_PORT), data: Port::new(DATA_PORT) })
}

/// Whether the fw_cfg device is there (its signature reads `QEMU`). QEMU only: it writes I/O port 0x510, which on other
/// hardware could belong to another device (see `Device::select`).
pub fn present() -> bool {
    with_device(|dev| {
        dev.select(KEY_SIGNATURE);
        let mut sig = [0; 4];
        dev.read(&mut sig);
        sig == SIGNATURE
    })
}

/// Looks `name` up in the file directory. `None` if the device or the file is missing.
pub fn find(name: &str) -> Option<File> {
    if !present() {
        return None;
    }
    with_device(|dev| {
        dev.select(KEY_FILE_DIR);
        let mut count = [0; 4];
        dev.read(&mut count);
        // The directory is read sequentially: one entry at a time, no buffer for the whole list.
        let mut entry = [0; DIR_ENTRY_LEN];
        for _ in 0..u32::from_be_bytes(count) {
            dev.read(&mut entry);
            let (file, entry_name) = parse_dir_entry(&entry);
            if name_is(entry_name, name) {
                return Some(file);
            }
        }
        None
    })
}

/// Reads the start of `file` into `buf`; returns how many bytes were read (`min(file.size, buf.len())`).
pub fn read(file: File, buf: &mut [u8]) -> usize {
    let len = buf.len().min(file.size as usize);
    with_device(|dev| {
        dev.select(file.key);
        dev.read(&mut buf[..len]);
    });
    len
}

/// The file `name` as a string, read into `buf`, or `None` if there is none (no device or file, or empty). A trailing
/// NUL or newline is dropped (QEMU's `string=` stores none, but a `file=` could carry one).
///
/// # Panics
///
/// If the file is longer than `buf` or not UTF-8: for files only xtask passes (`opt/sifrdb/...`), so a bad one is a
/// setup error, reported at once and clearly.
pub fn read_string<'a>(name: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    let file = find(name)?;
    assert!(file.size as usize <= buf.len(), "fw_cfg {name} is {} bytes, max {}", file.size, buf.len());
    let len = read(file, buf);
    let text = core::str::from_utf8(&buf[..len]).unwrap_or_else(|e| panic!("fw_cfg {name} is not UTF-8: {e}"));
    trimmed(text)
}

/// `text` without trailing NULs and newlines; `None` if nothing is left.
fn trimmed(text: &str) -> Option<&str> {
    let text = text.trim_end_matches(['\0', '\n']);
    (!text.is_empty()).then_some(text)
}

/// Splits a raw directory entry (all fields big-endian) into the file and its NUL-padded name field.
fn parse_dir_entry(entry: &[u8; DIR_ENTRY_LEN]) -> (File, &[u8; MAX_NAME_LEN]) {
    let size = u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]);
    let key = u16::from_be_bytes([entry[4], entry[5]]);
    // Bytes 6..8 are reserved.
    let name = entry[8..].first_chunk::<MAX_NAME_LEN>().unwrap_or_else(|| unreachable!("64 - 8 = 56 bytes"));
    (File { size, key }, name)
}

/// Whether a NUL-padded name field holds exactly `name`.
fn name_is(field: &[u8; MAX_NAME_LEN], name: &str) -> bool {
    let len = field.iter().position(|&b| b == 0).unwrap_or(MAX_NAME_LEN);
    &field[..len] == name.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(size: u32, key: u16, name: &str) -> [u8; DIR_ENTRY_LEN] {
        let mut e = [0; DIR_ENTRY_LEN];
        e[0..4].copy_from_slice(&size.to_be_bytes());
        e[4..6].copy_from_slice(&key.to_be_bytes());
        e[6..8].copy_from_slice(&[0xaa, 0xbb]);
        e[8..8 + name.len()].copy_from_slice(name.as_bytes());
        e
    }

    #[test_case]
    fn dir_entries_are_big_endian_with_a_nul_padded_name() {
        let raw = entry(0x0102_0304, 0x0a0b, "opt/sifrdb/test-filter");
        let (file, name) = parse_dir_entry(&raw);
        assert_eq!(file, File { size: 0x0102_0304, key: 0x0a0b });
        assert!(name_is(name, "opt/sifrdb/test-filter"));
        // Prefixes and extensions of the name are different files.
        assert!(!name_is(name, "opt/sifrdb/test"));
        assert!(!name_is(name, "opt/sifrdb/test-filter2"));
        assert!(!name_is(name, ""));
    }

    /// `read_string`'s trimming (the oversize panic: `kernel/tests/net_config_oversize.rs`).
    #[test_case]
    fn file_text_loses_trailing_nuls_and_newlines_only() {
        assert_eq!(trimmed("10.0.3.2/24 10.0.3.1"), Some("10.0.3.2/24 10.0.3.1"));
        assert_eq!(trimmed("abc\n"), Some("abc"));
        assert_eq!(trimmed("abc\0"), Some("abc"));
        assert_eq!(trimmed("abc\n\0\n\0\0"), Some("abc"));
        // Only at the end, and only these two: spaces stay (the parsers decide), inner newlines stay.
        assert_eq!(trimmed("a\nb \n"), Some("a\nb "));
        assert_eq!(trimmed("\0abc"), Some("\0abc"));
        assert_eq!(trimmed(""), None);
        assert_eq!(trimmed("\n\0"), None);
    }

    #[test_case]
    fn a_name_can_fill_the_whole_field() {
        let long = "opt/0123456789012345678901234567890123456789012345678901";
        assert_eq!(long.len(), MAX_NAME_LEN);
        let raw = entry(1, 2, long);
        let (_, name) = parse_dir_entry(&raw);
        assert!(name_is(name, long));
        assert!(!name_is(name, &long[..MAX_NAME_LEN - 1]));
    }

    /// The real device under QEMU: the signature reads, a file QEMU always provides on q35 is found with a plausible
    /// key (file keys start at 0x20, `FW_CFG_FILE_FIRST`) and readable, and a missing name is `None`.
    #[test_case]
    fn finds_and_reads_files_on_the_qemu_device() {
        assert!(present(), "no fw_cfg signature at I/O port 0x510");
        let tables = find("etc/acpi/tables").expect("QEMU's etc/acpi/tables is missing from the fw_cfg directory");
        assert!(tables.key >= 0x20 && tables.size > 0, "{tables:?}");
        let mut head = [0; 4];
        assert_eq!(read(tables, &mut head), 4);
        assert_eq!(read(File { size: 2, key: tables.key }, &mut head), 2, "read must stop at the file size");
        assert_eq!(find("opt/sifrdb/no-such-file"), None);
    }
}
