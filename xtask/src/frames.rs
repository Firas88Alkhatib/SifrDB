//! Stack frame budget of the kernel (roadmap 4.2 follow-up): every function's frame, read from its prologue in
//! `llvm-objdump -d`, must stay within [`FRAME_BUDGET`]. A kernel stack is 128 KiB (the BSP's from the bootloader,
//! `BOOTLOADER_CONFIG.kernel_stack_size`, and every AP's, `AP_STACK_SIZE`), so one frame of tens of KiB is a bug
//! waiting for a deeper call chain: 4.2's echo setup moved its state through a 115 KiB frame in debug builds and the
//! boot CPU hit its guard page. Large state is built on the heap in place; this check keeps it that way.
//!
//! Run on every kernel executable `image::build_logged` builds (`build`, `run`, `e2e`, `ci`), debug and release.
//! `llvm-objdump` comes from the pinned toolchain's `llvm-tools-preview`.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::Result;

/// Largest stack frame one kernel function may reserve.
pub const FRAME_BUDGET: u64 = 16 * 1024;

/// The functions whose frames exceed `budget`, largest first, in `llvm-objdump -d --no-show-raw-insn -C` output.
///
/// A frame is what the prologue reserves: `sub $n, %rsp` (summed, after any pushes), or LLVM's inline stack probe
/// (`mov %rsp, %r11; sub $n, %r11; loop { sub $0x1000, %rsp; movq $0, (%rsp) } ...; sub $m, %rsp`: `n + m`), or the
/// unrolled probe (`sub $0x1000, %rsp; movq $0, (%rsp)` repeated, then `sub $m, %rsp`: all summed). Pushes are not
/// counted (8 bytes each).
pub fn over_budget(disassembly: &str, budget: u64) -> Vec<(String, u64)> {
    let mut found: Vec<(String, u64)> = Vec::new();
    let mut current: Option<(String, Prologue)> = None;
    let mut finish = |current: &mut Option<(String, Prologue)>| {
        if let Some((name, p)) = current.take() {
            let frame = p.r11 + p.rsp;
            if frame > budget {
                found.push((name, frame));
            }
        }
    };
    for line in disassembly.lines() {
        if let Some(name) = symbol(line) {
            finish(&mut current);
            current = Some((name.to_owned(), Prologue::default()));
            continue;
        }
        let Some((_, p)) = current.as_mut() else { continue };
        if p.done {
            continue;
        }
        let ins = line.split('\t').skip(1).collect::<Vec<_>>().join(" ");
        let ins = ins.split('#').next().unwrap_or("").trim();
        let mut words = ins.split_whitespace();
        let (Some(op), operands) = (words.next(), words.collect::<String>()) else { continue };
        match (op, immediate_to(&operands)) {
            ("sub" | "subq", Some((n, "%r11"))) => p.r11 = n,
            // The probe loop's page steps are covered by the `%r11` amount.
            ("sub" | "subq", Some((0x1000, "%rsp"))) if p.r11 != 0 => {}
            ("sub" | "subq", Some((n, "%rsp"))) => p.rsp += n,
            ("push" | "pushq", _) | ("jne", _) => {}
            ("mov" | "movq", _) if operands == "%rsp,%r11" || operands == "$0x0,(%rsp)" => {}
            ("cmp" | "cmpq", _) if operands == "%r11,%rsp" => {}
            _ => p.done = true,
        }
    }
    finish(&mut current);
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found
}

#[derive(Default)]
struct Prologue {
    r11: u64,
    rsp: u64,
    /// The prologue ended (the first other instruction).
    done: bool,
}

/// `<name>` of a symbol line (`0000000000012345 <name>:`).
fn symbol(line: &str) -> Option<&str> {
    let (addr, rest) = line.split_once(' ')?;
    if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    rest.strip_prefix('<')?.strip_suffix(">:")
}

/// `$0x<n>,<register>` (spaces already removed).
fn immediate_to(operands: &str) -> Option<(u64, &str)> {
    let (imm, reg) = operands.strip_prefix("$0x")?.split_once(',')?;
    Some((u64::from_str_radix(imm, 16).ok()?, reg))
}

