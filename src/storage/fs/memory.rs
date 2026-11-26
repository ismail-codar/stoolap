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

//! Slots in memory that crash where a test says: the medium a test runs a
//! [`SlotFs`](super::slots::SlotFs) on to see what a crash at each write
//! leaves behind.
//!
//! Each slot has the bytes written to it and the bytes its last flush made
//! durable. Every write, length change and flush counts; the one a test
//! names fails, and so does every call after it, as if the process had
//! died there. [`MemorySlots::image`] is then what the device holds, which
//! a test opens again with [`MemorySlots::from_image`].

use std::io;

use super::slots::SlotMedium;

/// What reaches the device when the medium crashes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashMode {
    /// Every write since a slot's last flush is lost
    Lose,
    /// Every write so far lands, and the write the crash falls on lands
    /// half: the first half of its bytes
    Torn,
}

#[derive(Default)]
struct Slot {
    written: Vec<u8>,
    durable: Vec<u8>,
}

#[derive(Default)]
struct State {
    slots: Vec<Slot>,
    ops: u64,
    crash: Option<(u64, CrashMode)>,
    crashed: bool,
}

/// Slots in memory, see the module documentation
#[derive(Default)]
pub struct MemorySlots {
    state: parking_lot::Mutex<State>,
}

fn crashed() -> io::Error {
    io::Error::other("the medium crashed")
}

impl MemorySlots {
    /// `slots` empty slots
    pub fn new(slots: usize) -> Self {
        let medium = Self::default();
        medium.add_slots(slots);
        medium
    }

    /// Slots holding what `image` holds, durable
    pub fn from_image(image: Vec<Vec<u8>>) -> Self {
        let slots = image
            .into_iter()
            .map(|bytes| Slot {
                written: bytes.clone(),
                durable: bytes,
            })
            .collect();
        Self {
            state: parking_lot::Mutex::new(State {
                slots,
                ..State::default()
            }),
        }
    }

    /// What the device holds: each slot's durable bytes
    pub fn image(&self) -> Vec<Vec<u8>> {
        let state = self.state.lock();
        state.slots.iter().map(|s| s.durable.clone()).collect()
    }

    pub fn add_slots(&self, slots: usize) {
        let mut state = self.state.lock();
        state.slots.extend((0..slots).map(|_| Slot::default()));
    }

    /// Fails the `op`-th write, length change or flush from now (the
    /// first is 1) and every call after it
    pub fn crash_after(&self, op: u64, mode: CrashMode) {
        let mut state = self.state.lock();
        state.crash = Some((state.ops + op, mode));
    }

    /// Writes, length changes and flushes so far
    pub fn ops(&self) -> u64 {
        self.state.lock().ops
    }

    /// Whether the medium has crashed
    pub fn has_crashed(&self) -> bool {
        self.state.lock().crashed
    }

    /// Counts a mutating call; the crash point fails it, after `torn`
    /// lands what a torn crash lands
    fn count(state: &mut State, torn: impl FnOnce(&mut State)) -> io::Result<()> {
        if state.crashed {
            return Err(crashed());
        }
        state.ops += 1;
        match state.crash {
            Some((at, mode)) if at == state.ops => {
                state.crashed = true;
                if mode == CrashMode::Torn {
                    torn(state);
                    for slot in &mut state.slots {
                        slot.durable = slot.written.clone();
                    }
                }
                Err(crashed())
            }
            _ => Ok(()),
        }
    }
}

fn slot_of(state: &mut State, slot: usize) -> io::Result<&mut Slot> {
    state
        .slots
        .get_mut(slot)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no such slot"))
}

fn put(bytes: &mut Vec<u8>, buf: &[u8], offset: u64) {
    let at = offset as usize;
    if bytes.len() < at + buf.len() {
        bytes.resize(at + buf.len(), 0);
    }
    bytes[at..at + buf.len()].copy_from_slice(buf);
}

impl SlotMedium for MemorySlots {
    fn slots(&self) -> usize {
        self.state.lock().slots.len()
    }

    fn read_at(&self, slot: usize, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut state = self.state.lock();
        if state.crashed {
            return Err(crashed());
        }
        let bytes = &slot_of(&mut state, slot)?.written;
        let from = (offset as usize).min(bytes.len());
        let n = buf.len().min(bytes.len() - from);
        buf[..n].copy_from_slice(&bytes[from..from + n]);
        Ok(n)
    }

    fn write_at(&self, slot: usize, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut state = self.state.lock();
        slot_of(&mut state, slot)?;
        Self::count(&mut state, |state| {
            put(
                &mut state.slots[slot].written,
                &buf[..buf.len() / 2],
                offset,
            )
        })?;
        put(&mut state.slots[slot].written, buf, offset);
        Ok(())
    }

    fn len(&self, slot: usize) -> io::Result<u64> {
        let mut state = self.state.lock();
        if state.crashed {
            return Err(crashed());
        }
        Ok(slot_of(&mut state, slot)?.written.len() as u64)
    }

    fn set_len(&self, slot: usize, len: u64) -> io::Result<()> {
        let mut state = self.state.lock();
        slot_of(&mut state, slot)?;
        Self::count(&mut state, |_| {})?;
        state.slots[slot].written.resize(len as usize, 0);
        Ok(())
    }

    fn flush(&self, slot: usize) -> io::Result<()> {
        let mut state = self.state.lock();
        slot_of(&mut state, slot)?;
        Self::count(&mut state, |_| {})?;
        let slot = &mut state.slots[slot];
        slot.durable = slot.written.clone();
        Ok(())
    }
}
