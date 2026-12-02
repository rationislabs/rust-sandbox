//! SIGKILLs `kvlog serve` at random moments while clients write, then checks that every write a
//! client got `OK` for is still there.

use kvlog::{Store, stress_value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CLIENTS: usize = 16;

/// A temporary folder, removed when dropped (declare it before the server that uses it).
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for Dir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

fn tmp(name: &str) -> Dir {
    let dir = std::env::temp_dir().join(format!("kvlog-serve-crash-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    Dir(dir)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|v| v.parse().unwrap())
}

/// A running `kvlog serve --port 0`, killed when dropped.
struct Server {
    child: Child,
    addr: SocketAddr,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &Path, args: &[&str], crash_at: Option<&str>) -> Server {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kvlog"));
    c.arg("--dir")
        .arg(dir)
        .args(["serve", "--port", "0"])
        .args(args)
        .env_remove("KVLOG_DIR")
        .env_remove("KVLOG_CRASH_AT")
        .stdout(Stdio::piped());
    if let Some(p) = crash_at {
        c.env("KVLOG_CRASH_AT", p);
    }
    let mut child = c.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim_end()
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("unexpected first line {line:?}"))
        .parse()
        .unwrap();
    Server { child, addr }
}

fn key(client: usize, i: u64) -> Vec<u8> {
    format!("c{client}-{i}").into_bytes()
}

/// Sets `c<client>-<i>` for i = start, start+1, ... until the connection fails or `max` writes
/// were sent. Returns the acknowledged `i`s and the first `i` never sent, so a later round never
/// reuses an index that may be in flight.
fn writer(
    addr: SocketAddr,
    client: usize,
    start: u64,
    max: u64,
    acks: &AtomicU64,
) -> (Vec<u64>, u64) {
    let mut acked = Vec::new();
    let Ok(mut out) = TcpStream::connect(addr) else {
        return (acked, start);
    };
    // a server that stops answering fails the test instead of hanging it
    out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut input = BufReader::new(out.try_clone().unwrap());
    let mut reply = Vec::new();
    for i in start..start + max {
        let line = [&b"SET "[..], &key(client, i), b" ", &stress_value(i), b"\n"].concat();
        reply.clear();
        if out.write_all(&line).is_err()
            || input.read_until(b'\n', &mut reply).is_err()
            || reply != b"OK\n"
        {
            return (acked, i + 1);
        }
        acked.push(i);
        acks.fetch_add(1, Ordering::Relaxed);
    }
    (acked, start + max)
}

#[test]
fn acked_writes_survive_server_sigkill() {
    let seed = env_u64("KVLOG_CRASH_SEED").unwrap_or_else(|| fastrand::u64(..));
    let rounds = env_u64("KVLOG_SERVE_CRASH_ROUNDS").unwrap_or(200);
    let mut rng = fastrand::Rng::with_seed(seed);
    let dir = tmp("loop");
    let mut next = [0u64; MAX_CLIENTS];
    let mut acked: Vec<(usize, u64)> = Vec::new();
    for round in 0..rounds {
        let ctx = format!("KVLOG_CRASH_SEED={seed}, round {round}");
        let args: &[&str] = if round % 2 == 0 {
            &[]
        } else {
            &["--no-group-commit"]
        };
        let server = start(&dir, args, None);
        let clients = rng.usize(1..=MAX_CLIENTS);
        let kill_after = rng.u64(1..=100);
        let acks = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..clients)
            .map(|c| {
                let (addr, acks, from) = (server.addr, Arc::clone(&acks), next[c]);
                thread::spawn(move || writer(addr, c, from, u64::MAX - from, &acks))
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(60);
        while acks.load(Ordering::Relaxed) < kill_after
            && !threads.iter().all(thread::JoinHandle::is_finished)
        {
            assert!(Instant::now() < deadline, "{ctx}: no progress for 60 s");
            thread::sleep(Duration::from_millis(1));
        }
        drop(server);
        let store = Store::open(&dir).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        for (c, t) in threads.into_iter().enumerate() {
            let (mine, end) = t.join().unwrap();
            let unacked = (next[c]..end)
                .filter(|i| !mine.contains(i) && store.get(&key(c, *i)).is_some())
                .count();
            assert!(
                unacked <= 1,
                "{ctx}: client {c} has {unacked} unacknowledged keys"
            );
            acked.extend(mine.into_iter().map(|i| (c, i)));
            next[c] = end;
        }
        for &(c, i) in &acked {
            assert_eq!(
                store.get(&key(c, i)),
                Some(&stress_value(i)[..]),
                "{ctx}: c{c}-{i} acknowledged but lost"
            );
        }
    }
}

#[test]
fn crash_mid_batch_keeps_acked() {
    let dir = tmp("batch");
    let mut server = start(&dir, &[], Some("after-batch-write"));
    let barrier = Arc::new(Barrier::new(MAX_CLIENTS));
    let acks = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..MAX_CLIENTS)
        .map(|c| {
            let (addr, barrier, acks) = (server.addr, Arc::clone(&barrier), Arc::clone(&acks));
            thread::spawn(move || {
                barrier.wait();
                // capped, so a server that never batches fails below instead of running forever
                writer(addr, c, 0, 1_000, &acks)
            })
        })
        .collect();
    let written: Vec<(Vec<u64>, u64)> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the server never reached a batch of two or more writes"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.signal(), Some(6));
    let store = Store::open(&dir).unwrap();
    let mut unacked = 0;
    for (c, (mine, end)) in written.iter().enumerate() {
        for &i in mine {
            assert_eq!(store.get(&key(c, i)), Some(&stress_value(i)[..]));
        }
        let extra = (0..*end)
            .filter(|i| !mine.contains(i) && store.get(&key(c, *i)).is_some())
            .count();
        assert!(extra <= 1, "client {c} has {extra} unacknowledged keys");
        unacked += extra;
    }
    // the aborted batch held two or more writes that reached the file but were never answered
    assert!(
        unacked >= 2,
        "{unacked} unacknowledged keys: the aborted batch's clients were told OK"
    );
}