/// The pinned toolchain's `llvm-objdump` (`llvm-tools-preview`, `rust-toolchain.toml`).
fn objdump() -> Result<PathBuf> {
    let output = |args: &[&str]| -> Result<String> {
        let out = Command::new("rustc").args(args).output().map_err(|e| format!("running rustc: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let sysroot = output(&["--print", "sysroot"])?;
    let host = output(&["-vV"])?
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .ok_or("rustc -vV printed no host")?;
    let path = Path::new(sysroot.trim()).join("lib/rustlib").join(host).join("bin/llvm-objdump");
    if !path.exists() {
        return Err(format!("{} is missing (rustup component add llvm-tools-preview)", path.display()).into());
    }
    Ok(path)
}

/// Fails if a function of the kernel `executable` reserves more than `FRAME_BUDGET` of stack.
pub fn check(executable: &Path) -> Result<()> {
    let out = Command::new(objdump()?)
        .args(["-d", "--no-show-raw-insn", "-C"])
        .arg(executable)
        .output()
        .map_err(|e| format!("running llvm-objdump: {e}"))?;
    if !out.status.success() {
        return Err(
            format!("llvm-objdump {} failed: {}", executable.display(), String::from_utf8_lossy(&out.stderr)).into()
        );
    }
    let over = over_budget(&String::from_utf8_lossy(&out.stdout), FRAME_BUDGET);
    if over.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = over.iter().map(|(name, frame)| format!("  {frame} B  {name}")).collect();
    Err(format!(
        "{}: stack frames above the {} KiB budget (build large state on the heap in place):\n{}",
        executable.display(),
        FRAME_BUDGET / 1024,
        list.join("\n")
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prologues as `llvm-objdump -d --no-show-raw-insn -C` prints them (tabs and `# imm` comments included).
    const SAMPLE: &str = "\
Disassembly of section .text:

000000000008d720 <sifrdb_kernel::net::echo::serve_forever>:
   8d720:      \tmovq\t%rsp, %r11
   8d723:      \tsubq\t$0x1c000, %r11          # imm = 0x1C000
   8d72a:      \tsubq\t$0x1000, %rsp           # imm = 0x1000
   8d731:      \tmovq\t$0x0, (%rsp)
   8d739:      \tcmpq\t%r11, %rsp
   8d73c:      \tjne\t0x8d72a <sifrdb_kernel::net::echo::serve_forever+0xa>
   8d73e:      \tsubq\t$0xe38, %rsp            # imm = 0xE38
   8d745:      \tmovq\t%rdi, 0x40(%rsp)
   8d74a:      \tsubq\t$0x9000, %rsp
00000000000702b0 <<sifrdb_kernel::net::Stack>::new>:
   702b0:      \tpushq\t%rbx
   702b1:      \tsubq\t$0x1000, %rsp           # imm = 0x1000
   702b8:      \tmovq\t$0x0, (%rsp)
   702c0:      \tsubq\t$0x1000, %rsp           # imm = 0x1000
   702c7:      \tmovq\t$0x0, (%rsp)
   702cf:      \tsubq\t$0x138, %rsp            # imm = 0x138
   702d6:      \tmovq\t%rsi, 0x48(%rsp)
0000000000001000 <small>:
    1000:      \tpushq\t%rbp
    1001:      \tsubq\t$0x40, %rsp
    1005:      \tretq
0000000000002000 <no_frame>:
    2000:      \tretq
";

    #[test]
    fn prologues_are_measured_with_and_without_stack_probes() {
        assert_eq!(
            over_budget(SAMPLE, 0x40),
            [
                ("sifrdb_kernel::net::echo::serve_forever".to_owned(), 0x1c000 + 0xe38),
                ("<sifrdb_kernel::net::Stack>::new".to_owned(), 0x2138),
            ]
        );
        // `small` is exactly at the budget: not over it. A `sub` after the prologue is not counted.
        assert_eq!(over_budget(SAMPLE, 0x3f).last(), Some(&("small".to_owned(), 0x40)));
        assert_eq!(over_budget(SAMPLE, 0x1c000 + 0xe38), []);
        assert_eq!(over_budget("", 0), []);
    }

    /// The built kernel (if a debug build exists): its largest frame is within the budget. `xtask` checks it on every
    /// build; this keeps the parser honest against real output (it must find frames at all).
    #[test]
    fn a_real_kernel_has_frames_the_parser_finds() {
        let exe = crate::target_dir().join("x86_64-unknown-none/debug/SifrDB-kernel");
        let Ok(tool) = objdump() else { return };
        if !exe.exists() {
            return;
        }
        let out = Command::new(tool).args(["-d", "--no-show-raw-insn", "-C"]).arg(&exe).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        // Whether it fits is checked on every build (`image::build_logged`); here only that real output parses.
        assert!(!over_budget(&text, 1024).is_empty(), "no frame above 1 KiB found: the parser reads nothing");
    }
}
