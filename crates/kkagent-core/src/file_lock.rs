//! Advisory cross-process file lock.
//!
//! Used where two processes (or two handles in one process) mutate the same
//! on-disk document and a lost update would be silent: the transcript
//! database's first-time schema creation, and the per-session `state.json`
//! read-modify-write.
//!
//! The lock is held on a sidecar file (`*.lock` / `*.mlock`) rather than the
//! document itself, because the document is replaced by an atomic rename —
//! locking a file that is about to be replaced would let a second writer lock
//! the *new* inode while the first still holds the old one.

use std::path::Path;

/// Exclusive advisory lock. Released on drop, and by the OS if the process
/// dies, so a crashed writer never wedges a session.
pub(crate) struct AdvisoryFileLock {
    file: std::fs::File,
}

impl AdvisoryFileLock {
    #[cfg(unix)]
    pub(crate) fn acquire(path: &Path) -> anyhow::Result<Self> {
        use std::os::unix::io::AsRawFd;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        let fd = file.as_raw_fd();
        // SAFETY: flock(2) on a valid fd; blocks until the lock is granted.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc != 0 {
            return Err(anyhow::anyhow!("lock {}: {rc}", path.display()));
        }
        Ok(Self { file })
    }

    #[cfg(windows)]
    pub(crate) fn acquire(path: &Path) -> anyhow::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: LockFileEx on a valid file handle; blocks until exclusive.
        let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED =
            unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok == 0 {
            return Err(anyhow::anyhow!("lock {}: failed", path.display()));
        }
        Ok(Self { file })
    }
}

impl Drop for AdvisoryFileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: unlock on the same fd we locked; best-effort.
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
            let handle = self.file.as_raw_handle() as HANDLE;
            let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED =
                unsafe { std::mem::zeroed() };
            // SAFETY: mirrors the LockFileEx range (0..u32::MAX).
            unsafe { UnlockFileEx(handle, 0, u32::MAX, u32::MAX, &mut overlapped) };
        }
    }
}
