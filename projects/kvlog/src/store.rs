//! The store: snapshot plus write-ahead log, an exclusive lock, fsync before a write counts.

use crate::record::{HEADER_LEN, MAX_KEY, MAX_VALUE, Op, ScanEnd, encode, scan};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Locked,
    Corrupt {
        file: PathBuf,
        offset: u64,
        what: &'static str,
    },
    TooLarge {
        what: &'static str,
        len: usize,
        max: usize,
    },
    Poisoned,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Locked => f.write_str("the store is in use"),
            Error::Corrupt { file, offset, what } => {
                write!(
                    f,
                    "{}: corrupt at byte {offset} ({what}); not opening the store",
                    file.display()
                )
            }
            Error::TooLarge { what, len, max } => {
                write!(f, "{what} is {len} bytes; the limit is {max}")
            }
            Error::Poisoned => f.write_str("an earlier write failed; reopen the store"),
        }
    }
}

impl std::error::Error for Error {}

pub struct Store {
    dir: PathBuf,
    map: BTreeMap<Vec<u8>, Vec<u8>>,
    wal: File,
    wal_len: u64,
    _lock: File,
    torn_bytes: u64,
    poisoned: bool,
    syncs: u64,
}

/// `KVLOG_CRASH_AT=<name>` aborts the process at that point. Compiled only for tests.
#[cfg(any(test, feature = "crash-points"))]
fn crash_at(point: &str) -> bool {
    std::env::var_os("KVLOG_CRASH_AT").is_some_and(|p| p == point)
}

