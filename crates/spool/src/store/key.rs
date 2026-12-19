use crate::store::StoreError;

/// Maximum allowed byte length of a store key.
pub const MAX_KEY_LEN: usize = 512;

/// Validate a store key.
///
/// Rules:
/// - Non-empty and at most 512 bytes.
/// - No leading or trailing `/`.
/// - Segments separated by `/` must be non-empty, not `.` or `..`,
///   and contain only ASCII `[A-Za-z0-9._-]`.
pub fn validate_key(key: &str) -> Result<(), StoreError> {
    if key.is_empty() {
        return Err(StoreError::InvalidKey("key must not be empty".into()));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(StoreError::InvalidKey(format!(
            "key length {} exceeds maximum {MAX_KEY_LEN}",
            key.len()
        )));
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(StoreError::InvalidKey(
            "key must not start or end with '/'".into(),
        ));
    }

    for seg in key.split('/') {
        if seg.is_empty() {
            return Err(StoreError::InvalidKey(
                "key must not contain empty segments".into(),
            ));
        }
        if seg == "." || seg == ".." {
            return Err(StoreError::InvalidKey(format!(
                "key must not contain '{seg}' segment"
            )));
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(StoreError::InvalidKey(format!(
                "segment '{seg}' contains disallowed characters"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_keys() {
        for k in [
            "a",
            "README.md",
            "batches/b-1/drafts/run_01.md",
            "a.b/c-d/e_f",
            "0123/4567",
        ] {
            assert!(validate_key(k).is_ok(), "expected valid key: {k}");
        }
    }

    #[test]
    fn invalid_keys() {
        let too_long = "a".repeat(MAX_KEY_LEN + 1);
        for k in [
            "", "/", "/a", "a/", "a//b", ".", "..", "a/./b", "a/../b", "a/b c", "a/b:c", "a\\b",
            &too_long,
        ] {
            assert!(validate_key(k).is_err(), "expected invalid key: {k}");
        }
    }
}
