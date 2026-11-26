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

//! The file system the storage layer reads and writes through.
//!
//! Its calls have the shape of `std::fs`. A path under a root a
//! [`Backend`] is mounted at goes to that backend; any other path goes to
//! the operating system's file system (`native`). A browser build mounts
//! the database directory on its origin private file system, and a test
//! mounts a backend that holds files in memory and fails where told to.
//!
//! Every storage module opens, reads, renames and removes files through
//! here and never through `std::fs`, so a mounted database is entirely in
//! its backend.

#[cfg(any(test, feature = "test-failpoints"))]
pub mod memory;
mod native;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub mod opfs;
pub mod slots;

use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// Files and directories under one root: the operations the storage layer
/// needs, each on a path under the root it is mounted at
pub trait Backend: Send + Sync {
    /// The file at `path`, opened as `how` asks
    fn open(&self, path: &Path, how: &OpenOptions) -> io::Result<Arc<dyn BackendFile>>;
    /// Moves `from` to `to`, replacing a file at `to`; the move is whole
    /// or not at all
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// Creates the directory and every missing one above it
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Removes the directory, which must be empty
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Removes the directory and everything under it
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// The entries directly under the directory: each name and whether it
    /// is a directory
    fn read_dir(&self, path: &Path) -> io::Result<Vec<(OsString, bool)>>;
    fn metadata(&self, path: &Path) -> io::Result<Metadata>;
}

/// One open file of a [`Backend`]. Reads and writes are by position; the
/// cursor of a [`File`] lives in the `File`
#[allow(clippy::len_without_is_empty)] // a length read can fail; emptiness is len() == 0
pub trait BackendFile: Send + Sync {
    /// Reads at `offset` into `buf`; fewer bytes than asked only at the end
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    /// Writes all of `buf` at `offset`, growing the file as needed
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Makes every write so far durable
    fn sync(&self) -> io::Result<()>;
}

/// The mounted backends by root, most recently mounted first
static MOUNTS: parking_lot::RwLock<Vec<(PathBuf, Arc<dyn Backend>)>> =
    parking_lot::RwLock::new(Vec::new());
/// How many backends are mounted: a path is looked up only when one is
static MOUNTED: AtomicUsize = AtomicUsize::new(0);

/// Sends every path under `root` to `backend` until [`unmount`]; a root
/// mounted again replaces its backend
pub fn mount(root: impl Into<PathBuf>, backend: Arc<dyn Backend>) {
    let root = root.into();
    let mut mounts = MOUNTS.write();
    mounts.retain(|(r, _)| *r != root);
    mounts.insert(0, (root, backend));
    MOUNTED.store(mounts.len(), Ordering::Release);
}

/// Sends the paths under `root` back to the operating system's file system
pub fn unmount(root: &Path) {
    let mut mounts = MOUNTS.write();
    mounts.retain(|(r, _)| r != root);
    MOUNTED.store(mounts.len(), Ordering::Release);
}

/// The backend `path` is under, if one is mounted at a root above it
fn backend_of(path: &Path) -> Option<Arc<dyn Backend>> {
    if MOUNTED.load(Ordering::Acquire) == 0 {
        return None;
    }
    MOUNTS
        .read()
        .iter()
        .find(|(root, _)| path.starts_with(root))
        .map(|(_, backend)| Arc::clone(backend))
}

/// Whether `path` is under a mounted backend
pub fn is_mounted(path: &Path) -> bool {
    backend_of(path).is_some()
}

/// The process's id, to keep a temporary name apart from another
/// process's; 0 in a browser, where one worker holds a database alone
pub fn process_id() -> u32 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::process::id()
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

/// The error a backend gives for a path it holds nothing at
pub fn not_found(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{}: no such file or directory", path.display()),
    )
}

// =============================================================================
// Metadata and directory entries
// =============================================================================

/// What the storage layer asks of a file's metadata
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    len: u64,
    dir: bool,
}

