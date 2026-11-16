//! Per-session-name locks used to serialize concurrent named runs.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[cfg(not(unix))]
use std::time::Duration;

use crate::error::{Error, Result};

/// A held lock for one session name.
///
/// On Unix this is an advisory `flock` lock, so it also coordinates separate
/// processes. Other platforms use an exclusive lock file and only coordinate
/// processes that use the same lock directory.
pub(crate) struct SessionNameLock {
    #[cfg(unix)]
    file: std::fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl SessionNameLock {
    /// Block until the lock for `name` in `store_dir` is held.
    pub(crate) fn acquire(store_dir: &Path, name: &str) -> Result<Self> {
        let path = lock_path(store_dir, name)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;

            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)?;
            loop {
                let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if result == 0 {
                    return Ok(Self { file });
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::Io(error));
            }
        }
        #[cfg(not(unix))]
        {
            loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(file) => {
                        drop(file);
                        return Ok(Self { path });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(Error::Io(e)),
                }
            }
        }
    }
}

impl Drop for SessionNameLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn lock_path(store_dir: &Path, name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("zerostack-sdk-locks-{}", user_tag()));
    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }

    let mut hasher = DefaultHasher::new();
    absolute(store_dir).hash(&mut hasher);
    name.hash(&mut hasher);
    Ok(dir.join(format!("{:016x}.lock", hasher.finish())))
}

fn user_tag() -> String {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }.to_string()
    }
    #[cfg(not(unix))]
    {
        let user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "default".into());
        let mut hasher = DefaultHasher::new();
        user.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn lock_paths_are_stable_and_distinguish_names_and_stores() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();

        let alpha = lock_path(first_dir.path(), "alpha").unwrap();
        let same = lock_path(first_dir.path(), "alpha").unwrap();
        let beta = lock_path(first_dir.path(), "beta").unwrap();
        let other_store = lock_path(second_dir.path(), "alpha").unwrap();

        assert_eq!(alpha, same);
        assert_ne!(alpha, beta, "different names need different locks");
        assert_ne!(
            alpha, other_store,
            "the same name in another store needs a different lock"
        );
        assert!(
            alpha.starts_with(std::env::temp_dir()),
            "{}",
            alpha.display()
        );
    }

    #[test]
    fn acquiring_the_same_lock_blocks_until_it_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let first = SessionNameLock::acquire(dir.path(), "job").unwrap();

        let (sender, receiver) = mpsc::channel();
        let thread_dir = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let _lock = SessionNameLock::acquire(&thread_dir, "job").unwrap();
            sender.send(()).unwrap();
        });

        assert!(
            receiver.recv_timeout(Duration::from_millis(150)).is_err(),
            "a second acquire must wait for the first lock"
        );

        drop(first);
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the waiter acquires the lock after release");
        handle.join().unwrap();
    }

    #[test]
    fn different_names_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let _alpha = SessionNameLock::acquire(dir.path(), "alpha").unwrap();
        let _beta = SessionNameLock::acquire(dir.path(), "beta").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn lock_files_and_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let _lock = SessionNameLock::acquire(dir.path(), "private").unwrap();
        let path = lock_path(dir.path(), "private").unwrap();

        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "{}", path.display());

        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}
