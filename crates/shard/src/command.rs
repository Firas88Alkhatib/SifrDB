//! The command table: what SifrDB answers in roadmap 4.5, with Redis's arity, key positions and error texts.
//!
//! Lookup ([`lookup`]) follows Redis `processCommand`: the name is matched case-insensitively; a container command
//! (`COMMAND`) with arguments looks up its subcommand (`argv[1]`); an unknown name is [`CmdError::Unknown`], an unknown
//! subcommand [`CmdError::UnknownSubcommand`]; then the arity is checked ([`CmdError::WrongArity`]): a positive arity
//! is the exact argument count (the name included), a negative one the minimum. [`CmdError::write`] renders Redis's
//! exact error text (Redis 7 `rejectCommandFormat`, CR and LF mapped to spaces). Errors a command's own execution
//! finds are the `ERR_*` constants.

/// What a command is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cmd {
    Ping,
    Echo,
    Quit,
    Select,
    Hello,
    /// `COMMAND` without a subcommand.
    Command,
    CommandDocs,
    CommandCount,
    Get,
    Set,
    GetSet,
    Del,
    Exists,
    Incr,
    Decr,
    IncrBy,
    DecrBy,
    Append,
    Strlen,
    DbSize,
    FlushAll,
    Keys,
    MSet,
    MSetNx,
    MGet,
}

/// Where a command runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// On the core that received it (no key).
    Local,
    /// On the owner of `argv[1]`.
    Key,
    /// Every argument from `argv[1]` is a key: on each key's owner, results combined (summed, or MGET's values).
    Keys,
    /// `argv[1..]` are pairs of a key and a value (an odd count is an arity error): on each key's owner.
    Pairs,
    /// On every core, results combined.
    AllCores,
}

/// One entry of the table.
#[derive(Debug, PartialEq, Eq)]
pub struct Spec {
    pub cmd: Cmd,
    /// Redis's full name, lowercase (`command|docs` for a subcommand): the arity error names it.
    pub name: &'static str,
    /// Redis arity: `n > 0` exactly `n` arguments (the name included), `n < 0` at least `-n`.
    pub arity: i32,
    pub route: Route,
    /// The command may grow the store (Redis's `denyoom` flag): refused when its owner is over its memory cap.
    pub write: bool,
    /// Subcommands of a container command (looked up by `argv[1]`).
    pub subcommands: &'static [Spec],
}

impl Spec {
    /// Whether `argc` arguments (the name included) fit the arity (and pairs are whole: Redis's `msetGenericCommand`
    /// answers a key without a value with the arity error too).
    #[inline]
    pub fn arity_ok(&self, argc: usize) -> bool {
        if self.route == Route::Pairs && argc.is_multiple_of(2) {
            return false;
        }
        let argc = argc as i64;
        let arity = i64::from(self.arity);
        if arity >= 0 { argc == arity } else { argc >= -arity }
    }

    /// Positions of the key arguments in a request of `argc` arguments (Redis key specs: first, last, step).
    pub fn key_positions(&self, argc: usize) -> core::iter::StepBy<core::ops::Range<usize>> {
        match self.route {
            Route::Key => (1..2.min(argc)).step_by(1),
            Route::Keys => (1..argc.max(1)).step_by(1),
            Route::Pairs => (1..argc.max(1)).step_by(2),
            Route::Local | Route::AllCores => (0..0).step_by(1),
        }
    }
}

const fn spec(cmd: Cmd, name: &'static str, arity: i32, route: Route, write: bool) -> Spec {
    Spec { cmd, name, arity, route, write, subcommands: &[] }
}

static COMMAND_SUBCOMMANDS: [Spec; 2] = [
    spec(Cmd::CommandDocs, "command|docs", -2, Route::Local, false),
    spec(Cmd::CommandCount, "command|count", 2, Route::Local, false),
];

