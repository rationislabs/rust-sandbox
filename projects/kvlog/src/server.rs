//! `kvlog serve`: one command per line over TCP; writes reach disk in groups (group commit).

use crate::record::{MAX_KEY, MAX_VALUE};

/// The longest legal line: `SET `, the largest key, a space, the largest value, `\r\n`.
pub const LINE_MAX: usize = 4 + MAX_KEY + 1 + MAX_VALUE + 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd<'a> {
    Get(&'a [u8]),
    Set(&'a [u8], &'a [u8]),
    Del(&'a [u8]),
    Syncs,
}

fn one_key(rest: Option<&[u8]>) -> Result<&[u8], &'static str> {
    match rest {
        Some(k) if !k.is_empty() && !k.contains(&b' ') => Ok(k),
        _ => Err("expected one key"),
    }
}

fn split_space(s: &[u8]) -> (&[u8], Option<&[u8]>) {
    match s.iter().position(|&b| b == b' ') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    }
}

/// One line without its `\n`; a trailing `\r` is dropped. The error is the text after `ERR `.
pub fn parse(line: &[u8]) -> Result<Cmd<'_>, &'static str> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let (cmd, rest) = split_space(line);
    match cmd {
        b"GET" => one_key(rest).map(Cmd::Get),
        b"DEL" => one_key(rest).map(Cmd::Del),
        b"SET" => match rest.map(split_space) {
            Some((k, Some(v))) if !k.is_empty() => Ok(Cmd::Set(k, v)),
            _ => Err("expected SET <key> <value>"),
        },
        b"SYNCS" if rest.is_none() => Ok(Cmd::Syncs),
        _ => Err("unknown command; use SET, GET or DEL"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_commands() {
        assert_eq!(parse(b"SET city Vienna"), Ok(Cmd::Set(b"city", b"Vienna")));
        assert_eq!(
            parse(b"SET city New York\r"),
            Ok(Cmd::Set(b"city", b"New York"))
        );
        assert_eq!(parse(b"SET k "), Ok(Cmd::Set(b"k", b"")));
        assert_eq!(parse(b"GET city"), Ok(Cmd::Get(b"city")));
        assert_eq!(parse(b"DEL city"), Ok(Cmd::Del(b"city")));
        assert_eq!(parse(b"SYNCS"), Ok(Cmd::Syncs));
    }

    #[test]
    fn parse_errors() {
        for bad in [
            &b""[..],
            b"get city",
            b"PING",
            b"SET",
            b"SET k",
            b"SET  v",
            b"GET",
            b"GET ",
            b"GET a b",
            b"DEL",
            b"SYNCS x",
        ] {
            assert!(parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn parse_takes_raw_bytes() {
        assert_eq!(
            parse(b"SET k\xff \xfe\x00v"),
            Ok(Cmd::Set(b"k\xff", b"\xfe\x00v"))
        );
    }
}
