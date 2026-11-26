// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A file system kept in a fixed pool of slots.
//!
//! A medium (a browser's origin private file system, or memory in a test)
//! gives a number of slots, each a byte array read and written by position
//! and made durable by a flush. A slot holds one file: a header naming the
//! file, then the file's bytes. The header is
//!
//! ```text
//! magic "STS1" | generation u64 | name length u16 | name | crc32
//! ```
//!
//! little-endian, the CRC over everything before it, in the first
//! [`HEADER`] bytes of the slot. A slot whose header does not check is free.
//!
//! A rename writes the moved file's header again under its new name and a
//! generation above every other, and flushes it; only then is the header
//! of the file it replaces cleared. A crash between the two leaves two
//! slots naming the file, and opening the pool keeps the one of the larger
//! generation, so the rename is whole or not at all. A torn header write
//! fails its CRC, which leaves the slot's old file in place.
//!
//! A file removed or replaced while a handle has it open keeps its slot,
//! header cleared, until the last handle closes: the handle reads the
//! bytes it opened, and the slot is free only after.
//!
//! Directories are not stored: a directory is there while a file is under
//! it or since it was created in this run of the pool.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::{Backend, BackendFile, Metadata, OpenOptions};

/// Slots a pool reads and writes: each a byte array, by position
pub trait SlotMedium: Send + Sync {
    /// How many slots there are; a medium may grow between calls
    fn slots(&self) -> usize;
    /// Reads at `offset` into `buf`; fewer bytes than asked only at the end
    fn read_at(&self, slot: usize, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    /// Writes all of `buf` at `offset`, growing the slot as needed
    fn write_at(&self, slot: usize, buf: &[u8], offset: u64) -> io::Result<()>;
    fn len(&self, slot: usize) -> io::Result<u64>;
    fn set_len(&self, slot: usize, len: u64) -> io::Result<()>;
    /// Makes every write to the slot so far durable
    fn flush(&self, slot: usize) -> io::Result<()>;
}

/// The bytes at the start of a slot kept for its header
pub const HEADER: u64 = 4096;
const MAGIC: &[u8; 4] = b"STS1";
/// Magic, generation and name length
const FIXED: usize = 4 + 8 + 2;
/// The longest name a header holds
pub const MAX_NAME: usize = HEADER as usize - FIXED - 4;

/// The error a create gives when no slot is free: the pool must grow
/// before another file fits
#[derive(Debug)]
pub struct CapacityExhausted {
    pub slots: usize,
}

impl std::fmt::Display for CapacityExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "capacity exhausted: all {} slots of the file pool hold a file",
            self.slots
        )
    }
}

impl std::error::Error for CapacityExhausted {}

/// Whether `error` is a pool's [`CapacityExhausted`]
pub fn is_capacity_exhausted(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<CapacityExhausted>())
}

