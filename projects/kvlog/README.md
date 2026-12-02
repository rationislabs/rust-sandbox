# kvlog

A tiny key-value store that survives being killed. Every write is appended to a checksummed
log and synced to disk before it counts; on start the store replays the log and cuts off a
write the crash interrupted. A test kills it with SIGKILL hundreds of times at random moments
and checks that no acknowledged write is ever lost. The store is kept as small as that allows.

```console
$ kvlog set city Vienna
$ kvlog set country Austria
$ kvlog get city
Vienna
$ kvlog list
city	Vienna
country	Austria
$ kvlog rm city
$ kvlog list --prefix c
country	Austria
$ kvlog compact
$ kvlog get city
kvlog: no such key: city
```

`get` and `rm` of an unknown key exit 1. `list` prints `key<TAB>value`, sorted, with `\`, tab,
newline and CR escaped, so every entry is one line; bytes that are not UTF-8 print as `\xNN`.

## Where the data lives

`--dir`, else `KVLOG_DIR`, else `$XDG_DATA_HOME/kvlog`, else `~/.local/share/kvlog` (the same
order as [todo](../todo/)). The folder holds:

- `wal`: the write-ahead log, one record per `set` or `rm`;
- `snapshot`: every key at the last `compact` (same record format, sets only);
- `snapshot.tmp`: while a `compact` runs, or left by a crash in one until the next `compact`
  (opening never reads it);
- `LOCK`: held exclusively while a store is open; a second process gets `the store is in use`.

## Record format

Little-endian, CRC-32 (IEEE):

| Bytes | Field |
|---|---|
| 0..4 | payload length |
| 4..8 | CRC of the 4 length bytes |
| 8..12 | CRC of the payload |
| payload | `op` (1 = set, 2 = remove), key length (u32), key, value |

The length has its own checksum so a damaged length is caught as corruption instead of looking
like a write that was cut short.

## Recovery

Opening scans the log record by record:

| What it finds | Verdict |
|---|---|
| end of file | clean |
| 1 to 11 bytes left, or a length running past the end | torn tail: dropped |
| a bad length checksum, anywhere | corruption |
| a bad payload checksum on the last record | torn tail: dropped |
| a bad payload checksum with more records after it | corruption |
| good checksums around a malformed payload | corruption |

A torn tail is a write that was never acknowledged: it is cut off (with a notice saying how many
bytes) and the store opens. Corruption is never "repaired": the store refuses to open, changes
nothing and names the file and byte offset. A torn or remove record in `snapshot` is corruption.

`compact` writes `snapshot.tmp`, syncs it, renames it over `snapshot`, syncs the folder, then
empties `wal`. A crash at any step leaves either the old snapshot and the full log, or the new
snapshot and a log that replays to the same keys.

## Serve

`kvlog serve` shares one store with many clients over TCP, one command per line, on
`127.0.0.1` only (port 7878 by default; `--port 0` picks a free one). Readable enough to use
with `nc`:

```console
$ kvlog serve
listening on 127.0.0.1:7878
```

```console
$ nc localhost 7878
SET city Vienna
OK
GET city
VALUE Vienna
DEL city
OK
GET city
NOT_FOUND
```

| Command | Reply |
|---|---|
| `SET <key> <value>` | `OK` once the write is synced |
| `GET <key>` | `VALUE <value>` or `NOT_FOUND` |
| `DEL <key>` | `OK` once synced, or `NOT_FOUND` (nothing written) |
| `SYNCS` | `SYNCS <n>`: syncs since the server started |
| anything else | `ERR <message>`; the connection stays open |

A key is one word; a value is the rest of the line, so it may hold spaces but not newlines
(`GET` of a value with a newline, set through the library, answers `ERR`). Bytes need not be
UTF-8. A line longer than the largest legal `SET` gets `ERR line too long` and the connection is
closed. There is no login, no TLS and no shutdown command: stop it with Ctrl-C or a kill, which
is what the store is built to survive.

### Group commit

Each connection has its own thread. `GET` reads under the store lock. `SET` and `DEL` go to one
commit thread, which takes every write waiting at that moment, appends them all, syncs once,
and only then answers each client `OK`. `--no-group-commit` limits a batch to one write, so both
modes run the same code. While the commit thread syncs it holds the store lock, so a `GET` can
wait for up to one sync (about 1 ms here).

Writes per second, each client sending `SET` with a fresh key and a 1 to 2,048-byte value and
waiting for `OK` before the next; 3 s per cell after a warm-up, median of 3 repeats, both servers
measured back to back in alternating order (`cargo run --release -p kvlog -- bench`). AMD Ryzen 5
2500U, Linux 5.4, ext4 on LVM on a laptop SSD; load average 0.85 at the start, 2.14 at the end
(the bench's own clients and servers).

| clients | writes/s, off | writes/s, on | mean batch, on | on ÷ off |
|---:|---:|---:|---:|---:|
| 1 | 1052 | 1001 | 1.0 | 0.95 |
| 2 | 1078 | 1020 | 1.0 | 0.95 |
| 4 | 1088 | 2206 | 2.0 | 2.03 |
| 8 | 1143 | 4311 | 4.0 | 3.77 |
| 16 | 1119 | 7942 | 8.0 | 7.10 |
| 32 | 1096 | 14069 | 18.6 | 12.84 |

Without group commit the server is pinned at one sync per write, about 1,100 per second however
many clients wait. With it, each sync carries more writes while syncs per second fall only a
little (about 1,000 at 16 clients, 760 at 32, as each sync writes more bytes), so throughput
grows almost in step with the batch.

A batch holds about half the clients, not all of them. The clients answered by one sync send
their next write while the following batch is already syncing, so they wait for the sync after
that: the clients settle into two groups that take turns. With two clients that means one write
per sync, and no gain at all. At one client the two modes run the same steps; the 5% gap is the
difference between two runs, not a cost of group commit. The curve was still climbing at 32
clients (an earlier run on a busier machine gave 14,521, 13.7×); where it flattens was not
measured.

## The crash test

`cargo test -p kvlog --test crash`:

- **Kill loop.** A hidden `kvlog stress` sets `key0`, `key1`, ... and prints `ack <i>` after each
  sync. The test reads acks, sends SIGKILL after a random number, reopens the store and checks
  that every acknowledged key holds its value, with at most one more key (the write in flight).
  200 rounds on one folder by default; every second round compacts every 25 writes and is killed
  around the 25th ack, as compaction starts. Those kills land while it builds the snapshot in
  memory, not in its file steps: those are covered by the crash points below. `KVLOG_CRASH_ROUNDS` raises the count (2,000 rounds pass in release mode),
  and `KVLOG_CRASH_SEED` replays a failing run.
- **Crash points.** SIGKILL rarely lands between two particular lines, so the store has named
  abort points for the moments that matter: `half-record` (half a record written),
  `after-write` (written, not synced), `after-batch-write` (a batch of two or more records
  written, not synced), `after-snapshot-sync` and `after-rename` (inside `compact`). `KVLOG_CRASH_AT=<name>` aborts there. They exist only when the `crash-points`
  feature is on; the crate turns it on for its own tests through a dev-dependency on itself, so
  a normal build ignores `KVLOG_CRASH_AT`.
- **Over the network.** `cargo test -p kvlog --test serve_crash` starts `kvlog serve`, connects
  1 to 16 clients that each set their own keys (`c<client>-<i>`), and sends SIGKILL to the server
  after a random number of `OK`s. It reopens the store and checks that every key a client got
  `OK` for, in this round or any earlier one, holds its value, and that each client has at most
  one key it was not told about (its write in flight). 200 rounds on one folder by default,
  group commit on in even rounds and off in odd ones; `KVLOG_SERVE_CRASH_ROUNDS` raises the count
  (1,000 pass in release mode). `KVLOG_CRASH_SEED` replays the random choices (client count, when
  to kill) but not how the threads interleave, so a failure may not repeat exactly.

### What this does not prove

SIGKILL is not a power cut: the operating system's page cache survives it, so a build that
skipped `fsync` would still pass. The tests prove the write ordering and the recovery code, not
the disk. Where `fsync` happens is checked by reading the code: after every appended record, after
cutting a torn tail or a failed write, after creating the log, and three times in `compact`
(snapshot, folder, emptied log). Not synced: the parent of a store folder kvlog creates itself,
so after a power cut a brand-new store could be missing; a store that already exists is not
affected.

### Checked by breaking it

- Treating a bad checksum in the middle of the log as a torn tail fails
  `payload_crc_fail_mid_is_corruption`, `flipped_byte_mid_log_refuses_and_leaves_file` and
  `corrupt_wal_exit_1_names_offset`.
- Opening without replaying the log fails all five crash tests, the kill loop included.
- A server that sends `OK` before the batch is written fails the network kill loop within a few
  rounds (`c0-117 acknowledged but lost`).

## Limits

Keys up to 64 KiB, values up to 16 MiB. The whole store lives in memory. One process at a time;
`kvlog serve` lets many clients share it.

## Speed

One sync per write: 2,000 acknowledged sets in 1.66 s, about 1,200 per second, on an ext4
laptop disk (AMD Ryzen 5 2500U).

## Test

```sh
cargo test -p kvlog
```
