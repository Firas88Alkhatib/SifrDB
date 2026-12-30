//! The command table against Redis: every command's arity (both sides of it), case-insensitive lookup, subcommands,
//! routes, and the exact error texts (Redis 7 `processCommand` / `rejectCommandFormat`).

use proptest::prelude::*;
use shard::command::{self, COMMAND_COUNT, COMMANDS, Cmd, CmdError, ErrText, Route, lookup};

fn text(err: CmdError, argv: &[&[u8]]) -> String {
    let mut out = ErrText::new();
    err.write(argv.len(), |i| argv[i], &mut out);
    String::from_utf8(out.as_bytes().to_vec()).unwrap()
}

fn find(argv: &[&[u8]]) -> Result<Cmd, CmdError> {
    lookup(argv[0], argv.get(1).copied(), argv.len()).map(|s| s.cmd)
}

/// (name, Redis arity, route, denyoom) of every command, from Redis 7's command table (`src/commands.def`).
const REDIS: &[(&str, i32, Cmd, Route, bool)] = &[
    ("ping", -1, Cmd::Ping, Route::Local, false),
    ("echo", 2, Cmd::Echo, Route::Local, false),
    ("quit", -1, Cmd::Quit, Route::Local, false),
    ("select", 2, Cmd::Select, Route::Local, false),
    ("hello", -1, Cmd::Hello, Route::Local, false),
    ("command", -1, Cmd::Command, Route::Local, false),
    ("get", 2, Cmd::Get, Route::Key, false),
    ("set", -3, Cmd::Set, Route::Key, true),
    ("getset", 3, Cmd::GetSet, Route::Key, true),
    ("del", -2, Cmd::Del, Route::Keys, false),
    ("exists", -2, Cmd::Exists, Route::Keys, false),
    ("incr", 2, Cmd::Incr, Route::Key, true),
    ("decr", 2, Cmd::Decr, Route::Key, true),
    ("incrby", 3, Cmd::IncrBy, Route::Key, true),
    ("decrby", 3, Cmd::DecrBy, Route::Key, true),
    ("append", 3, Cmd::Append, Route::Key, true),
    ("strlen", 2, Cmd::Strlen, Route::Key, false),
    ("dbsize", 1, Cmd::DbSize, Route::AllCores, false),
    ("flushall", -1, Cmd::FlushAll, Route::AllCores, false),
    ("keys", 2, Cmd::Keys, Route::AllCores, false),
    ("mset", -3, Cmd::MSet, Route::Pairs, true),
    ("msetnx", -3, Cmd::MSetNx, Route::Pairs, true),
    ("mget", -2, Cmd::MGet, Route::Keys, false),
];

#[test]
fn the_table_is_redis_s() {
    assert_eq!(COMMANDS.len(), REDIS.len());
    assert_eq!(COMMAND_COUNT, REDIS.len());
    for &(name, arity, cmd, route, write) in REDIS {
        let spec = COMMANDS.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name} missing"));
        assert_eq!((spec.arity, spec.cmd, spec.route, spec.write), (arity, cmd, route, write), "{name}");
    }
}

/// Every command at its arity boundaries: one argument short fails with the arity text, the exact or minimum count
/// passes, and one more passes only for a negative arity (two more for a list of pairs, whose odd counts fail).
#[test]
fn every_command_checks_its_arity() {
    for &(name, arity, cmd, route, _) in REDIS {
        if name == "command" {
            continue; // a container: `COMMAND x` looks up a subcommand (below)
        }
        let need = arity.unsigned_abs() as usize;
        let argv: Vec<&[u8]> = std::iter::once(name.as_bytes()).chain(std::iter::repeat_n(&b"x"[..], 5)).collect();
        assert_eq!(find(&argv[..need]), Ok(cmd), "{name} with {need}");
        if need > 1 {
            let err = find(&argv[..need - 1]).unwrap_err();
            assert_eq!(text(err, &argv[..need - 1]), format!("ERR wrong number of arguments for '{name}' command"));
        }
        let more = find(&argv[..need + 1]);
        if arity < 0 && route != Route::Pairs {
            assert_eq!(more, Ok(cmd), "{name} takes more");
        } else {
            assert_eq!(
                text(more.unwrap_err(), &argv[..need + 1]),
                format!("ERR wrong number of arguments for '{name}' command")
            );
        }
        if route == Route::Pairs {
            assert_eq!(find(&argv[..need + 2]), Ok(cmd), "{name} takes more pairs");
        }
    }
}

#[test]
fn names_match_in_any_case() {
    for name in ["get", "GET", "Get", "gEt"] {
        assert_eq!(find(&[name.as_bytes(), b"k"]), Ok(Cmd::Get));
    }
    assert_eq!(find(&[b"FlushALL"]), Ok(Cmd::FlushAll));
    assert_eq!(find(&[b"command", b"DoCs"]), Ok(Cmd::CommandDocs));
    assert_eq!(find(&[b"COMMAND", b"count"]), Ok(Cmd::CommandCount));
    // Not a prefix match, nor one with trailing bytes, nor a subcommand name at the top level.
    for bad in [&b"ge"[..], b"gett", b"get\0", b"docs", b"", b"incrbyfloat", b"command|docs"] {
        assert_eq!(find(&[bad, b"k"]), Err(CmdError::Unknown), "{bad:?}");
    }
}

