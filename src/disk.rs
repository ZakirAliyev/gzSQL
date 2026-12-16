//! The few file operations the pager needs. They sit behind a trait so that
//! tests can replace the real file with one that "loses power" at any moment.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

use crate::error::{Error, Result};

/// Several threads may read at the same time, also while one writes to other
/// places.
pub trait Disk: Send + Sync {
    fn len(&self) -> io::Result<u64>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// The data may stay in the operating system's memory until `sync`.
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Returns once everything written so far would survive a power cut.
    fn sync(&self) -> io::Result<()>;
    /// Cuts off the end of the file.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Whether writing is impossible, so that not even damage can be repaired.
    fn is_read_only(&self) -> bool {
        false
    }

    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Whether this system has files at all. The browser has not.
pub fn check_has_files() -> io::Result<()> {
    if cfg!(any(unix, windows)) {
        Ok(())
    } else {
        Err(io::Error::other("there are no files here"))
    }
}

pub struct FileDisk {
    file: File,
    is_read_only: bool,
}

impl FileDisk {
    /// Opens or creates the file and locks it against other processes.
    pub fn open(path: &Path) -> Result<FileDisk> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        // Whoever can read the file needs no password, so a new one is only
        // for its owner.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        FileDisk::lock(options.open(path)?, false)
    }

    /// Creates the file, and fails if there is one already.
    pub fn create(path: &Path) -> Result<FileDisk> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        FileDisk::lock(options.open(path)?, false)
    }

    /// Opens a file that must exist, and leaves it as it is.
    pub fn open_read_only(path: &Path) -> Result<FileDisk> {
        FileDisk::lock(File::open(path)?, true)
    }

    fn lock(file: File, is_read_only: bool) -> Result<FileDisk> {
        let locked = if is_read_only {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match locked {
            Ok(()) => Ok(FileDisk { file, is_read_only }),
            Err(TryLockError::WouldBlock) => Err(Error::Query(
                "the database is open in another process".into(),
            )),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

impl Disk for FileDisk {
    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_at(&self.file, offset, buf)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        write_at(&self.file, offset, data)
    }

    fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn is_read_only(&self) -> bool {
        self.is_read_only
    }
}

// Reading and writing at a place without moving a shared position is done
// differently by each system.

#[cfg(unix)]
pub fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
pub fn write_at(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(windows)]
pub fn read_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[n..];
        offset += n as u64;
    }
    Ok(())
}

/// In the browser there are no files; the demo brings its own `Disk`.
#[cfg(not(any(unix, windows)))]
pub fn read_at(_: &File, _: u64, _: &mut [u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(unix, windows)))]
pub fn write_at(_: &File, _: u64, _: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
