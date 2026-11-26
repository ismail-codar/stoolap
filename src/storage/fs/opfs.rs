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

//! Slots in a browser's origin private file system.
//!
//! A database is one OPFS directory of files named `slot-0000`,
//! `slot-0001`, ...; each is a slot of a [`SlotFs`](super::slots::SlotFs).
//! Opening takes a synchronous access handle on every slot file, which a
//! dedicated worker alone can do, and after that every read, write and
//! flush is synchronous. Growing the pool is the one other asynchronous
//! step: new slot files and their handles.
//!
//! A synchronous access handle is exclusive: a second tab or worker that
//! opens the same directory fails to take a handle and gets
//! [`DatabaseInUse`], which stands in for the lock a native database takes
//! on its directory.

use std::cell::RefCell;
use std::io;

use js_sys::{Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    DomException, FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemGetDirectoryOptions,
    FileSystemGetFileOptions, FileSystemReadWriteOptions, FileSystemRemoveOptions,
    FileSystemSyncAccessHandle, StorageManager,
};

use super::slots::SlotMedium;

/// The error opening gives when another tab or worker holds the directory
#[derive(Debug)]
pub struct DatabaseInUse(pub String);

impl std::fmt::Display for DatabaseInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "database {} is open in another tab or worker", self.0)
    }
}

impl std::error::Error for DatabaseInUse {}

/// The error a write gives when the origin is out of storage quota
#[derive(Debug)]
pub struct QuotaExceeded;

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the browser's storage quota for this origin is exhausted")
    }
}

impl std::error::Error for QuotaExceeded {}

fn slot_name(slot: usize) -> String {
    format!("slot-{slot:04}")
}

/// A JavaScript error as an I/O error, with the name the DOM gives it
fn js_error(what: &str, error: JsValue) -> io::Error {
    if let Some(dom) = error.dyn_ref::<DomException>() {
        if dom.name() == "QuotaExceededError" {
            return io::Error::new(io::ErrorKind::StorageFull, QuotaExceeded);
        }
        return io::Error::other(format!("{what}: {}: {}", dom.name(), dom.message()));
    }
    io::Error::other(format!("{what}: {error:?}"))
}

/// The worker's storage manager
fn storage() -> io::Result<StorageManager> {
    let navigator = Reflect::get(&js_sys::global(), &JsValue::from_str("navigator"))
        .map_err(|e| js_error("navigator", e))?;
    let storage = Reflect::get(&navigator, &JsValue::from_str("storage"))
        .map_err(|e| js_error("navigator.storage", e))?;
    if storage.is_undefined() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this context has no navigator.storage: the origin private file system needs a secure context",
        ));
    }
    Ok(storage.unchecked_into())
}

async fn wait<T: JsCast>(what: &str, promise: Promise) -> io::Result<T> {
    let value = JsFuture::from(promise)
        .await
        .map_err(|e| js_error(what, e))?;
    Ok(value.unchecked_into())
}

/// The slots of one database directory, each with its synchronous handle
pub struct OpfsSlots {
    name: String,
    dir: FileSystemDirectoryHandle,
    handles: RefCell<Vec<FileSystemSyncAccessHandle>>,
}

// SAFETY: wasm32-unknown-unknown without the atomics feature runs one
// thread, so no handle is ever reached from two; a build with threads
// would need the handles kept on the worker that took them
#[cfg(not(target_feature = "atomics"))]
unsafe impl Send for OpfsSlots {}
// SAFETY: as for Send: one thread, so no two references are ever used at once
#[cfg(not(target_feature = "atomics"))]
unsafe impl Sync for OpfsSlots {}

