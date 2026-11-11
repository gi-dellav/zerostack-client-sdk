//! Per-session-name locks used to serialize concurrent named runs.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[cfg(not(unix))]
use std::time::Duration;

use crate::{Error, Result};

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
