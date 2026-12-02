//! The hidden `kvlog bench`: writes per second for 1 to 32 clients, group commit off and on.

use crate::stress_value;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

pub const CLIENTS: [usize; 6] = [1, 2, 4, 8, 16, 32];

/// A `kvlog serve --port 0` on its own temporary folder; killed and removed when dropped.
struct Server {
    child: Child,
    addr: SocketAddr,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn start(exe: &Path, group_commit: bool) -> Result<Server, Box<dyn Error>> {
    let mode = if group_commit { "on" } else { "off" };
    let dir = std::env::temp_dir().join(format!("kvlog-bench-{mode}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut cmd = Command::new(exe);
    cmd.arg("--dir").arg(&dir).args(["serve", "--port", "0"]);
    if !group_commit {
        cmd.arg("--no-group-commit");
    }
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().ok_or("no stdout")?).read_line(&mut line)?;
    // built before parsing, so a failed start still kills the child and removes the folder
    let mut server = Server {
        child,
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        dir,
    };
    server.addr = line
        .trim_end()
        .strip_prefix("listening on ")
        .ok_or_else(|| format!("kvlog serve said {line:?}"))?
        .parse()?;
    Ok(server)
}

fn request(input: &mut BufReader<TcpStream>, line: &[u8]) -> io::Result<String> {
    input.get_mut().write_all(line)?;
    let mut reply = String::new();
    input.read_line(&mut reply)?;
    Ok(reply)
}

fn syncs(addr: SocketAddr) -> Result<u64, Box<dyn Error>> {
    let mut input = BufReader::new(TcpStream::connect(addr)?);
    let reply = request(&mut input, b"SYNCS\n")?;
    Ok(reply
        .trim_end()
        .strip_prefix("SYNCS ")
        .ok_or_else(|| format!("SYNCS said {reply:?}"))?
        .parse()?)
}

/// `clients` connections set distinct keys for `time`; returns the acknowledged writes and the
/// seconds from the common start until the last client finished.
fn load(addr: SocketAddr, clients: usize, time: Duration, tag: &str) -> io::Result<(u64, f64)> {
    let barrier = Arc::new(Barrier::new(clients + 1));
    let threads: Vec<_> = (0..clients)
        .map(|t| {
            let (barrier, tag) = (Arc::clone(&barrier), tag.to_owned());
            let conn = TcpStream::connect(addr);
            thread::spawn(move || -> io::Result<u64> {
                barrier.wait();
                let mut input = BufReader::new(conn?);
                let end = Instant::now() + time;
                let mut oks = 0;
                for i in 0u64.. {
                    if Instant::now() >= end {
                        break;
                    }
                    let key = format!("SET b{tag}-{t}-{i} ");
                    let line = [key.as_bytes(), &stress_value(i), b"\n"].concat();
                    if request(&mut input, &line)? != "OK\n" {
                        return Err(io::Error::other("a SET was not acknowledged"));
                    }
                    oks += 1;
                }
                Ok(oks)
            })
        })
        .collect();
    barrier.wait();
    let started = Instant::now();
    let mut oks = 0;
    for t in threads {
        oks += t.join().expect("client thread")?;
    }
    Ok((oks, started.elapsed().as_secs_f64()))
}

/// One cell: warm up, then `(writes per second, writes per sync)`.
fn measure(
    addr: SocketAddr,
    clients: usize,
    seconds: f64,
    tag: &str,
) -> Result<(f64, f64), Box<dyn Error>> {
    load(
        addr,
        clients,
        Duration::from_secs_f64(seconds / 6.0),
        &format!("{tag}w"),
    )?;
    let before = syncs(addr)?;
    let (oks, elapsed) = load(addr, clients, Duration::from_secs_f64(seconds), tag)?;
    let synced = syncs(addr)? - before;
    #[allow(clippy::cast_precision_loss)] // counts far below 2^52
    Ok((oks as f64 / elapsed, oks as f64 / synced.max(1) as f64))
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Runs `exe serve` twice (group commit off and on) and returns the Markdown table. Each repeat
/// measures every client count on both servers back to back, alternating which goes first, so
/// drifting machine load cannot favour one mode.
pub fn run(exe: &Path, seconds: f64, repeats: u64) -> Result<String, Box<dyn Error>> {
    if seconds.is_nan() || seconds <= 0.0 {
        return Err("--seconds must be above 0".into());
    }
    let servers = [start(exe, false)?, start(exe, true)?];
    // cells[mode][client count] = (writes/s, writes per sync) per repeat
    let mut cells = vec![vec![Vec::new(); CLIENTS.len()]; 2];
    for r in 0..repeats {
        for (c, &clients) in CLIENTS.iter().enumerate() {
            let order = if r % 2 == 0 { [0, 1] } else { [1, 0] };
            for mode in order {
                let tag = format!("{mode}-{clients}-{r}");
                cells[mode][c].push(measure(servers[mode].addr, clients, seconds, &tag)?);
            }
        }
    }
    let mut out =
        String::from("| clients | writes/s, off | writes/s, on | mean batch, on | on ÷ off |\n");
    out.push_str("|---:|---:|---:|---:|---:|\n");
    for (c, clients) in CLIENTS.iter().enumerate() {
        let off = median(cells[0][c].iter().map(|x| x.0).collect());
        let on = median(cells[1][c].iter().map(|x| x.0).collect());
        let batch = median(cells[1][c].iter().map(|x| x.1).collect());
        writeln!(
            out,
            "| {clients} | {off:.0} | {on:.0} | {batch:.1} | {:.2} |",
            on / off
        )?;
    }
    Ok(out)
}
