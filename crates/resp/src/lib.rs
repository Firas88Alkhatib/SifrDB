//! SifrDB's Redis wire protocol (roadmap 4.4): a zero-copy request parser ([`parse`]) and a reply encoder
//! ([`Encoder`]) for RESP2 and RESP3.
//!
//! The parser is stateless and restartable: it reads one request from the front of the bytes received so far and
//! either returns its arguments (byte ranges of the input, or of a caller-provided scratch buffer for inline
//! arguments that needed unescaping, written to a caller-provided [`Arg`] array) with the number of bytes it used, or says how many bytes it needs at least, consuming
//! nothing. Every decision depends only on bytes up to the point it is made, so feeding a prefix of a request gives
//! [`Parsed::Incomplete`] or the same result as the whole request. Nothing allocates.
//!
//! A receiver that parses again after every few bytes of a request of many arguments uses [`parse_resumed`]: the same
//! results, but it goes on after the arguments that were already whole ([`Resume`], a few words per request).
//!
//! After a [`ProtoError`] the connection is unusable (the parser cannot find the next request boundary): the caller
//! replies `-ERR <error>` (the [`Display`](core::fmt::Display) text is Redis's) and closes the connection, as Redis
//! does.
//!
//! The encoder writes into a caller-provided byte buffer. Each call writes one whole protocol element or nothing (a
//! clear [`EncodeError::NoRoom`]); [`Encoder::mark`] and [`Encoder::rollback`] undo a partly written aggregate.
//!
//! Sources: the RESP3 specification (`RESP3.md`, redis/redis-specifications), Redis `src/networking.c`
//! (`processMultibulkBuffer`, `processInlineBuffer`, `addReplyDouble`), `src/sds.c` (`sdssplitargs`) and
//! `src/util.c` (`string2ll`, `d2string`).

#![no_std]

mod encode;
mod num;
mod parse;

pub use encode::{EncodeError, Encoder, Mark, Proto};
pub use num::{DOUBLE_MAX_LEN, format_double, parse_i64};
pub use parse::{Arg, Limits, Parsed, ProtoError, Resume, parse, parse_resumed};