#[cfg(not(any(test, feature = "crash-points")))]
fn crash_at(_point: &str) -> bool {
    false
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// Unit tests make the step named in `FAIL_AT` fail with an I/O error. Compiled only for them.
#[cfg(test)]
fn fail_at(point: &str) -> std::io::Result<()> {
    if FAIL_AT.get() == point {
        Err(std::io::Error::other(format!("injected at {point}")))
    } else {
        Ok(())
    }
}

#[cfg(not(test))]
#[allow(clippy::unnecessary_wraps)]
fn fail_at(_point: &str) -> std::io::Result<()> {
    Ok(())
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

pub(crate) fn check(key: &[u8], value: &[u8]) -> Result<(), Error> {
    if key.len() > MAX_KEY {
        return Err(Error::TooLarge {
            what: "key",
            len: key.len(),
            max: MAX_KEY,
        });
    }
    if value.len() > MAX_VALUE {
        return Err(Error::TooLarge {
            what: "value",
            len: value.len(),
            max: MAX_VALUE,
        });
    }
    Ok(())
}

fn encoded_len(op: Op<'_>) -> u64 {
    let body = match op {
        Op::Set(k, v) => k.len() + v.len(),
        Op::Remove(k) => k.len(),
    };
    (HEADER_LEN + 5 + body) as u64
}

impl Store {
    /// Takes the lock, loads the snapshot, replays the log and cuts off a torn tail. Anything
    /// else that is wrong is corruption: nothing is changed and the store does not open.
    pub fn open(dir: &Path) -> Result<Store, Error> {
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        let lock_path = dir.join("LOCK");
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(io_at(&lock_path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked),
            Err(TryLockError::Error(e)) => return Err(io_at(&lock_path)(e)),
        }

        let mut map = BTreeMap::new();
        let snap_path = dir.join("snapshot");
        match fs::read(&snap_path) {
            Ok(bytes) => {
                let (mut pos, mut removed_at) = (0, None);
                let end = scan(&bytes, |op| {
                    match op {
                        Op::Set(k, v) => {
                            map.insert(k.to_vec(), v.to_vec());
                        }
                        Op::Remove(_) => {
                            removed_at.get_or_insert(pos);
                        }
                    }
                    pos += encoded_len(op);
                });
                let corrupt = |offset, what| Error::Corrupt {
                    file: snap_path.clone(),
                    offset,
                    what,
                };
                match (end, removed_at) {
                    (Err(c), _) => return Err(corrupt(c.offset, c.what)),
                    (Ok(ScanEnd::Torn { at }), _) => {
                        return Err(corrupt(at, "snapshot ends mid-record"));
                    }
                    (Ok(ScanEnd::Clean), Some(at)) => {
                        return Err(corrupt(at, "remove in snapshot"));
                    }
                    (Ok(ScanEnd::Clean), None) => {}
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_at(&snap_path)(e)),
        }

        let wal_path = dir.join("wal");
        let created = !wal_path.exists();
        let mut wal = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&wal_path)
            .map_err(io_at(&wal_path))?;
        let mut bytes = Vec::new();
        wal.read_to_end(&mut bytes).map_err(io_at(&wal_path))?;
        let end = scan(&bytes, |op| match op {
            Op::Set(k, v) => {
                map.insert(k.to_vec(), v.to_vec());
            }
            Op::Remove(k) => {
                map.remove(k);
            }
        });
        let len = bytes.len() as u64;
        let (wal_len, torn_bytes) = match end {
            Err(c) => {
                return Err(Error::Corrupt {
                    file: wal_path,
                    offset: c.offset,
                    what: c.what,
                });
            }
            Ok(ScanEnd::Torn { at }) => {
                wal.set_len(at)
                    .and_then(|()| wal.sync_all())
                    .map_err(io_at(&wal_path))?;
                (at, len - at)
            }
            Ok(ScanEnd::Clean) => (len, 0),
        };
        if created {
            // the new directory entry is durable too
            File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(io_at(dir))?;
        }
        Ok(Store {
            dir: dir.to_owned(),
            map,
            wal,
            wal_len,
            _lock: lock,
            torn_bytes,
            poisoned: false,
            syncs: 0,
        })
    }

    /// Returns only after the records in `buf` are on disk (`sync_data`); a failed write is cut
    /// back off.
    fn append(&mut self, buf: &[u8], records: usize) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let path = self.dir.join("wal");
        if crash_at("half-record") {
            let _ = self.wal.write_all(&buf[..buf.len() / 2]);
            std::process::abort();
        }
        let written = fail_at("append-write")
            .and_then(|()| self.wal.write_all(buf))
            .and_then(|()| {
                if crash_at("after-write") || (records > 1 && crash_at("after-batch-write")) {
                    std::process::abort();
                }
                self.wal.sync_data()
            });
        if let Err(e) = written {
            if self
                .wal
                .set_len(self.wal_len)
                .and_then(|()| self.wal.sync_all())
                .is_err()
            {
                self.poisoned = true;
            }
            return Err(io_at(&path)(e));
        }
        self.wal_len += buf.len() as u64;
        self.syncs += 1;
        Ok(())
    }

    pub fn set(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        check(key, value)?;
        self.append(&encode(Op::Set(key, value)), 1)?;
        self.map.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.map.get(key).map(Vec::as_slice)
    }

    /// `Ok(false)` for an unknown key, and nothing is written.
    pub fn remove(&mut self, key: &[u8]) -> Result<bool, Error> {
        if !self.map.contains_key(key) {
            return Ok(false);
        }
        self.append(&encode(Op::Remove(key)), 1)?;
        self.map.remove(key);
        Ok(true)
    }

    /// Writes the batch with one sync, then applies it in order. One `bool` per op: a set is
    /// always `true`; a remove is `true` if the key existed at its turn, else nothing is written
    /// for it. An oversized set or a failed write rejects the whole batch and changes nothing.
    pub fn apply(&mut self, ops: &[Op<'_>]) -> Result<Vec<bool>, Error> {
        for op in ops {
            if let Op::Set(k, v) = op {
                check(k, v)?;
            }
        }
        // presence of keys this batch has touched so far
        let mut seen: BTreeMap<&[u8], bool> = BTreeMap::new();
        let mut buf = Vec::new();
        let mut done = Vec::with_capacity(ops.len());
        let mut records = 0;
        for &op in ops {
            let (key, present) = match op {
                Op::Set(k, _) => (k, true),
                Op::Remove(k) => (k, false),
            };
            let applies = present || *seen.get(key).unwrap_or(&self.map.contains_key(key));
            if applies {
                buf.extend(encode(op));
                records += 1;
                seen.insert(key, present);
            }
            done.push(applies);
        }
        if records > 0 {
            self.append(&buf, records)?;
        }
        for (&op, &applies) in ops.iter().zip(&done) {
            match op {
                Op::Set(k, v) => {
                    self.map.insert(k.to_vec(), v.to_vec());
                }
                Op::Remove(k) if applies => {
                    self.map.remove(k);
                }
                Op::Remove(_) => {}
            }
        }
        Ok(done)
    }

    /// Successful syncs of appended records since the store opened.
    pub fn syncs(&self) -> u64 {
        self.syncs
    }

    /// Sorted by key.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.map.iter().map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    /// Writes every key to a new snapshot, swaps it in, then empties the log. A crash at any
    /// point leaves a state that opens to the same keys.
    pub fn compact(&mut self) -> Result<(), Error> {
        let tmp = self.dir.join("snapshot.tmp");
        let snap = self.dir.join("snapshot");
        let wal = self.dir.join("wal");
        let bytes: Vec<u8> = self
            .map
            .iter()
            .flat_map(|(k, v)| encode(Op::Set(k, v)))
            .collect();
        let mut f = File::create(&tmp).map_err(io_at(&tmp))?;
        f.write_all(&bytes)
            .and_then(|()| f.sync_all())
            .map_err(io_at(&tmp))?;
        if crash_at("after-snapshot-sync") {
            std::process::abort();
        }
        fs::rename(&tmp, &snap).map_err(io_at(&snap))?;
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(io_at(&self.dir))?;
        if crash_at("after-rename") {
            std::process::abort();
        }
        self.wal.set_len(0).map_err(io_at(&wal))?;
        // the snapshot holds every key, so the log is empty from here even if the sync fails
        self.wal_len = 0;
        fail_at("compact-wal-sync")
            .and_then(|()| self.wal.sync_all())
            .map_err(io_at(&wal))
    }

    /// Bytes of an unfinished write cut off the end of the log when the store opened.
    pub fn torn_bytes(&self) -> u64 {
        self.torn_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kvlog-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn keys(dir: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
        let s = Store::open(dir).unwrap();
        s.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect()
    }

    fn kv(pairs: &[(&str, &str)]) -> Vec<(Vec<u8>, Vec<u8>)> {
        pairs
            .iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect()
    }

    fn len(path: PathBuf) -> u64 {
        fs::metadata(path).unwrap().len()
    }

    /// set a=1, b=2, c=3: 57 bytes of wal, the last record at 38.
    fn abc(dir: &Path) -> Vec<u8> {
        let mut s = Store::open(dir).unwrap();
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            s.set(k.as_bytes(), v.as_bytes()).unwrap();
        }
        drop(s);
        fs::read(dir.join("wal")).unwrap()
    }

    #[test]
    fn set_get_remove_reopen() {
        let d = tmp("sgr");
        let mut s = Store::open(&d).unwrap();
        s.set(b"a", b"1").unwrap();
        s.set(b"b", b"2").unwrap();
        assert_eq!(s.get(b"a"), Some(&b"1"[..]));
        assert!(s.remove(b"a").unwrap());
        let before = len(d.join("wal"));
        assert!(!s.remove(b"zz").unwrap());
        assert_eq!(len(d.join("wal")), before);
        drop(s);
        assert_eq!(keys(&d), kv(&[("b", "2")]));
    }

    #[test]
    fn cut_at_every_offset_of_last_record() {
        let full = abc(&tmp("cut-src"));
        assert_eq!(full.len(), 57);
        for cut in 38..57 {
            let d = tmp(&format!("cut-{cut}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("wal"), &full[..cut]).unwrap();
            let mut s = Store::open(&d).unwrap();
            assert_eq!(s.torn_bytes(), cut as u64 - 38, "cut {cut}");
            assert_eq!(s.iter().count(), 2, "cut {cut}");
            assert_eq!(len(d.join("wal")), 38, "cut {cut}");
            s.set(b"c", b"3").unwrap();
            drop(s);
            assert_eq!(
                keys(&d),
                kv(&[("a", "1"), ("b", "2"), ("c", "3")]),
                "cut {cut}"
            );
        }
    }

    #[test]
    fn flipped_byte_mid_log_refuses_and_leaves_file() {
        let d = tmp("flip");
        let mut wal = abc(&d);
        wal[37] ^= 0xFF;
        fs::write(d.join("wal"), &wal).unwrap();
        match Store::open(&d) {
            Err(Error::Corrupt {
                file, offset: 19, ..
            }) => assert!(file.ends_with("wal")),
            other => panic!("{:?}", other.err()),
        }
        assert_eq!(fs::read(d.join("wal")).unwrap(), wal);
    }

    #[test]
    fn bad_snapshot_is_corruption() {
        let d = tmp("badsnap");
        fs::create_dir_all(&d).unwrap();
        let mut rec = crate::record::encode(crate::record::Op::Set(b"a", b"1"));
        *rec.last_mut().unwrap() ^= 0xFF;
        fs::write(d.join("snapshot"), &rec).unwrap();
        match Store::open(&d) {
            Err(Error::Corrupt {
                file, offset: 0, ..
            }) => assert!(file.ends_with("snapshot")),
            other => panic!("{:?}", other.err()),
        }
        assert!(!d.join("wal").exists());
        assert_eq!(fs::read(d.join("snapshot")).unwrap(), rec);

        let rec = crate::record::encode(crate::record::Op::Remove(b"a"));
        fs::write(d.join("snapshot"), &rec).unwrap();
        assert!(matches!(
            Store::open(&d),
            Err(Error::Corrupt {
                what: "remove in snapshot",
                ..
            })
        ));
        assert!(!d.join("wal").exists());
        assert_eq!(fs::read(d.join("snapshot")).unwrap(), rec);
    }

    #[test]
    fn second_open_is_locked() {
        let d = tmp("lock");
        let first = Store::open(&d).unwrap();
        assert!(matches!(Store::open(&d), Err(Error::Locked)));
        drop(first);
        assert!(Store::open(&d).is_ok());
    }

    #[test]
    fn compact_keeps_state() {
        let d = tmp("compact");
        let mut s = Store::open(&d).unwrap();
        for k in ["a", "b", "c"] {
            s.set(k.as_bytes(), k.as_bytes()).unwrap();
        }
        s.remove(b"a").unwrap();
        s.compact().unwrap();
        assert!(d.join("snapshot").exists() && !d.join("snapshot.tmp").exists());
        assert_eq!(len(d.join("wal")), 0);
        drop(s);
        assert_eq!(keys(&d), kv(&[("b", "b"), ("c", "c")]));
        Store::open(&d).unwrap().set(b"d", b"d").unwrap();
        assert_eq!(keys(&d), kv(&[("b", "b"), ("c", "c"), ("d", "d")]));
    }

    #[test]
    fn stale_snapshot_tmp_is_ignored() {
        let d = tmp("stale");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("snapshot.tmp"), b"junk").unwrap();
        Store::open(&d).unwrap().set(b"a", b"1").unwrap();
        assert_eq!(keys(&d), kv(&[("a", "1")]));
        Store::open(&d).unwrap().compact().unwrap();
        assert_eq!(keys(&d), kv(&[("a", "1")]));
        assert!(!d.join("snapshot.tmp").exists());
    }

    #[test]
    fn limits() {
        let d = tmp("limits");
        let mut s = Store::open(&d).unwrap();
        s.set(&vec![b'k'; 65_536], b"v").unwrap();
        let before = len(d.join("wal"));
        assert!(matches!(
            s.set(&vec![b'k'; 65_537], b"v"),
            Err(Error::TooLarge {
                what: "key",
                len: 65_537,
                max: 65_536
            })
        ));
        assert!(matches!(
            s.set(b"k", &vec![0; 16_777_217]),
            Err(Error::TooLarge { what: "value", .. })
        ));
        assert_eq!(len(d.join("wal")), before);
    }

    #[test]
    fn failed_wal_sync_in_compact_then_failed_write_leaves_wal_empty() {
        let d = tmp("compact-sync");
        let mut s = Store::open(&d).unwrap();
        s.set(b"a", b"1").unwrap();
        s.set(b"b", b"2").unwrap();
        FAIL_AT.set("compact-wal-sync");
        assert!(s.compact().is_err());
        FAIL_AT.set("append-write");
        assert!(s.set(b"c", b"3").is_err());
        FAIL_AT.set("");
        assert_eq!(len(d.join("wal")), 0);
        drop(s);
        assert_eq!(keys(&d), kv(&[("a", "1"), ("b", "2")]));
    }

    fn batch() -> Vec<Op<'static>> {
        vec![
            Op::Set(b"a", b"1"),
            Op::Set(b"b", b"2"),
            Op::Remove(b"a"),
            Op::Remove(b"a"),
            Op::Set(b"c", b"3"),
            Op::Remove(b"zz"),
        ]
    }

    #[test]
    fn apply_matches_one_by_one() {
        let dir = tmp("apply");
        let mut store = Store::open(&dir).unwrap();
        assert_eq!(
            store.apply(&batch()).unwrap(),
            [true, true, true, false, true, false]
        );
        assert_eq!(store.syncs(), 1);
        drop(store);
        let each_dir = tmp("apply-each");
        let mut each = Store::open(&each_dir).unwrap();
        for op in batch() {
            match op {
                Op::Set(key, value) => each.set(key, value).unwrap(),
                Op::Remove(key) => {
                    each.remove(key).unwrap();
                }
            }
        }
        drop(each);
        assert_eq!(keys(&dir), kv(&[("b", "2"), ("c", "3")]));
        assert_eq!(keys(&dir), keys(&each_dir));
    }

    #[test]
    fn apply_failed_write_changes_nothing() {
        let d = tmp("apply-fail");
        let before = abc(&d);
        let mut s = Store::open(&d).unwrap();
        FAIL_AT.set("append-write");
        assert!(
            s.apply(&[Op::Set(b"d", b"4"), Op::Set(b"e", b"5")])
                .is_err()
        );
        FAIL_AT.set("");
        assert_eq!(s.syncs(), 0);
        assert_eq!(s.get(b"d"), None);
        assert_eq!(s.get(b"e"), None);
        assert_eq!(fs::read(d.join("wal")).unwrap(), before);
    }

    #[test]
    fn apply_over_limit_rejects_batch() {
        let d = tmp("apply-limit");
        let mut s = Store::open(&d).unwrap();
        let big = vec![0; MAX_VALUE + 1];
        assert!(matches!(
            s.apply(&[Op::Set(b"a", b"1"), Op::Set(b"k", &big)]),
            Err(Error::TooLarge { what: "value", .. })
        ));
        assert_eq!(s.get(b"a"), None);
        assert_eq!(len(d.join("wal")), 0);
    }

    #[test]
    fn apply_empty_writes_nothing() {
        let d = tmp("apply-empty");
        let mut s = Store::open(&d).unwrap();
        assert_eq!(s.apply(&[]).unwrap(), Vec::<bool>::new());
        assert_eq!(s.apply(&[Op::Remove(b"zz")]).unwrap(), [false]);
        assert_eq!(s.syncs(), 0);
        assert_eq!(len(d.join("wal")), 0);
    }
}