impl Metadata {
    pub fn new(len: u64, dir: bool) -> Self {
        Self { len, dir }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_dir(&self) -> bool {
        self.dir
    }

    pub fn is_file(&self) -> bool {
        !self.dir
    }

    pub fn file_type(&self) -> FileType {
        FileType { dir: self.dir }
    }
}

impl From<std::fs::Metadata> for Metadata {
    fn from(m: std::fs::Metadata) -> Self {
        Self {
            len: m.len(),
            dir: m.is_dir(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileType {
    dir: bool,
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        self.dir
    }

    pub fn is_file(&self) -> bool {
        !self.dir
    }
}

/// One entry of a directory listing
#[derive(Clone, Debug)]
pub struct DirEntry {
    path: PathBuf,
    dir: bool,
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn file_name(&self) -> OsString {
        self.path
            .file_name()
            .map(OsString::from)
            .unwrap_or_default()
    }

    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(FileType { dir: self.dir })
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        metadata(&self.path)
    }
}

/// A directory's entries, read when the listing was asked for
pub struct ReadDir(std::vec::IntoIter<io::Result<DirEntry>>);

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

// =============================================================================
// Files
// =============================================================================

/// How to open a file, as `std::fs::OpenOptions` says it
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    pub(crate) read: bool,
    pub(crate) write: bool,
    pub(crate) append: bool,
    pub(crate) truncate: bool,
    pub(crate) create: bool,
    pub(crate) create_new: bool,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read(&mut self, on: bool) -> &mut Self {
        self.read = on;
        self
    }

    pub fn write(&mut self, on: bool) -> &mut Self {
        self.write = on;
        self
    }

    pub fn append(&mut self, on: bool) -> &mut Self {
        self.append = on;
        self
    }

    pub fn truncate(&mut self, on: bool) -> &mut Self {
        self.truncate = on;
        self
    }

    pub fn create(&mut self, on: bool) -> &mut Self {
        self.create = on;
        self
    }

    pub fn create_new(&mut self, on: bool) -> &mut Self {
        self.create_new = on;
        self
    }

    pub fn open(&self, path: impl AsRef<Path>) -> io::Result<File> {
        let path = path.as_ref();
        match backend_of(path) {
            Some(backend) => {
                let file = backend.open(path, self)?;
                let at = match self.append {
                    true => file.len()?,
                    false => 0,
                };
                Ok(File(Inner::Mounted {
                    file,
                    at: AtomicU64::new(at),
                    append: self.append,
                }))
            }
            None => native::open(path, self).map(|file| File(Inner::Native(file))),
        }
    }
}

/// The operating system's file under a [`File`], for the locks and hints
/// only it takes
pub use std::fs::File as NativeFile;

/// An open file, of the operating system or of a mounted backend
pub struct File(Inner);

enum Inner {
    Native(std::fs::File),
    Mounted {
        file: Arc<dyn BackendFile>,
        /// The cursor of `Read`, `Write` and `Seek`
        at: AtomicU64,
        append: bool,
    },
}

impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Inner::Native(file) => file.fmt(f),
            Inner::Mounted { at, .. } => f
                .debug_struct("File")
                .field("mounted_at", &at.load(Ordering::Relaxed))
                .finish(),
        }
    }
}

impl From<std::fs::File> for File {
    fn from(file: std::fs::File) -> Self {
        Self(Inner::Native(file))
    }
}