fn header_bytes(name: &str, generation: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(FIXED + name.len() + 4);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&generation.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// The name and generation a slot's header gives, if it checks
fn parse_header(bytes: &[u8]) -> Option<(String, u64)> {
    if bytes.len() < FIXED || &bytes[..4] != MAGIC {
        return None;
    }
    let generation = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
    let len = u16::from_le_bytes(bytes[12..14].try_into().ok()?) as usize;
    let end = FIXED.checked_add(len)?;
    let stored = bytes.get(end..end + 4)?;
    if crc32fast::hash(&bytes[..end]).to_le_bytes() != stored {
        return None;
    }
    let name = std::str::from_utf8(&bytes[FIXED..end]).ok()?;
    Some((name.to_owned(), generation))
}

/// What the pool knows of its slots
struct State {
    /// The slot of each file, by name
    names: HashMap<String, usize>,
    /// Open handles by slot
    open: Vec<usize>,
    /// Slots whose file is gone but a handle still reads
    draining: Vec<bool>,
    /// Slots that hold no file, the lowest taken first
    free: BTreeSet<usize>,
    /// Directories created in this run
    dirs: BTreeSet<String>,
    /// Above every generation a header holds
    next_generation: u64,
}

impl State {
    fn track(&mut self, slots: usize) {
        while self.open.len() < slots {
            self.free.insert(self.open.len());
            self.open.push(0);
            self.draining.push(false);
        }
    }

    /// Whether a file or a created directory is under `dir`
    fn has_under(&self, dir: &str) -> bool {
        let under = |name: &String| is_under(name, dir);
        self.names.keys().any(under) || self.dirs.iter().any(under)
    }
}

fn is_under(name: &str, dir: &str) -> bool {
    dir.is_empty() && !name.is_empty()
        || name.len() > dir.len() && name.starts_with(dir) && name.as_bytes()[dir.len()] == b'/'
}

/// A pool of slots as a [`Backend`] mounted at `root`
pub struct SlotFs {
    inner: Arc<Pool>,
}

struct Pool {
    root: PathBuf,
    medium: Arc<dyn SlotMedium>,
    state: parking_lot::Mutex<State>,
}

impl SlotFs {
    /// Reads every slot's header and keeps, for a name two slots give,
    /// the larger generation; the other slot and every slot whose header
    /// does not check are cleared and free
    pub fn open(root: impl Into<PathBuf>, medium: Arc<dyn SlotMedium>) -> io::Result<Self> {
        let mut state = State {
            names: HashMap::new(),
            open: Vec::new(),
            draining: Vec::new(),
            free: BTreeSet::new(),
            dirs: BTreeSet::new(),
            next_generation: 1,
        };
        let slots = medium.slots();
        state.track(slots);
        let mut found: HashMap<String, (usize, u64)> = HashMap::new();
        let mut stale = Vec::new();
        let mut buf = vec![0u8; HEADER as usize];
        for slot in 0..slots {
            let n = read_full(&*medium, slot, &mut buf, 0)?;
            match parse_header(&buf[..n]) {
                Some((name, generation)) => {
                    state.next_generation = state.next_generation.max(generation + 1);
                    match found.get(&name) {
                        Some(&(_, kept)) if kept > generation => stale.push(slot),
                        Some(&(other, _)) => {
                            stale.push(other);
                            found.insert(name, (slot, generation));
                        }
                        None => {
                            found.insert(name, (slot, generation));
                        }
                    }
                }
                // A slot with a magic but no valid header was torn: clear it
                None if n >= 4 && &buf[..4] == MAGIC => stale.push(slot),
                None => {}
            }
        }
        for slot in stale {
            clear_header(&*medium, slot)?;
        }
        for (name, (slot, _)) in found {
            state.free.remove(&slot);
            state.names.insert(name, slot);
        }
        Ok(Self {
            inner: Arc::new(Pool {
                root: root.into(),
                medium,
                state: parking_lot::Mutex::new(state),
            }),
        })
    }

    /// Takes in slots the medium has gained since the pool was opened
    pub fn grown(&self) {
        let slots = self.inner.medium.slots();
        self.inner.state.lock().track(slots);
    }

    /// The names of the pool's files, sorted
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.state.lock().names.keys().cloned().collect();
        names.sort();
        names
    }

    /// Slots that hold no file and no open handle
    pub fn free_slots(&self) -> usize {
        self.inner.state.lock().free.len()
    }
}

