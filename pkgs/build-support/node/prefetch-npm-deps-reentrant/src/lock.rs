//! `flock(2)`-based advisory locks.
//!
//! `flock` is used instead of an in-process `Mutex` because it is per *open file
//! description*: two `open(2)`s of the same path contend even inside one process, so
//! rayon threads and separately spawned processes are treated uniformly, and the lock is
//! released by the kernel when the descriptor is closed (including on panic or `abort`).
//!
//! Note that build outputs normally live on a local filesystem. On filesystems without
//! `flock` support (some network filesystems) we warn and continue unlocked rather than
//! failing the build.
//!
//! One caveat: [`flock`] does not consider locks held by the *same* process, so taking a
//! lock twice from within one process succeeds instead of blocking. Threads of this
//! process may well want to wait for each other (that is how two rayon workers avoid
//! fetching the same tarball twice), so acquisitions are tracked in [`HELD`] and a claim
//! on a file this process already holds is retried instead, which waits like a peer
//! would.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

pub struct FileLock {
    file: File,
    path: PathBuf,
}

/// How [`FileLock::from_file`] should go about taking the lock.
struct LockMode {
    /// Whether to wait for a peer holding the lock instead of failing with
    /// [`std::io::ErrorKind::WouldBlock`].
    block: bool,
    /// Whether this descriptor is the only reference to the file, i.e. it was just
    /// created by this call.
    fresh: bool,
}

/// Every lock this process currently holds, by device and inode.
///
/// `flock` has no notion of overlapping locks within one process: taking a lock we
/// already hold through another descriptor simply succeeds. That would make a claim
/// silently ineffective (and two rayon threads could fetch the same key), so re-entrant
/// acquisition is detected here.
static HELD: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Whether this process already holds a lock on `file`, as recorded in [`HELD`].
fn self_contended(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = file.metadata() else {
        return false;
    };

    HELD.lock()
        .map(|held| held.contains(&(meta.dev(), meta.ino())))
        .unwrap_or(false)
}

impl FileLock {
    /// Create `path` if necessary and take an exclusive lock on it.
    ///
    /// The file is opened for appending and never truncated, so its existing contents are
    /// left alone: the same path doubles as a claim marker, and a crash mid-fetch can't
    /// destroy it.
    pub fn create(path: &Path) -> anyhow::Result<FileLock> {
        // A file we created ourselves cannot be locked by anybody else yet, and in
        // particular not by this process' own, earlier descriptor for the path.
        let created = match File::options()
            .read(true)
            .append(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
            Err(e) => return Err(e.into()),
        };

        let fresh = created.is_some();
        let file = match created {
            Some(file) => file,
            None => File::options()
                .read(true)
                .append(true)
                .create(true)
                .open(path)?,
        };

        Self::from_file(file, path, LockMode { block: true, fresh })
    }

    /// Take an exclusive lock on an already opened file.
    fn from_file(file: File, path: &Path, mode: LockMode) -> anyhow::Result<FileLock> {
        let LockMode { block, fresh } = mode;

        #[cfg(unix)]
        {
            let mut file = file;
            let mut retries = 0;

            loop {
                let fd = file.as_raw_fd();

                // SAFETY: `fd` is a valid open file descriptor owned by `file`, which
                // outlives the call.
                let res = unsafe {
                    libc::flock(fd, libc::LOCK_EX | if block { 0 } else { libc::LOCK_NB })
                };

                // A lock we already hold through another descriptor is granted again
                // instead of being refused, so it has to be refused here. This is the
                // only place that ever waits: it waits for a claim of our own, i.e. for
                // the competing thread.
                if !fresh && block && retries < 8 && self_contended(&file) {
                    // Whether the kernel notices depends on its per-process bookkeeping
                    // of *all* descriptors for the file, which only converges once an
                    // unruly descriptor is closed. Drop ours and probe again.
                    drop(file);
                    file = File::open(path)?;

                    retries += 1;

                    continue;
                }

                if res == 0 {
                    {
                        use std::os::unix::fs::MetadataExt;

                        if let Ok(meta) = file.metadata()
                            && let Ok(mut held) = HELD.lock()
                        {
                            held.push((meta.dev(), meta.ino()));
                        }
                    }

                    return Ok(FileLock {
                        file,
                        path: path.to_path_buf(),
                    });
                }

                match io::Error::last_os_error() {
                    e if e.kind() == io::ErrorKind::Interrupted => continue,
                    e if !block && e.kind() == io::ErrorKind::WouldBlock => return Err(e.into()),
                    e if e.raw_os_error() == Some(libc::ENOLCK)
                        || e.raw_os_error() == Some(libc::EOPNOTSUPP) =>
                    {
                        log::warn!(
                            "filesystem doesn't support flock() for {}, continuing without locking",
                            path.display()
                        );

                        return Ok(FileLock {
                            file,
                            path: path.to_path_buf(),
                        });
                    }
                    e => {
                        return Err(anyhow::Error::new(e).context(format!(
                            "couldn't lock {}",
                            path.display()
                        )));
                    }
                }
            }
        }

        #[cfg(not(unix))]
        {
            let _ = (block, fresh);
            Ok(FileLock {
                file,
                path: path.to_path_buf(),
            })
        }
    }