#[test]
fn command_subcommands() {
    assert_eq!(find(&[b"COMMAND"]), Ok(Cmd::Command));
    assert_eq!(find(&[b"command", b"docs"]), Ok(Cmd::CommandDocs));
    assert_eq!(find(&[b"command", b"docs", b"get", b"set"]), Ok(Cmd::CommandDocs));
    assert_eq!(find(&[b"command", b"count"]), Ok(Cmd::CommandCount));
    let err = find(&[b"command", b"count", b"x"]).unwrap_err();
    assert_eq!(text(err, &[b"command", b"count", b"x"]), "ERR wrong number of arguments for 'command|count' command");
    let argv: [&[u8]; 2] = [b"command", b"info"];
    let err = find(&argv).unwrap_err();
    assert_eq!(err, CmdError::UnknownSubcommand);
    assert_eq!(text(err, &argv), "ERR unknown subcommand 'info'. Try COMMAND HELP.");
    let argv: [&[u8]; 2] = [b"CoMmand", b"a\r\nb"];
    assert_eq!(text(find(&argv).unwrap_err(), &argv), "ERR unknown subcommand 'a  b'. Try COMMAND HELP.");
}

#[test]
fn unknown_command_texts_are_redis_s() {
    let t = |argv: &[&[u8]]| text(find(argv).unwrap_err(), argv);
    assert_eq!(t(&[b"foo"]), "ERR unknown command 'foo', with args beginning with: ");
    assert_eq!(t(&[b"foo", b"a", b"b c"]), "ERR unknown command 'foo', with args beginning with: 'a' 'b c' ");
    // CR and LF become spaces; a NUL ends a C string.
    assert_eq!(
        t(&[b"f\r\no", b"x\ny", b"ab\0cd"]),
        "ERR unknown command 'f  o', with args beginning with: 'x y' 'ab' "
    );
    // The name is cut at 128 bytes.
    let long = vec![b'n'; 300];
    let s = t(&[&long]);
    assert_eq!(s, format!("ERR unknown command '{}', with args beginning with: ", "n".repeat(128)));
    // Arguments are added while the list is shorter than 128 bytes, each cut to what is left of 128.
    let a100 = vec![b'a'; 100];
    let b100 = vec![b'b'; 100];
    let c = b"c".as_slice();
    let s = t(&[b"x", &a100, &b100, c]);
    let args = format!("'{}' '{}' ", "a".repeat(100), "b".repeat(128 - 103));
    assert_eq!(s, format!("ERR unknown command 'x', with args beginning with: {args}"));
    // The longest possible text fits.
    let huge = vec![b'z'; 1000];
    let argv: Vec<&[u8]> = vec![&huge, &huge, &huge];
    let s = t(&argv);
    assert!(s.len() <= command::ERR_TEXT_MAX && s.ends_with("' "), "{}", s.len());
}

#[test]
fn key_positions() {
    let get = COMMANDS.iter().find(|s| s.cmd == Cmd::Get).unwrap();
    assert!(get.key_positions(2).eq([1]));
    let del = COMMANDS.iter().find(|s| s.cmd == Cmd::Del).unwrap();
    assert!(del.key_positions(4).eq([1, 2, 3]));
    // Redis 7.0: MGET's first key 1, last -1, step 1.
    let mget = COMMANDS.iter().find(|s| s.cmd == Cmd::MGet).unwrap();
    assert!(mget.key_positions(5).eq([1, 2, 3, 4]));
    let ping = COMMANDS.iter().find(|s| s.cmd == Cmd::Ping).unwrap();
    assert_eq!(ping.key_positions(2).count(), 0);
    let mset = COMMANDS.iter().find(|s| s.cmd == Cmd::MSet).unwrap();
    assert!(mset.key_positions(7).eq([1, 3, 5]));
}

#[test]
fn error_constants_are_redis_s() {
    assert_eq!(command::ERR_NOT_INTEGER, b"ERR value is not an integer or out of range");
    assert_eq!(command::ERR_OVERFLOW, b"ERR increment or decrement would overflow");
    assert_eq!(command::ERR_OOM, b"OOM command not allowed when used memory > 'maxmemory'.");
    assert_eq!(command::ERR_SYNTAX, b"ERR syntax error");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Any name in any case finds the same spec as its lowercase form; anything not in the table is unknown; the
    /// unknown-command text is never longer than the bound and has no CR or LF.
    #[test]
    fn lookup_is_case_insensitive_and_texts_are_bounded(
        name in proptest::collection::vec(any::<u8>(), 0..12),
        args in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..200), 0..6),
        flips in any::<u16>(),
    ) {
        let mut argv: Vec<&[u8]> = vec![&name];
        argv.extend(args.iter().map(Vec::as_slice));
        let lower = name.to_ascii_lowercase();
        let mut upper = name.clone();
        for (i, b) in upper.iter_mut().enumerate() {
            if flips >> (i % 16) & 1 == 1 { b.make_ascii_uppercase(); }
        }
        let a = lookup(&lower, argv.get(1).copied(), argv.len()).map(|s| s.cmd);
        let b = lookup(&upper, argv.get(1).copied(), argv.len()).map(|s| s.cmd);
        prop_assert_eq!(a, b);
        let known = COMMANDS.iter().any(|s| s.name.as_bytes() == lower.as_slice());
        prop_assert_eq!(known, a != Err(CmdError::Unknown));
        if let Err(e) = a {
            let mut out = ErrText::new();
            e.write(argv.len(), |i| argv[i], &mut out);
            prop_assert!(out.as_bytes().len() <= command::ERR_TEXT_MAX);
            prop_assert!(!out.as_bytes().iter().any(|&c| c == b'\r' || c == b'\n'));
            prop_assert!(out.as_bytes().starts_with(b"ERR "));
        }
    }
}