impl File {
    /// Opens for reading
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        OpenOptions::new().read(true).open(path)
    }

    /// Creates or truncates, for writing
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    }

    /// The operating system's file, for the hints and locks only it takes;
    /// None for a file of a mounted backend
    pub fn as_native(&self) -> Option<&std::fs::File> {
        match &self.0 {
            Inner::Native(file) => Some(file),
            Inner::Mounted { .. } => None,
        }
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        match &self.0 {
            Inner::Native(file) => file.metadata().map(Metadata::from),
            Inner::Mounted { file, .. } => Ok(Metadata::new(file.len()?, false)),
        }
    }

    pub fn set_len(&self, len: u64) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => file.set_len(len),
            Inner::Mounted { file, .. } => file.set_len(len),
        }
    }

    pub fn sync_all(&self) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => file.sync_all(),
            Inner::Mounted { file, .. } => file.sync(),
        }
    }

    pub fn sync_data(&self) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => file.sync_data(),
            Inner::Mounted { file, .. } => file.sync(),
        }
    }

    /// Makes the writes so far durable before any write after the call;
    /// where the platform has a cheaper barrier than a full flush, that
    pub fn sync_ordered(&self) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => native::sync_ordered(file),
            Inner::Mounted { file, .. } => file.sync(),
        }
    }

    /// Reads `buf.len()` bytes at `offset` without moving the cursor
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => native::read_exact_at(file, buf, offset),
            Inner::Mounted { file, .. } => {
                let mut done = 0;
                while done < buf.len() {
                    let n = file.read_at(&mut buf[done..], offset + done as u64)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "file ends inside the read",
                        ));
                    }
                    done += n;
                }
                Ok(())
            }
        }
    }

    /// Asks for `len` bytes at `offset` to be read ahead; a hint, which a
    /// mounted backend and some platforms ignore
    pub fn advise_read(&self, offset: u64, len: usize) {
        if let Inner::Native(file) = &self.0 {
            native::advise_read(file, offset, len);
        }
    }

    fn read_mounted(file: &dyn BackendFile, at: &AtomicU64, buf: &mut [u8]) -> io::Result<usize> {
        let pos = at.load(Ordering::Relaxed);
        let n = file.read_at(buf, pos)?;
        at.store(pos + n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn write_mounted(
        file: &dyn BackendFile,
        at: &AtomicU64,
        append: bool,
        buf: &[u8],
    ) -> io::Result<usize> {
        let pos = match append {
            true => file.len()?,
            false => at.load(Ordering::Relaxed),
        };
        file.write_at(buf, pos)?;
        at.store(pos + buf.len() as u64, Ordering::Relaxed);
        Ok(buf.len())
    }

    fn seek_mounted(file: &dyn BackendFile, at: &AtomicU64, to: SeekFrom) -> io::Result<u64> {
        let base = |from: u64, by: i64| {
            from.checked_add_signed(by)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))
        };
        let pos = match to {
            SeekFrom::Start(pos) => pos,
            SeekFrom::End(by) => base(file.len()?, by)?,
            SeekFrom::Current(by) => base(at.load(Ordering::Relaxed), by)?,
        };
        at.store(pos, Ordering::Relaxed);
        Ok(pos)
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            Inner::Native(file) => (&*file).read(buf),
            Inner::Mounted { file, at, .. } => File::read_mounted(&**file, at, buf),
        }
    }
}

impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.0 {
            Inner::Native(file) => (&*file).write(buf),
            Inner::Mounted { file, at, append } => File::write_mounted(&**file, at, *append, buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &self.0 {
            Inner::Native(file) => (&*file).flush(),
            Inner::Mounted { .. } => Ok(()),
        }
    }
}

impl Seek for &File {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match &self.0 {
            Inner::Native(file) => (&*file).seek(to),
            Inner::Mounted { file, at, .. } => File::seek_mounted(&**file, at, to),
        }
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        (&*self).seek(to)
    }
}

// =============================================================================
// Paths
// =============================================================================

pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    if backend_of(path).is_none() {
        return std::fs::read(path);
    }
    let mut out = Vec::new();
    File::open(path)?.read_to_end(&mut out)?;
    Ok(out)
}

pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let path = path.as_ref();
    if backend_of(path).is_none() {
        return std::fs::write(path, bytes);
    }
    File::create(path)?.write_all(bytes.as_ref())
}

pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    match (backend_of(from), backend_of(to)) {
        (None, None) => std::fs::rename(from, to),
        (Some(backend), Some(_)) => backend.rename(from, to),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rename between a mounted backend and another file system",
        )),
    }
}

/// Copies the file's bytes; returns how many
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if backend_of(from).is_none() && backend_of(to).is_none() {
        return std::fs::copy(from, to);
    }
    let mut source = File::open(from)?;
    let mut target = File::create(to)?;
    io::copy(&mut source, &mut target)
}

pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => backend.remove_file(path),
        None => std::fs::remove_file(path),
    }
}

pub fn create_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => match backend.metadata(path) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{}: exists", path.display()),
            )),
            Err(_) => backend.create_dir_all(path),
        },
        None => std::fs::create_dir(path),
    }
}

pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => backend.create_dir_all(path),
        None => std::fs::create_dir_all(path),
    }
}

pub fn remove_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => backend.remove_dir(path),
        None => std::fs::remove_dir(path),
    }
}

pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => backend.remove_dir_all(path),
        None => std::fs::remove_dir_all(path),
    }
}

pub fn read_dir(path: impl AsRef<Path>) -> io::Result<ReadDir> {
    let path = path.as_ref();
    let entries: Vec<io::Result<DirEntry>> = match backend_of(path) {
        Some(backend) => backend
            .read_dir(path)?
            .into_iter()
            .map(|(name, dir)| {
                Ok(DirEntry {
                    path: path.join(name),
                    dir,
                })
            })
            .collect(),
        None => std::fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok(DirEntry {
                    path: entry.path(),
                    dir: entry.file_type()?.is_dir(),
                })
            })
            .collect(),
    };
    Ok(ReadDir(entries.into_iter()))
}

pub fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(backend) => backend.metadata(path),
        None => std::fs::metadata(path).map(Metadata::from),
    }
}

/// Whether a file or directory is at `path`; an error other than its
/// absence is the error
pub fn try_exists(path: impl AsRef<Path>) -> io::Result<bool> {
    match metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether a file or directory is at `path`; false where that cannot be told
pub fn exists(path: impl AsRef<Path>) -> bool {
    try_exists(path).unwrap_or(false)
}

/// `Path::exists` asked of this file system: a path under a mounted
/// backend is looked up there, where `Path::exists` would ask the
/// operating system
pub trait Present {
    /// Whether a file or directory is at the path
    fn present(&self) -> bool;
}

impl<P: AsRef<Path> + ?Sized> Present for P {
    fn present(&self) -> bool {
        exists(self)
    }
}

/// Whether a directory is at `path`
pub fn is_dir(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|m| m.is_dir())
}