impl OpfsSlots {
    /// Opens the database directory `name` in the origin private file
    /// system, creating it and at least `min_slots` slot files, and takes a
    /// handle on each; a handle another context holds gives
    /// [`DatabaseInUse`], with every handle taken so far closed
    pub async fn open(name: &str, min_slots: usize) -> io::Result<Self> {
        let global = js_sys::global();
        if !Reflect::has(&global, &JsValue::from_str("FileSystemSyncAccessHandle")).unwrap_or(false)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a database in the origin private file system needs a dedicated worker",
            ));
        }
        let root: FileSystemDirectoryHandle = wait(
            "opening the origin private file system",
            storage()?.get_directory(),
        )
        .await?;
        let options = FileSystemGetDirectoryOptions::new();
        options.set_create(true);
        let dir: FileSystemDirectoryHandle = wait(
            "opening the database directory",
            root.get_directory_handle_with_options(name, &options),
        )
        .await?;
        let slots = Self {
            name: name.to_owned(),
            dir,
            handles: RefCell::new(Vec::new()),
        };
        // The slot files there are, then new ones up to `min_slots`
        loop {
            let at = slots.slots();
            match slots.take(at, at < min_slots).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    slots.close();
                    return Err(e);
                }
            }
        }
        Ok(slots)
    }

    /// Takes the handle on slot file `slot`, creating the file if `create`;
    /// false when the file is absent and not to be created
    async fn take(&self, slot: usize, create: bool) -> io::Result<bool> {
        let options = FileSystemGetFileOptions::new();
        options.set_create(create);
        let file = JsFuture::from(
            self.dir
                .get_file_handle_with_options(&slot_name(slot), &options),
        )
        .await;
        let file: FileSystemFileHandle = match file {
            Ok(file) => file.unchecked_into(),
            Err(e)
                if e.dyn_ref::<DomException>()
                    .is_some_and(|d| d.name() == "NotFoundError") =>
            {
                return Ok(false);
            }
            Err(e) => return Err(js_error("opening a slot file", e)),
        };
        let handle = JsFuture::from(file.create_sync_access_handle()).await;
        let handle: FileSystemSyncAccessHandle = match handle {
            Ok(handle) => handle.unchecked_into(),
            Err(e)
                if e.dyn_ref::<DomException>()
                    .is_some_and(|d| d.name() == "NoModificationAllowedError") =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    DatabaseInUse(self.name.clone()),
                ));
            }
            Err(e) => return Err(js_error("taking a slot file's handle", e)),
        };
        self.handles.borrow_mut().push(handle);
        Ok(true)
    }

    /// Adds `more` slot files; the pool takes them in with
    /// [`SlotFs::grown`](super::slots::SlotFs::grown)
    pub async fn grow(&self, more: usize) -> io::Result<()> {
        for _ in 0..more {
            let at = self.slots();
            self.take(at, true).await?;
        }
        Ok(())
    }

    /// Gives up every handle, so another context can open the directory
    pub fn close(&self) {
        for handle in self.handles.borrow_mut().drain(..) {
            handle.close();
        }
    }

    fn handle(&self, slot: usize) -> io::Result<FileSystemSyncAccessHandle> {
        self.handles
            .borrow()
            .get(slot)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no such slot"))
    }
}

impl Drop for OpfsSlots {
    fn drop(&mut self) {
        self.close();
    }
}

fn at(offset: u64) -> FileSystemReadWriteOptions {
    let options = FileSystemReadWriteOptions::new();
    options.set_at(offset as f64);
    options
}

impl SlotMedium for OpfsSlots {
    fn slots(&self) -> usize {
        self.handles.borrow().len()
    }

    fn read_at(&self, slot: usize, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = self
            .handle(slot)?
            .read_with_u8_array_and_options(buf, &at(offset))
            .map_err(|e| js_error("reading a slot", e))?;
        Ok(n as usize)
    }

    fn write_at(&self, slot: usize, buf: &[u8], offset: u64) -> io::Result<()> {
        let handle = self.handle(slot)?;
        let mut done = 0;
        while done < buf.len() {
            let n = handle
                .write_with_u8_array_and_options(&buf[done..], &at(offset + done as u64))
                .map_err(|e| js_error("writing a slot", e))? as usize;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "a slot took no bytes",
                ));
            }
            done += n;
        }
        Ok(())
    }

    fn len(&self, slot: usize) -> io::Result<u64> {
        let size = self
            .handle(slot)?
            .get_size()
            .map_err(|e| js_error("reading a slot's size", e))?;
        Ok(size as u64)
    }

    fn set_len(&self, slot: usize, len: u64) -> io::Result<()> {
        self.handle(slot)?
            .truncate_with_f64(len as f64)
            .map_err(|e| js_error("setting a slot's size", e))
    }

    fn flush(&self, slot: usize) -> io::Result<()> {
        self.handle(slot)?
            .flush()
            .map_err(|e| js_error("flushing a slot", e))
    }
}

/// Removes the database directory `name` with every slot file in it,
/// which is no error when there is none; a directory another context
/// holds gives [`DatabaseInUse`]
pub async fn remove(name: &str) -> io::Result<()> {
    let root: FileSystemDirectoryHandle = wait(
        "opening the origin private file system",
        storage()?.get_directory(),
    )
    .await?;
    let options = FileSystemRemoveOptions::new();
    options.set_recursive(true);
    match JsFuture::from(root.remove_entry_with_options(name, &options)).await {
        Ok(_) => Ok(()),
        Err(e) => match e.dyn_ref::<DomException>().map(|d| d.name()) {
            Some(n) if n == "NotFoundError" => Ok(()),
            Some(n) if n == "NoModificationAllowedError" || n == "InvalidModificationError" => Err(
                io::Error::new(io::ErrorKind::ResourceBusy, DatabaseInUse(name.to_owned())),
            ),
            _ => Err(js_error("removing the database directory", e)),
        },
    }
}

/// Asks the browser to keep the origin's storage under storage pressure;
/// resolves to whether it will
pub async fn persist() -> io::Result<bool> {
    let promise = storage()?
        .persist()
        .map_err(|e| js_error("navigator.storage.persist", e))?;
    let granted: JsValue = wait("navigator.storage.persist", promise).await?;
    Ok(granted.as_bool().unwrap_or(false))
}