fn read_full(medium: &dyn SlotMedium, slot: usize, buf: &mut [u8], at: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = medium.read_at(slot, &mut buf[done..], at + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

/// Clears the slot's magic, so no header checks, and flushes
fn clear_header(medium: &dyn SlotMedium, slot: usize) -> io::Result<()> {
    if medium.len(slot)? >= MAGIC.len() as u64 {
        medium.write_at(slot, &[0; 4], 0)?;
        medium.flush(slot)?;
    }
    Ok(())
}

impl Pool {
    /// The name `path` has in the pool: its components under the root,
    /// joined by `/`; the root is the empty name
    fn name(&self, path: &Path) -> io::Result<String> {
        let rest = path.strip_prefix(&self.root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not under {}", path.display(), self.root.display()),
            )
        })?;
        let mut parts: Vec<&str> = Vec::new();
        for part in rest.components() {
            match part {
                Component::Normal(p) => parts.push(p.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "a name that is not UTF-8")
                })?),
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop();
                }
                _ => {}
            }
        }
        let name = parts.join("/");
        if name.len() > MAX_NAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidFilename,
                format!("{name}: longer than a slot header holds"),
            ));
        }
        Ok(name)
    }

    fn header(&self, state: &mut State, slot: usize, name: &str) -> io::Result<()> {
        let generation = state.next_generation;
        state.next_generation += 1;
        self.medium
            .write_at(slot, &header_bytes(name, generation), 0)
    }

    /// Gives up a slot whose file is gone: free now, or once its last
    /// handle closes
    fn release(&self, state: &mut State, slot: usize) {
        match state.open[slot] {
            0 => {
                state.free.insert(slot);
            }
            _ => state.draining[slot] = true,
        }
    }

    fn closed(&self, slot: usize) {
        let mut state = self.state.lock();
        state.open[slot] -= 1;
        if state.open[slot] == 0 && state.draining[slot] {
            state.draining[slot] = false;
            state.free.insert(slot);
        }
    }
}

/// A file of the pool, open
struct SlotFile {
    pool: Arc<Pool>,
    slot: usize,
}

impl Drop for SlotFile {
    fn drop(&mut self) {
        self.pool.closed(self.slot);
    }
}

impl BackendFile for SlotFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.pool.medium.read_at(self.slot, buf, HEADER + offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.pool.medium.write_at(self.slot, buf, HEADER + offset)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.pool.medium.len(self.slot)?.saturating_sub(HEADER))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.pool.medium.set_len(self.slot, HEADER + len)
    }

    fn sync(&self) -> io::Result<()> {
        self.pool.medium.flush(self.slot)
    }
}