/// Every command, in no particular order (lookup is by length and bytes).
pub static COMMANDS: [Spec; 23] = [
    spec(Cmd::Ping, "ping", -1, Route::Local, false),
    spec(Cmd::Echo, "echo", 2, Route::Local, false),
    spec(Cmd::Quit, "quit", -1, Route::Local, false),
    spec(Cmd::Select, "select", 2, Route::Local, false),
    spec(Cmd::Hello, "hello", -1, Route::Local, false),
    Spec {
        cmd: Cmd::Command,
        name: "command",
        arity: -1,
        route: Route::Local,
        write: false,
        subcommands: &COMMAND_SUBCOMMANDS,
    },
    spec(Cmd::Get, "get", 2, Route::Key, false),
    spec(Cmd::Set, "set", -3, Route::Key, true),
    spec(Cmd::GetSet, "getset", 3, Route::Key, true),
    spec(Cmd::Del, "del", -2, Route::Keys, false),
    spec(Cmd::Exists, "exists", -2, Route::Keys, false),
    spec(Cmd::Incr, "incr", 2, Route::Key, true),
    spec(Cmd::Decr, "decr", 2, Route::Key, true),
    spec(Cmd::IncrBy, "incrby", 3, Route::Key, true),
    spec(Cmd::DecrBy, "decrby", 3, Route::Key, true),
    spec(Cmd::Append, "append", 3, Route::Key, true),
    spec(Cmd::Strlen, "strlen", 2, Route::Key, false),
    spec(Cmd::DbSize, "dbsize", 1, Route::AllCores, false),
    spec(Cmd::FlushAll, "flushall", -1, Route::AllCores, false),
    spec(Cmd::Keys, "keys", 2, Route::AllCores, false),
    spec(Cmd::MSet, "mset", -3, Route::Pairs, true),
    spec(Cmd::MSetNx, "msetnx", -3, Route::Pairs, true),
    spec(Cmd::MGet, "mget", -2, Route::Keys, false),
];

/// What `COMMAND COUNT` replies: the top-level commands.
pub const COMMAND_COUNT: usize = COMMANDS.len();

/// Longest command name in the table (longer names are unknown without comparing).
const NAME_MAX: usize = 8;

/// Why a request is refused before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmdError {
    /// No such command.
    Unknown,
    /// A container command (`COMMAND`) with an unknown subcommand.
    UnknownSubcommand,
    /// The command exists but the argument count does not fit its arity.
    WrongArity(&'static Spec),
}

/// Finds the spec of a request with `argc` arguments (`argc >= 1`): `name` is `argv[0]`, `sub` is `argv[1]` if there is
/// one. Case-insensitive; checks the arity (module docs).
pub fn lookup(name: &[u8], sub: Option<&[u8]>, argc: usize) -> Result<&'static Spec, CmdError> {
    let spec = find(&COMMANDS, name).ok_or(CmdError::Unknown)?;
    let spec = match (spec.subcommands.is_empty(), sub) {
        (false, Some(sub)) => find(spec.subcommands, sub).ok_or(CmdError::UnknownSubcommand)?,
        _ => spec,
    };
    if spec.arity_ok(argc) { Ok(spec) } else { Err(CmdError::WrongArity(spec)) }
}

