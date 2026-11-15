//! Shared path-component validation.

use std::path::{Component, Path, PathBuf};

/// Whether `value` is safe to use as one filename component.
///
/// This rejects empty strings, `.`/`..`, separators, and NUL bytes, so joining
/// the value to a directory cannot escape it.
pub(crate) fn is_safe_component(value: &str) -> bool {
    if value.is_empty() || value == "." || value == ".." {
        return false;
    }
    if value.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(value).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// A short base directory for Unix sockets.
///
/// `sockaddr_un::sun_path` is small (104 bytes on macOS/BSD, 108 on Linux),
/// and `std::env::temp_dir()` is often `/var/folders/...` on macOS. Prefer
/// `/tmp` so generated socket paths stay well under the limit.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn short_temp_root() -> PathBuf {
    #[cfg(unix)]
    {
        let tmp = PathBuf::from("/tmp");
        if tmp.is_dir() {
            return tmp;
        }
    }
    std::env::temp_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_file_names() {
        for value in ["zerostack", "zs-1", "run-abc_123.4", "with space"] {
            assert!(is_safe_component(value), "{value:?}");
        }
    }

    #[test]
    fn short_temp_root_is_an_existing_directory() {
        let root = short_temp_root();
        assert!(root.is_dir(), "{}", root.display());
        #[cfg(unix)]
        if Path::new("/tmp").is_dir() {
            assert_eq!(root, PathBuf::from("/tmp"));
        }
    }

    #[test]
    fn rejects_escaping_components() {
        for value in [
            "",
            ".",
            "..",
            "../escape",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "a\0b",
        ] {
            assert!(!is_safe_component(value), "{value:?}");
        }
    }
}