impl Backend for SlotFs {
    fn open(&self, path: &Path, how: &OpenOptions) -> io::Result<Arc<dyn BackendFile>> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let mut state = pool.state.lock();
        let slot = match state.names.get(&name) {
            Some(_) if how.create_new => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{}: exists", path.display()),
                ));
            }
            Some(&slot) => {
                if how.truncate && (how.write || how.append) {
                    pool.medium.set_len(slot, HEADER)?;
                }
                slot
            }
            None if how.create || how.create_new => {
                if state.dirs.contains(&name) {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        format!("{}: a directory", path.display()),
                    ));
                }
                let Some(&slot) = state.free.first() else {
                    return Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        CapacityExhausted {
                            slots: state.open.len(),
                        },
                    ));
                };
                // The slot's old bytes go before the header names the new
                // file, and both are durable before the file is handed out:
                // a crash never shows the new name over old bytes
                pool.medium.set_len(slot, HEADER)?;
                pool.header(&mut state, slot, &name)?;
                pool.medium.flush(slot)?;
                state.free.remove(&slot);
                state.names.insert(name, slot);
                slot
            }
            None => return Err(super::not_found(path)),
        };
        state.open[slot] += 1;
        Ok(Arc::new(SlotFile {
            pool: Arc::clone(pool),
            slot,
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let pool = &self.inner;
        let (from, to) = (pool.name(from)?, pool.name(to)?);
        let mut state = pool.state.lock();
        if from == to {
            return Ok(());
        }
        if state.names.contains_key(&from) {
            let moves = vec![(from, to)];
            return rename_files(pool, &mut state, moves);
        }
        if !state.has_under(&from) && !state.dirs.contains(&from) {
            return Err(super::not_found(&pool.root.join(&from)));
        }
        if state.has_under(&to) {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                format!("{to}: not empty"),
            ));
        }
        // A directory: each file under it moves on its own
        let moves: Vec<(String, String)> = state
            .names
            .keys()
            .filter(|name| is_under(name, &from))
            .map(|name| (name.clone(), format!("{to}{}", &name[from.len()..])))
            .collect();
        let dirs: Vec<String> = state
            .dirs
            .iter()
            .filter(|d| **d == from || is_under(d, &from))
            .cloned()
            .collect();
        for dir in dirs {
            state.dirs.remove(&dir);
            state.dirs.insert(format!("{to}{}", &dir[from.len()..]));
        }
        rename_files(pool, &mut state, moves)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let mut state = pool.state.lock();
        let slot = *state
            .names
            .get(&name)
            .ok_or_else(|| super::not_found(path))?;
        clear_header(&*pool.medium, slot)?;
        state.names.remove(&name);
        pool.release(&mut state, slot);
        Ok(())
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let mut state = pool.state.lock();
        if state.names.contains_key(&name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{}: a file", path.display()),
            ));
        }
        let mut at = name.as_str();
        while !at.is_empty() {
            state.dirs.insert(at.to_owned());
            at = at.rfind('/').map_or("", |i| &at[..i]);
        }
        Ok(())
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let mut state = pool.state.lock();
        if state.has_under(&name) {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                format!("{}: not empty", path.display()),
            ));
        }
        match state.dirs.remove(&name) {
            true => Ok(()),
            false => Err(super::not_found(path)),
        }
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let mut state = pool.state.lock();
        if !state.has_under(&name) && !state.dirs.contains(&name) {
            return Err(super::not_found(path));
        }
        let files: Vec<(String, usize)> = state
            .names
            .iter()
            .filter(|(n, _)| is_under(n, &name))
            .map(|(n, s)| (n.clone(), *s))
            .collect();
        for (file, slot) in files {
            clear_header(&*pool.medium, slot)?;
            state.names.remove(&file);
            pool.release(&mut state, slot);
        }
        state.dirs.retain(|d| *d != name && !is_under(d, &name));
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<(OsString, bool)>> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let state = pool.state.lock();
        if state.names.contains_key(&name) {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{}: a file", path.display()),
            ));
        }
        if !name.is_empty() && !state.dirs.contains(&name) && !state.has_under(&name) {
            return Err(super::not_found(path));
        }
        let skip = if name.is_empty() { 0 } else { name.len() + 1 };
        let mut entries: Vec<(OsString, bool)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut add = |full: &String, is_file: bool| {
            if !is_under(full, &name) {
                return;
            }
            let rest = &full[skip..];
            let (child, deeper) = match rest.find('/') {
                Some(i) => (&rest[..i], true),
                None => (rest, false),
            };
            if seen.insert(child.to_owned()) {
                entries.push((OsString::from(child), deeper || !is_file));
            }
        };
        for file in state.names.keys() {
            add(file, true);
        }
        for dir in &state.dirs {
            add(dir, false);
        }
        Ok(entries)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        let pool = &self.inner;
        let name = pool.name(path)?;
        let state = pool.state.lock();
        if let Some(&slot) = state.names.get(&name) {
            drop(state);
            let len = pool.medium.len(slot)?.saturating_sub(HEADER);
            return Ok(Metadata::new(len, false));
        }
        if name.is_empty() || state.dirs.contains(&name) || state.has_under(&name) {
            return Ok(Metadata::new(0, true));
        }
        Err(super::not_found(path))
    }
}