    /// Whether `path` still refers to the file this lock was taken on.
    ///
    /// A peer may have renamed the claimed file elsewhere (and renamed a fresh one into
    /// place) while we were blocked in `flock`, so ownership has to be re-established
    /// from the path after the lock has been acquired.
    pub fn still_owns_path(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let (Ok(held), Ok(current)) = (self.file.metadata(), self.path.metadata()) else {
                return false;
            };

            held.dev() == current.dev() && held.ino() == current.ino()
        }

        #[cfg(not(unix))]
        {
            true
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            // Closing the descriptor releases the lock; forget that we held it.
            if let Ok(meta) = self.file.metadata()
                && let Ok(mut held) = HELD.lock()
                && let Some(pos) = held.iter().position(|e| *e == (meta.dev(), meta.ino()))
            {
                held.swap_remove(pos);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, thread};

    /// Whether the lock on `path` is currently free.
    ///
    /// Probing from within the process that may hold the lock is unreliable: the kernel
    /// only consults the descriptors of a file that are "unruly" (having already failed a
    /// wait) when deciding whether new locks conflict with what the process holds, so a
    /// single non-blocking attempt may well be granted. `HELD` is therefore the authority
    /// here.
    fn is_free(path: &Path) -> bool {
        match FileLock::from_file(
            File::open(path).unwrap(),
            path,
            LockMode {
                block: false,
                fresh: false,
            },
        ) {
            Ok(_) => false,
            Err(e) => {
                assert_eq!(
                    e.downcast_ref::<io::Error>().map(io::Error::kind),
                    Some(io::ErrorKind::WouldBlock)
                );
                true
            }
        }
    }

    #[test]
    fn a_held_lock_is_tracked_as_contended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = FileLock::create(&path).unwrap();

        assert!(self_contended(&first.file));

        drop(first);

        assert!(!self_contended(&File::open(&path).unwrap()));
    }

    /// Run the `noop` helper in a separate process and report what it saw.
    fn free_in_peer(path: &Path) -> String {
        let peer = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock::tests::noop", "--test-threads=1"])
            .env("PREFETCH_LOCK_PROBE", path)
            .output()
            .unwrap();

        assert!(peer.status.success());

        String::from_utf8_lossy(&peer.stderr).to_string()
    }

    fn is_free_in_peer(path: &Path) -> bool {
        free_in_peer(path).contains("lock was free")
    }

    #[test]
    fn create_waits_for_a_peer_of_the_same_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claim");
        let held = FileLock::create(&path).unwrap();
        let waiter_path = path.clone();

        let waiter = thread::spawn(move || {
            let _lock = FileLock::create(&waiter_path).unwrap();
            true
        });

        // The waiter must not proceed while the lock is held.
        thread::sleep(std::time::Duration::from_millis(100));
        assert!(!waiter.is_finished());

        drop(held);

        assert!(waiter.join().unwrap());
    }

    #[test]
    fn other_processes_see_the_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claim");
        let _held = FileLock::create(&path).unwrap();

        assert!(!is_free_in_peer(&path), "held claim must be visible to peers");
    }

    /// Helper for `other_processes_see_the_claim`, does nothing on its own.
    #[test]
    fn noop() {
        if let Some(path) = std::env::var_os("PREFETCH_LOCK_PROBE") {
            let free = is_free(Path::new(&path));
            eprintln!("lock was {}", if free { "free" } else { "held" });
        }
    }

    #[test]
    fn still_owns_path_detects_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claim");
        let lock = FileLock::create(&path).unwrap();
        assert!(lock.still_owns_path());

        std::fs::rename(&path, dir.path().join("moved")).unwrap();
        assert!(!lock.still_owns_path());
    }

}
