//! Shared path-component validation.

use std::path::{Component, Path};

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