/// Moves each file to its new name: the new header, durable, before the
/// replaced file's header is cleared
fn rename_files(pool: &Pool, state: &mut State, moves: Vec<(String, String)>) -> io::Result<()> {
    for (from, to) in moves {
        let slot = state.names[&from];
        pool.header(state, slot, &to)?;
        pool.medium.flush(slot)?;
        state.names.remove(&from);
        if let Some(replaced) = state.names.insert(to, slot) {
            clear_header(&*pool.medium, replaced)?;
            pool.release(state, replaced);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::memory::{CrashMode, MemorySlots};
    use super::*;

    fn opts() -> OpenOptions {
        let mut how = OpenOptions::new();
        how.read(true).write(true).create(true);
        how
    }

    fn pool(medium: &Arc<MemorySlots>) -> SlotFs {
        SlotFs::open("/db", Arc::clone(medium) as Arc<dyn SlotMedium>).unwrap()
    }

    fn write(fs: &SlotFs, name: &str, bytes: &[u8]) {
        let file = fs.open(&Path::new("/db").join(name), &opts()).unwrap();
        file.set_len(0).unwrap();
        file.write_at(bytes, 0).unwrap();
        file.sync().unwrap();
    }

    fn read(fs: &SlotFs, name: &str) -> Option<Vec<u8>> {
        let mut how = OpenOptions::new();
        how.read(true);
        let file = fs.open(&Path::new("/db").join(name), &how).ok()?;
        let mut out = vec![0; file.len().unwrap() as usize];
        file.read_at(&mut out, 0).unwrap();
        Some(out)
    }

    fn reopen(medium: &MemorySlots) -> (Arc<MemorySlots>, SlotFs) {
        let medium = Arc::new(MemorySlots::from_image(medium.image()));
        let fs = pool(&medium);
        (medium, fs)
    }

    #[test]
    fn files_and_their_names_outlast_a_reopen() {
        let medium = Arc::new(MemorySlots::new(8));
        let fs = pool(&medium);
        fs.create_dir_all(Path::new("/db/t")).unwrap();
        write(&fs, "t/a.vol", b"alpha");
        write(&fs, "wal.log", b"log");
        let (_, fs) = reopen(&medium);
        assert_eq!(fs.names(), ["t/a.vol", "wal.log"]);
        assert_eq!(read(&fs, "t/a.vol").unwrap(), b"alpha");
        assert_eq!(
            fs.read_dir(Path::new("/db")).unwrap().len(),
            2,
            "the directory and the log"
        );
        assert!(fs.metadata(Path::new("/db/t")).unwrap().is_dir());
    }

    #[test]
    fn a_rename_replaces_the_target_and_a_crash_inside_it_leaves_one_whole_file() {
        // Each step of the rename, crashed at in turn: the target holds
        // the old bytes or the new, never neither
        for crash_at in 1..=4 {
            let medium = Arc::new(MemorySlots::new(4));
            let fs = pool(&medium);
            write(&fs, "m.bin", b"old");
            write(&fs, "m.tmp", b"new");
            medium.crash_after(crash_at, CrashMode::Lose);
            let renamed = fs.rename(Path::new("/db/m.tmp"), Path::new("/db/m.bin"));
            let (_, fs) = reopen(&medium);
            let got = read(&fs, "m.bin").unwrap();
            match renamed {
                Ok(()) => assert_eq!(got, b"new", "crash at {crash_at}"),
                Err(_) => assert!(got == b"old" || got == b"new", "crash at {crash_at}"),
            }
            assert_eq!(
                fs.names().iter().filter(|n| *n == "m.bin").count(),
                1,
                "crash at {crash_at}"
            );
        }
    }

    #[test]
    fn a_torn_header_leaves_the_slots_old_file() {
        let medium = Arc::new(MemorySlots::new(4));
        let fs = pool(&medium);
        write(&fs, "m.bin", b"old");
        write(&fs, "m.tmp", b"new");
        // The first write of the rename is the moved file's header
        medium.crash_after(1, CrashMode::Torn);
        assert!(fs
            .rename(Path::new("/db/m.tmp"), Path::new("/db/m.bin"))
            .is_err());
        let (medium, fs) = reopen(&medium);
        assert_eq!(read(&fs, "m.bin").unwrap(), b"old");
        assert!(read(&fs, "m.tmp").is_none(), "the torn slot is cleared");
        assert_eq!(fs.free_slots(), 3);
        drop(medium);
    }

    #[test]
    fn of_two_slots_naming_one_file_the_larger_generation_wins() {
        let medium = Arc::new(MemorySlots::new(4));
        let fs = pool(&medium);
        write(&fs, "m.bin", b"old");
        write(&fs, "m.tmp", b"new");
        // The new header is durable, the old one not yet cleared
        medium.crash_after(3, CrashMode::Lose);
        let _ = fs.rename(Path::new("/db/m.tmp"), Path::new("/db/m.bin"));
        let raw = MemorySlots::from_image(medium.image());
        let named = (0..4)
            .filter(|&s| {
                let mut buf = vec![0u8; HEADER as usize];
                let n = raw.read_at(s, &mut buf, 0).unwrap();
                parse_header(&buf[..n]).is_some_and(|(n, _)| n == "m.bin")
            })
            .count();
        assert_eq!(named, 2, "both slots name the file");
        let (_, fs) = reopen(&medium);
        assert_eq!(read(&fs, "m.bin").unwrap(), b"new");
        assert_eq!(fs.names(), ["m.bin"]);
        assert_eq!(fs.free_slots(), 3, "the losing slot is free");
    }

    #[test]
    fn a_removed_file_open_elsewhere_reads_on_and_frees_its_slot_at_the_close() {
        let medium = Arc::new(MemorySlots::new(2));
        let fs = pool(&medium);
        write(&fs, "a.vol", b"first");
        let mut how = OpenOptions::new();
        how.read(true);
        let reader = fs.open(Path::new("/db/a.vol"), &how).unwrap();
        fs.remove_file(Path::new("/db/a.vol")).unwrap();
        write(&fs, "b.vol", b"second");
        assert_eq!(fs.free_slots(), 0, "the open file keeps its slot");
        assert!(is_capacity_exhausted(
            &fs.open(Path::new("/db/c.vol"), &opts()).err().unwrap()
        ));
        let mut buf = [0u8; 5];
        reader.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"first");
        drop(reader);
        assert_eq!(fs.free_slots(), 1);
        write(&fs, "c.vol", b"third");
        let (_, fs) = reopen(&medium);
        assert_eq!(fs.names(), ["b.vol", "c.vol"]);
    }

    #[test]
    fn a_full_pool_refuses_a_create_and_keeps_its_files() {
        let medium = Arc::new(MemorySlots::new(2));
        let fs = pool(&medium);
        write(&fs, "a", b"1");
        write(&fs, "b", b"2");
        let err = fs.open(Path::new("/db/c"), &opts()).err().unwrap();
        assert!(is_capacity_exhausted(&err), "{err}");
        assert_eq!(read(&fs, "a").unwrap(), b"1");
        medium.add_slots(1);
        fs.grown();
        write(&fs, "c", b"3");
        let (_, fs) = reopen(&medium);
        assert_eq!(fs.names(), ["a", "b", "c"]);
    }

    #[test]
    fn a_directory_moves_with_its_files() {
        let medium = Arc::new(MemorySlots::new(4));
        let fs = pool(&medium);
        fs.create_dir_all(Path::new("/db/volumes/old")).unwrap();
        write(&fs, "volumes/old/a.vol", b"a");
        write(&fs, "volumes/old/b.vol", b"b");
        fs.rename(Path::new("/db/volumes/old"), Path::new("/db/volumes/new"))
            .unwrap();
        assert!(fs.metadata(Path::new("/db/volumes/old")).is_err());
        let (_, fs) = reopen(&medium);
        assert_eq!(fs.names(), ["volumes/new/a.vol", "volumes/new/b.vol"]);
    }

    #[test]
    fn a_new_file_never_shows_the_old_bytes_of_its_slot() {
        let medium = Arc::new(MemorySlots::new(1));
        let fs = pool(&medium);
        write(&fs, "a", b"secret bytes");
        fs.remove_file(Path::new("/db/a")).unwrap();
        // The create's length, header and flush land; the file's own
        // write is the crash
        medium.crash_after(6, CrashMode::Lose);
        let file = fs.open(Path::new("/db/b"), &opts()).unwrap();
        let _ = file.write_at(b"x", 0);
        let (_, fs) = reopen(&medium);
        assert_eq!(read(&fs, "b").unwrap_or_default(), b"");
    }
}
