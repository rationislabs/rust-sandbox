//! `kvlog serve` over real TCP connections: the protocol, `OK` only after the sync, group commit.

use kvlog::Store;
use kvlog::server::LINE_MAX;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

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
    let dir = std::env::temp_dir().join(format!("kvlog-serve-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    Dir(dir)
}

fn kvlog(dir: &Path, args: &[&str], crash_at: Option<&str>) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kvlog"));
    c.arg("--dir")
        .arg(dir)
        .args(args)
        .env_remove("KVLOG_DIR")
        .env_remove("KVLOG_CRASH_AT");
    if let Some(p) = crash_at {
        c.env("KVLOG_CRASH_AT", p);
    }
    c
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
    let mut child = kvlog(dir, &[&["serve", "--port", "0"], args].concat(), crash_at)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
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

struct Conn {
    input: BufReader<TcpStream>,
    out: TcpStream,
}

fn connect(addr: SocketAddr) -> Conn {
    let out = TcpStream::connect(addr).unwrap();
    // a server that stops answering fails the test instead of hanging it
    out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    Conn {
        input: BufReader::new(out.try_clone().unwrap()),
        out,
    }
}

impl Conn {
    /// Sends one line, returns the reply line with its `\n` (empty on EOF or error).
    fn raw(&mut self, line: &[u8]) -> Vec<u8> {
        let mut reply = Vec::new();
        if self.out.write_all(&[line, b"\n"].concat()).is_ok() {
            let _ = self.input.read_until(b'\n', &mut reply);
        }
        reply
    }

    fn send(&mut self, line: &str) -> String {
        let reply = self.raw(line.as_bytes());
        String::from_utf8(reply).unwrap().trim_end().to_owned()
    }

    fn reply(&mut self) -> String {
        let mut reply = String::new();
        self.input.read_line(&mut reply).unwrap();
        reply.trim_end().to_owned()
    }
}

fn exits_1(out: &Output, stderr_has: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(stderr_has), "{stderr}");
}

fn syncs(c: &mut Conn) -> u64 {
    c.send("SYNCS")
        .strip_prefix("SYNCS ")
        .unwrap()
        .parse()
        .unwrap()
}

