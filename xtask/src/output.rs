//! Where a stage's output goes: straight to the terminal, or (for stages that run concurrently) into a log file that
//! is printed in one piece when the stage is over, so concurrent stages never interleave their output.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
};

use crate::Result;

/// A stage's output sink. Shared by the threads of one stage (`&Log` is `Sync`); every `line`/`block` is written whole.
pub enum Log {
    /// Print to xtask's stdout; child processes inherit stdout and stderr.
    Terminal,
    /// Append to a file; child processes write to it directly (stdout and stderr).
    File { path: PathBuf, file: Mutex<File> },
}

impl Log {
    /// A fresh (truncated) log file at `path`, creating its directory.
    pub fn file(path: &Path) -> Result<Log> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        }
        let _ = fs::remove_file(path);
        // Append mode: xtask's own writes and the children's (through cloned descriptors) all land at the end.
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("creating {}: {e}", path.display()))?;
        Ok(Log::File { path: path.to_owned(), file: Mutex::new(file) })
    }

    /// Writes one line (a newline is added).
    pub fn line(&self, line: &str) {
        let mut text = String::with_capacity(line.len() + 1);
        text.push_str(line);
        text.push('\n');
        self.block(text.as_bytes());
    }

    /// Writes `bytes` in one piece.
    pub fn block(&self, bytes: &[u8]) {
        match self {
            Log::Terminal => {
                let mut out = io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            Log::File { file, .. } => {
                let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // A failed write to a log file loses log text, not a result; nothing better to do with the error.
                let _ = file.write_all(bytes);
            }
        }
    }

    /// Stdio for a child process's stdout or stderr: inherited, or a descriptor of the log file.
    pub fn stdio(&self) -> Result<Stdio> {
        match self {
            Log::Terminal => Ok(Stdio::inherit()),
            Log::File { path, file } => {
                let file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let clone = file.try_clone().map_err(|e| format!("duplicating {}: {e}", path.display()))?;
                Ok(Stdio::from(clone))
            }
        }
    }

    /// Everything written so far, if this is a log file.
    pub fn contents(&self) -> Option<(PathBuf, Vec<u8>)> {
        match self {
            Log::Terminal => None,
            Log::File { path, .. } => Some((path.clone(), fs::read(path).unwrap_or_default())),
        }
    }
}

/// The last `n` lines of `text` (all of it if shorter), and how many lines were cut.
pub fn tail(text: &str, n: usize) -> (&str, usize) {
    let total = text.lines().count();
    if total <= n {
        return (text, 0);
    }
    let skip = total - n;
    // Byte offset just after the `skip`-th newline.
    let start = text.match_indices('\n').nth(skip - 1).map_or(0, |(i, _)| i + 1);
    (&text[start..], skip)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\n", 5), ("a\nb\nc\n", 0));
        assert_eq!(tail("a\nb\nc\n", 2), ("b\nc\n", 1));
        assert_eq!(tail("a\nb\nc", 1), ("c", 2));
        assert_eq!(tail("", 3), ("", 0));
    }

    #[test]
    fn a_file_log_collects_own_lines_and_child_output_in_order() {
        let path = std::env::temp_dir().join(format!("xtask-log-test-{}.log", std::process::id()));
        let log = Log::file(&path).unwrap();
        log.line("first");
        let status = Command::new("sh")
            .args(["-c", "echo out; echo err >&2"])
            .stdout(log.stdio().unwrap())
            .stderr(log.stdio().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        log.block(b"last\n");
        let (got_path, contents) = log.contents().unwrap();
        assert_eq!(got_path, path);
        assert_eq!(String::from_utf8(contents).unwrap(), "first\nout\nerr\nlast\n");
        // A new log at the same path starts empty.
        let again = Log::file(&path).unwrap();
        assert!(again.contents().unwrap().1.is_empty());
        let _ = fs::remove_file(&path);
    }
}