/// The spec in `table` whose name (or, for subcommands, the part after `|`) equals `name` ignoring ASCII case.
#[inline]
fn find(table: &'static [Spec], name: &[u8]) -> Option<&'static Spec> {
    if name.len() > NAME_MAX {
        return None;
    }
    table.iter().find(|s| {
        let own = s.name.rsplit('|').next().unwrap_or(s.name).as_bytes();
        own.eq_ignore_ascii_case(name)
    })
}

/// Redis: an argument that is not a canonical `long long` (`string2ll`), or a value `INCR` cannot read as one.
pub const ERR_NOT_INTEGER: &[u8] = b"ERR value is not an integer or out of range";
/// Redis `INCR`/`INCRBY`/`DECR`/`DECRBY` whose result does not fit an `i64`.
pub const ERR_OVERFLOW: &[u8] = b"ERR increment or decrement would overflow";
/// Redis `DECRBY` by `i64::MIN` (its negation does not fit).
pub const ERR_DECR_OVERFLOW: &[u8] = b"ERR decrement would overflow";
pub const ERR_SYNTAX: &[u8] = b"ERR syntax error";
/// `SELECT` of a database other than 0 (SifrDB has one).
pub const ERR_DB_INDEX: &[u8] = b"ERR DB index is out of range";
/// `SELECT` of an integer outside the C `int` range (Redis `getIntFromObjectOrReply`).
pub const ERR_INT_RANGE: &[u8] = b"ERR value is out of range";
/// Redis `shared.oomerr`: a write refused because its core is over its memory cap.
pub const ERR_OOM: &[u8] = b"OOM command not allowed when used memory > 'maxmemory'.";
/// SifrDB: an MGET refused because the replies of MGETs (their blocks, and the values read from the tables for them)
/// would take a core past its budget for them. Nothing changed.
pub const ERR_GATHER_OOM: &[u8] = b"OOM too much memory in use for MGET replies";
/// `HELLO` with a protocol version other than 2 (SifrDB speaks RESP2 only until M8).
pub const ERR_NOPROTO: &[u8] = b"NOPROTO unsupported protocol version";
/// `HELLO` with a version that is not an integer.
pub const ERR_HELLO_VERSION: &[u8] = b"ERR Protocol version is not an integer or out of range";
/// SifrDB (no Redis equivalent): a write refused because its core's write-ahead log has no room left (it is reused
/// only once checkpoints exist, roadmap M7). Nothing changed; reads keep working.
pub const ERR_WAL_FULL: &[u8] = b"ERR WAL full: write refused";
/// SifrDB: the core's write-ahead log failed an I/O; it acknowledges nothing more: every reply that core gives from
/// then on, reads included (each may have seen a write that never became durable), is this error, until a restart.
pub const ERR_WAL_IO: &[u8] = b"ERR WAL I/O error: not durable";
/// SifrDB: a write refused because its core's table area has no room for the flush that would make room in memory
/// and in the log (compaction, roadmap 7.4, reclaims space; FLUSHALL frees it). Nothing changed; reads keep working.
pub const ERR_DISK_FULL: &[u8] = b"ERR disk full: no room to flush, write refused";
/// SifrDB: a read of the core's tables failed (an I/O error, or a block that does not decode). Nothing changed.
pub const ERR_TABLE_IO: &[u8] = b"ERR table read failed";

/// Longest error text [`CmdError::write`] produces: `ERR unknown command '<128>', with args beginning with: ` (178
/// bytes) plus the quoted arguments (at most 131 bytes: arguments are added while fewer than 128 bytes are there,
/// each cut to what is left of 128, plus quotes and a space).
pub const ERR_TEXT_MAX: usize = 320;

/// An error text built in place (no allocation), at most [`ERR_TEXT_MAX`] bytes.
pub struct ErrText {
    buf: [u8; ERR_TEXT_MAX],
    len: usize,
}

impl Default for ErrText {
    fn default() -> Self {
        Self::new()
    }
}

impl ErrText {
    pub const fn new() -> ErrText {
        ErrText { buf: [0; ERR_TEXT_MAX], len: 0 }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Appends `bytes` (cut at the buffer's end), CR and LF mapped to spaces.
    pub fn push(&mut self, bytes: &[u8]) {
        let room = &mut self.buf[self.len..];
        let n = bytes.len().min(room.len());
        for (d, &s) in room.iter_mut().zip(&bytes[..n]) {
            *d = if s == b'\r' || s == b'\n' { b' ' } else { s };
        }
        self.len += n;
    }

    /// C `%.<max>s`: `bytes` up to its first NUL, at most `max` bytes.
    fn push_c_str(&mut self, bytes: &[u8], max: usize) {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len()).min(max);
        self.push(&bytes[..end]);
    }
}

impl CmdError {
    /// Redis's error text for this refusal of a request with `argc` arguments, `arg(i)` being `argv[i]`.
    pub fn write<'a>(&self, argc: usize, arg: impl Fn(usize) -> &'a [u8], out: &mut ErrText) {
        out.len = 0;
        match self {
            CmdError::Unknown => {
                out.push(b"ERR unknown command '");
                out.push_c_str(arg(0), 128);
                out.push(b"', with args beginning with: ");
                let start = out.len;
                let mut i = 1;
                while i < argc && out.len - start < 128 {
                    let left = 128 - (out.len - start);
                    out.push(b"'");
                    out.push_c_str(arg(i), left);
                    out.push(b"' ");
                    i += 1;
                }
            }
            CmdError::UnknownSubcommand => {
                out.push(b"ERR unknown subcommand '");
                out.push_c_str(arg(1), 128);
                out.push(b"'. Try ");
                let name = arg(0);
                let at = out.len;
                out.push_c_str(name, usize::MAX);
                out.buf[at..out.len].make_ascii_uppercase();
                out.push(b" HELP.");
            }
            CmdError::WrongArity(spec) => {
                out.push(b"ERR wrong number of arguments for '");
                out.push(spec.name.as_bytes());
                out.push(b"' command");
            }
        }
    }
}
