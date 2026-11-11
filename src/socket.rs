//! Shared Unix-domain-socket setup for status listeners.

#[cfg(unix)]
pub(crate) use unix::{bind_listener, unlink_if_owned};

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    use crate::{Error, Result};

    /// Bind `path` after rejecting anything that is not a stale socket.
    ///
    /// Missing parent directories are created with mode 0700; an existing
    /// parent is left untouched. The socket itself is restricted to the owner.
    pub(crate) fn bind_listener(path: &Path) -> Result<(UnixListener, (u64, u64))> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            builder.mode(0o700);
            builder.create(parent)?;
        }

        // Replace only a stale socket. Never follow symlinks or unlink a
        // regular file, and never steal a socket another listener owns.
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
            Ok(metadata) => {
                if !metadata.file_type().is_socket() {
                    return Err(Error::InvalidArgs(format!(
                        "status socket path {} exists and is not a socket",
                        path.display()
                    )));
                }
                match UnixStream::connect(path) {
                    Ok(_) => {
                        return Err(Error::InvalidArgs(format!(
                            "status socket {} is already in use",
                            path.display()
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        // A crashed listener leaves the inode behind; every
                        // later signal would be dropped with ECONNREFUSED.
                        match std::fs::remove_file(path) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(Error::Io(e)),
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::Io(e)),
                }
            }
        }

        let listener = UnixListener::bind(path)?;
        let (identity, mut perms) = match std::fs::metadata(path) {
            Ok(metadata) => ((metadata.dev(), metadata.ino()), metadata.permissions()),
            Err(e) => {
                let _ = std::fs::remove_file(path);
                return Err(Error::Io(e));
            }
        };
        perms.set_mode(0o600);
        if let Err(e) = std::fs::set_permissions(path, perms) {
            let _ = std::fs::remove_file(path);
            return Err(Error::Io(e));
        }
        Ok((listener, identity))
    }

    /// Unlink `path` only if it is still the socket identified by `identity`.
    pub(crate) fn unlink_if_owned(path: &Path, identity: (u64, u64)) {
        let same_socket = std::fs::symlink_metadata(path)
            .map(|metadata| (metadata.dev(), metadata.ino()) == identity)
            .unwrap_or(false);
        if same_socket {
            let _ = std::fs::remove_file(path);
        }
    }
}
