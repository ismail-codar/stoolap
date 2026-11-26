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

//! The operating system's file system: what a path no backend is mounted
//! at goes to, with the hints and barriers each platform has

use std::io;
use std::path::Path;

use super::OpenOptions;

pub(super) fn open(path: &Path, how: &OpenOptions) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(how.read)
        .write(how.write)
        .append(how.append)
        .truncate(how.truncate)
        .create(how.create)
        .create_new(how.create_new)
        .open(path)
}

/// Makes the writes so far durable before any write after the call. On
/// macOS a barrier stands in for a full flush where the file system has
/// one; elsewhere the data is flushed
pub(super) fn sync_ordered(file: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: the descriptor belongs to `file`, open for the whole call, and
        // F_BARRIERFSYNC takes no argument and touches no memory of ours
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !barrier_unsupported(error.raw_os_error()) {
            return Err(error);
        }
        file.sync_all()
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_data()
    }
}

/// Whether a failed barrier means the file system has none, so that a
/// full sync stands in: the kernel answers EINVAL or ENOTSUP, and an
/// older kernel hands the request to a file system that does not know
/// it, which answers ENOTTY; any other error is the write's own
#[cfg(any(target_os = "macos", all(test, unix)))]
fn barrier_unsupported(code: Option<i32>) -> bool {
    matches!(
        code,
        Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOTTY)
    )
}

/// Flushes a directory's entries; Windows cannot open a directory as a
/// file and makes a rename durable with the file system's journal
pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        sync_ordered(&std::fs::File::open(path)?)
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

pub(super) fn advise_read(file: &std::fs::File, offset: u64, len: usize) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        let mut advice = libc::radvisory {
            ra_offset: offset as libc::off_t,
            ra_count: len.min(i32::MAX as usize) as libc::c_int,
        };
        // SAFETY: the descriptor is open for the call's duration, held by
        // `file`, and F_RDADVISE reads only the radvisory it is given
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &mut advice) };
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: the descriptor is open for the call's duration, held by
        // `file`; the call takes plain integers
        unsafe {
            libc::posix_fadvise(
                file.as_raw_fd(),
                offset as libc::off_t,
                len as libc::off_t,
                libc::POSIX_FADV_WILLNEED,
            )
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    let _ = (file, offset, len);
}

pub(super) fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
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
    #[cfg(not(any(unix, windows)))]
    {
        // WASI has no stable positional read; every caller reads through a
        // handle it opened itself, so moving its cursor moves no one else's
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn a_file_system_without_a_barrier_gets_a_full_sync_and_an_io_error_stands() {
        assert!(super::barrier_unsupported(Some(libc::EINVAL)));
        assert!(super::barrier_unsupported(Some(libc::ENOTSUP)));
        assert!(super::barrier_unsupported(Some(libc::ENOTTY)));
        assert!(!super::barrier_unsupported(Some(libc::EIO)));
        assert!(!super::barrier_unsupported(None));
    }
}