/// `clients` connections behind a barrier, each setting `per` distinct keys; returns SYNCS after.
fn concurrent_sets(server: &Server, clients: usize, per: usize) -> u64 {
    let barrier = Arc::new(Barrier::new(clients));
    let threads: Vec<_> = (0..clients)
        .map(|t| {
            let (addr, barrier) = (server.addr, Arc::clone(&barrier));
            thread::spawn(move || {
                let mut c = connect(addr);
                barrier.wait();
                for i in 0..per {
                    assert_eq!(c.send(&format!("SET k{t}-{i} v")), "OK");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    syncs(&mut connect(server.addr))
}

#[test]
fn protocol_round_trip() {
    let dir = tmp("proto");
    let server = start(&dir, &[], None);
    let mut c = connect(server.addr);
    assert_eq!(c.send("SET city Vienna"), "OK");
    assert_eq!(c.send("GET city"), "VALUE Vienna");
    assert_eq!(c.send("DEL city"), "OK");
    assert_eq!(c.send("GET city"), "NOT_FOUND");
    assert_eq!(c.send("DEL city"), "NOT_FOUND");
    assert_eq!(c.send("SET a b c\r"), "OK");
    assert_eq!(c.send("GET a"), "VALUE b c");
    assert!(c.send("PING").starts_with("ERR "));
    assert_eq!(c.send("GET a"), "VALUE b c");
}

#[test]
fn writes_survive_restart() {
    let dir = tmp("restart");
    let server = start(&dir, &[], None);
    assert_eq!(connect(server.addr).send("SET x 1"), "OK");
    drop(server);
    assert_eq!(Store::open(&dir).unwrap().get(b"x"), Some(&b"1"[..]));
}

#[test]
fn non_utf8_round_trip() {
    let dir = tmp("bytes");
    let server = start(&dir, &[], None);
    let mut c = connect(server.addr);
    assert_eq!(c.raw(b"SET k\xff v\xfe"), b"OK\n");
    assert_eq!(c.raw(b"GET k\xff"), b"VALUE v\xfe\n");
}

#[test]
fn two_commands_in_one_write() {
    let dir = tmp("two");
    let server = start(&dir, &[], None);
    let mut c = connect(server.addr);
    c.out.write_all(b"SET a 1\nGET a\n").unwrap();
    assert_eq!(c.reply(), "OK");
    assert_eq!(c.reply(), "VALUE 1");
}

#[test]
fn overlong_line_closes() {
    let dir = tmp("long");
    let server = start(&dir, &[], None);
    let mut c = connect(server.addr);
    c.out.write_all(&vec![b'a'; LINE_MAX + 1]).unwrap();
    assert_eq!(c.reply(), "ERR line too long");
    let mut rest = Vec::new();
    assert_eq!(c.input.read_to_end(&mut rest).unwrap(), 0);
}

#[test]
fn newline_value_refused() {
    let dir = tmp("newline");
    Store::open(&dir).unwrap().set(b"k", b"a\nb").unwrap();
    let server = start(&dir, &[], None);
    assert!(connect(server.addr).send("GET k").starts_with("ERR "));
}

#[test]
fn second_serve_is_locked() {
    let dir = tmp("locked");
    let _server = start(&dir, &[], None);
    let out = kvlog(&dir, &["serve", "--port", "0"], None)
        .output()
        .unwrap();
    exits_1(&out, "the store is in use");
}

#[test]
fn port_in_use_exits_1() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let dir = tmp("port");
    let out = kvlog(&dir, &["serve", "--port", &port], None)
        .output()
        .unwrap();
    exits_1(&out, &format!("127.0.0.1:{port}"));
}

#[test]
fn ok_only_after_sync() {
    let dir = tmp("after-write");
    let mut server = start(&dir, &[], Some("after-write"));
    let reply = connect(server.addr).send("SET a 1");
    assert_ne!(reply, "OK");
    assert_eq!(server.child.wait().unwrap().signal(), Some(6));
}

#[test]
fn group_commit_batches() {
    let dir = tmp("group");
    let server = start(&dir, &[], None);
    let n = concurrent_sets(&server, 16, 50);
    assert!(n < 800, "{n} syncs for 800 writes");
}

#[test]
fn no_group_commit_syncs_each() {
    let dir = tmp("nogroup");
    let server = start(&dir, &["--no-group-commit"], None);
    assert_eq!(concurrent_sets(&server, 16, 50), 800);
}

#[test]
fn client_gone_mid_write_does_not_stop_server() {
    let dir = tmp("gone");
    let server = start(&dir, &[], None);
    for _ in 0..20 {
        for i in 0..8 {
            let mut s = TcpStream::connect(server.addr).unwrap();
            s.write_all(format!("SET g{i} v\n").as_bytes()).unwrap();
        }
    }
    let mut c = connect(server.addr);
    assert_eq!(c.send("SET z 1"), "OK");
    assert_eq!(c.send("GET z"), "VALUE 1");
}

#[test]
fn bench_prints_table() {
    let dir = tmp("bench");
    let out = kvlog(&dir, &["bench", "--seconds", "0.3", "--repeats", "1"], None)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines[0],
        "| clients | writes/s, off | writes/s, on | mean batch, on | on ÷ off |"
    );
    assert!(lines[1].starts_with("|---"));
    assert_eq!(lines.len(), 8, "{stdout}");
    for (row, clients) in lines[2..].iter().zip([1, 2, 4, 8, 16, 32]) {
        let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
        assert_eq!(cells[0], clients.to_string(), "{row}");
        assert!(cells[1].parse::<f64>().unwrap() > 0.0, "{row}");
        assert!(cells[2].parse::<f64>().unwrap() > 0.0, "{row}");
        assert!(cells[3].parse::<f64>().unwrap() >= 1.0, "{row}");
    }
}
