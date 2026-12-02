//! `kvlog serve`: one command per line over TCP; writes reach disk in groups (group commit).

use crate::record::{MAX_KEY, MAX_VALUE, Op};
use crate::store::{Store, check};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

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

enum Change {
    Set(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
}

/// A write waiting for the commit thread, and where to send its result.
struct Pending {
    change: Change,
    reply: Sender<Result<bool, String>>,
}

/// Serves until the process is killed. One thread per connection; `GET` reads under the store
/// lock, `SET` and `DEL` go to one commit thread that writes up to `batch_limit` waiting changes
/// with one sync before it answers any of them.
// ponytail: a GET waits behind the sync the commit thread holds the lock for; split the map
// from the log behind its own lock if read latency under writes ever matters.
pub fn serve(store: Store, listener: &TcpListener, batch_limit: usize) {
    let store = Arc::new(Mutex::new(store));
    let (tx, rx) = mpsc::channel();
    let committer = Arc::clone(&store);
    thread::spawn(move || commit(&committer, &rx, batch_limit));
    for conn in listener.incoming().flatten() {
        let (store, tx) = (Arc::clone(&store), tx.clone());
        thread::spawn(move || {
            // a dropped connection ends its thread; nothing to report
            let _ = client(conn, &store, &tx);
        });
    }
}

fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn commit(store: &Mutex<Store>, rx: &Receiver<Pending>, batch_limit: usize) {
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        while batch.len() < batch_limit {
            match rx.try_recv() {
                Ok(p) => batch.push(p),
                Err(_) => break,
            }
        }
        let ops: Vec<Op<'_>> = batch
            .iter()
            .map(|p| match &p.change {
                Change::Set(k, v) => Op::Set(k, v),
                Change::Del(k) => Op::Remove(k),
            })
            .collect();
        let result = lock(store).apply(&ops);
        for (i, p) in batch.iter().enumerate() {
            // a client that has gone away no longer needs its answer
            let _ = p.reply.send(match &result {
                Ok(done) => Ok(done[i]),
                Err(e) => Err(e.to_string()),
            });
        }
    }
}

fn client(conn: TcpStream, store: &Mutex<Store>, tx: &Sender<Pending>) -> io::Result<()> {
    let mut out = conn.try_clone()?;
    let mut input = BufReader::new(conn);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(LINE_MAX as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        } else if line.len() > LINE_MAX {
            return out.write_all(b"ERR line too long\n");
        }
        out.write_all(&answer(&line, store, tx))?;
    }
}

fn answer(line: &[u8], store: &Mutex<Store>, tx: &Sender<Pending>) -> Vec<u8> {
    let change = match parse(line) {
        Err(e) => return format!("ERR {e}\n").into_bytes(),
        Ok(Cmd::Get(k)) => {
            return match lock(store).get(k) {
                None => b"NOT_FOUND\n".to_vec(),
                Some(v) if v.contains(&b'\n') => b"ERR value contains a newline\n".to_vec(),
                Some(v) => [b"VALUE ", v, b"\n"].concat(),
            };
        }
        Ok(Cmd::Syncs) => return format!("SYNCS {}\n", lock(store).syncs()).into_bytes(),
        Ok(Cmd::Set(k, v)) => {
            // checked here so one oversized write never fails other clients' batch
            if let Err(e) = check(k, v) {
                return format!("ERR {e}\n").into_bytes();
            }
            Change::Set(k.to_vec(), v.to_vec())
        }
        Ok(Cmd::Del(k)) => Change::Del(k.to_vec()),
    };
    let (reply, result) = mpsc::channel();
    if tx.send(Pending { change, reply }).is_err() {
        return b"ERR the commit thread has stopped\n".to_vec();
    }
    match result.recv() {
        Ok(Ok(true)) => b"OK\n".to_vec(),
        Ok(Ok(false)) => b"NOT_FOUND\n".to_vec(),
        Ok(Err(e)) => format!("ERR {e}\n").into_bytes(),
        Err(_) => b"ERR the commit thread has stopped\n".to_vec(),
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