/// Flushes the directory's entries, so a rename or a create in it lasts; a
/// mounted backend's rename lasts once it returns, and some platforms
/// cannot open a directory
pub fn sync_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match backend_of(path) {
        Some(_) => Ok(()),
        None => native::sync_dir(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files in a map, for the facade's own tests
    #[derive(Default)]
    struct Map {
        files: parking_lot::Mutex<std::collections::HashMap<PathBuf, Arc<MapFile>>>,
    }

    #[derive(Default)]
    struct MapFile(parking_lot::Mutex<Vec<u8>>);

    impl BackendFile for MapFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let bytes = self.0.lock();
            let from = (offset as usize).min(bytes.len());
            let n = buf.len().min(bytes.len() - from);
            buf[..n].copy_from_slice(&bytes[from..from + n]);
            Ok(n)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
            let mut bytes = self.0.lock();
            let end = offset as usize + buf.len();
            if bytes.len() < end {
                bytes.resize(end, 0);
            }
            bytes[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }

        fn len(&self) -> io::Result<u64> {
            Ok(self.0.lock().len() as u64)
        }

        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.lock().resize(len as usize, 0);
            Ok(())
        }

        fn sync(&self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Backend for Map {
        fn open(&self, path: &Path, how: &OpenOptions) -> io::Result<Arc<dyn BackendFile>> {
            let mut files = self.files.lock();
            let file = match files.get(path) {
                Some(_) if how.create_new => {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"))
                }
                Some(file) => Arc::clone(file),
                None if how.create || how.create_new => {
                    let file = Arc::new(MapFile::default());
                    files.insert(path.to_path_buf(), Arc::clone(&file));
                    file
                }
                None => return Err(not_found(path)),
            };
            if how.truncate {
                file.set_len(0)?;
            }
            Ok(file)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut files = self.files.lock();
            let file = files.remove(from).ok_or_else(|| not_found(from))?;
            files.insert(to.to_path_buf(), file);
            Ok(())
        }

        fn remove_file(&self, path: &Path) -> io::Result<()> {
            self.files
                .lock()
                .remove(path)
                .map(|_| ())
                .ok_or_else(|| not_found(path))
        }

        fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }

        fn remove_dir(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }

        fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
            self.files.lock().retain(|p, _| !p.starts_with(path));
            Ok(())
        }

        fn read_dir(&self, path: &Path) -> io::Result<Vec<(OsString, bool)>> {
            let mut names: Vec<(OsString, bool)> = Vec::new();
            for p in self.files.lock().keys() {
                if let Ok(rest) = p.strip_prefix(path) {
                    let mut parts = rest.components();
                    if let Some(first) = parts.next() {
                        let entry = (first.as_os_str().to_owned(), parts.next().is_some());
                        if !names.contains(&entry) {
                            names.push(entry);
                        }
                    }
                }
            }
            Ok(names)
        }

        fn metadata(&self, path: &Path) -> io::Result<Metadata> {
            let files = self.files.lock();
            if let Some(file) = files.get(path) {
                return Ok(Metadata::new(file.len()?, false));
            }
            match files.keys().any(|p| p.starts_with(path)) {
                true => Ok(Metadata::new(0, true)),
                false => Err(not_found(path)),
            }
        }
    }

    /// The storage files' code before their test modules: a call into
    /// `std::fs` or `Path::exists` there would bypass a mounted backend
    #[test]
    fn the_storage_layer_reaches_files_only_through_this_module() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("storage");
        let mut dirs = vec![root.clone()];
        let mut found = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path != root.join("fs") {
                        dirs.push(path);
                    }
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                for (at, line) in lines.iter().enumerate() {
                    let code = line.trim_start();
                    if code.starts_with("#[cfg(test)]")
                        && lines
                            .get(at + 1)
                            .is_some_and(|l| l.trim_start().starts_with("mod "))
                    {
                        break;
                    }
                    if code.starts_with("//") {
                        continue;
                    }
                    if code.contains("std::fs") || code.contains(".exists()") {
                        found.push(format!("{}:{}: {}", path.display(), at + 1, code));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "outside crate::storage::fs:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_mounted_root_sends_its_paths_to_the_backend_and_no_others() {
        let root = PathBuf::from("/mounted-for-the-facade-test");
        mount(&root, Arc::new(Map::default()));
        let file = root.join("t").join("a.bin");
        write(&file, b"hello world").unwrap();
        assert!(exists(&file));
        assert_eq!(read(&file).unwrap(), b"hello world");
        assert_eq!(metadata(&file).unwrap().len(), 11);

        let opened = File::open(&file).unwrap();
        let mut five = [0u8; 5];
        opened.read_exact_at(&mut five, 6).unwrap();
        assert_eq!(&five, b"world");
        let mut cursor = &opened;
        cursor.seek(SeekFrom::Start(6)).unwrap();
        let mut rest = String::new();
        cursor.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "world");
        assert!(opened.read_exact_at(&mut five, 8).is_err());

        let mut appending = OpenOptions::new().append(true).open(&file).unwrap();
        appending.write_all(b"!").unwrap();
        assert_eq!(read(&file).unwrap(), b"hello world!");

        let moved = root.join("t").join("b.bin");
        rename(&file, &moved).unwrap();
        assert!(!exists(&file));
        let names: Vec<OsString> = read_dir(root.join("t"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [OsString::from("b.bin")]);
        assert!(is_dir(root.join("t")));
        remove_file(&moved).unwrap();
        assert!(!exists(&moved));

        // A path outside the root is the operating system's
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("o.bin");
        write(&outside, b"x").unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"x");
        assert!(File::open(&outside).unwrap().as_native().is_some());
        assert!(rename(&outside, root.join("o.bin")).is_err());

        unmount(&root);
        assert!(!is_mounted(&root.join("t")));
    }
}
