use serde_json::{Map, Value as JsonValue};
use yaml_serde::Value as YamlValue;

use crate::store::StoreError;

/// Parse and validate YAML frontmatter for `.md` documents, returning a summary
/// map of top-level scalar fields.
///
/// If `key` does not end with `.md` or `bytes` does not start with `---\n`,
/// returns an empty map without error.
pub fn parse_frontmatter(key: &str, bytes: &[u8]) -> Result<Map<String, JsonValue>, StoreError> {
    if !key.ends_with(".md") {
        return Ok(Map::new());
    }
    if !bytes.starts_with(b"---\n") {
        return Ok(Map::new());
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|e| StoreError::Frontmatter(format!("document is not valid UTF-8: {e}")))?;

    let after_open = &text[4..];
    let yaml_block = extract_yaml_block(after_open)
        .ok_or_else(|| StoreError::Frontmatter("unterminated YAML frontmatter".into()))?;

    let parsed: YamlValue = yaml_serde::from_str(yaml_block)
        .map_err(|e| StoreError::Frontmatter(format!("invalid YAML frontmatter: {e}")))?;

    let YamlValue::Mapping(mapping) = parsed else {
        return Err(StoreError::Frontmatter(
            "frontmatter must be a YAML mapping".into(),
        ));
    };

    let mut summary = Map::new();
    for (k, v) in mapping {
        let Some(key_str) = k.as_str() else {
            continue;
        };
        if let Some(scalar) = yaml_scalar_to_json(&v) {
            summary.insert(key_str.to_owned(), scalar);
        }
    }

    Ok(summary)
}

/// Find the YAML block up to the next `\n---` (or immediate `---` at start) line.
fn extract_yaml_block(after_open: &str) -> Option<&str> {
    if is_closing_fence_at_start(after_open) {
        return Some("");
    }

    let mut offset = 0;
    while let Some(pos) = after_open[offset..].find("\n---") {
        let fence_start = offset + pos + 1; // points at "---"
        if is_closing_fence_at_start(&after_open[fence_start..]) {
            return Some(&after_open[..offset + pos]);
        }
        offset = fence_start + 3;
    }
    None
}

fn is_closing_fence_at_start(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("---") else {
        return false;
    };
    rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n")
}

fn yaml_scalar_to_json(v: &YamlValue) -> Option<JsonValue> {
    match v {
        YamlValue::Null => Some(JsonValue::Null),
        YamlValue::Bool(b) => Some(JsonValue::Bool(*b)),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(JsonValue::Number(i.into()))
            } else if let Some(u) = n.as_u64() {
                Some(JsonValue::Number(u.into()))
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f).map(JsonValue::Number)
            } else {
                None
            }
        }
        YamlValue::String(s) => Some(JsonValue::String(s.clone())),
        YamlValue::Sequence(_) | YamlValue::Mapping(_) | YamlValue::Tagged(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_md_is_ignored() {
        let map = parse_frontmatter("foo.txt", b"---\n[bad: yaml").unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn md_without_frontmatter_is_ok() {
        let map = parse_frontmatter("doc.md", b"# Hello\nworld\n").unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn valid_frontmatter_extracts_top_level_scalars() {
        let doc = b"---\ntitle: Hello\ncount: 42\nactive: true\nempty: null\ntags:\n  - a\n  - b\nnested:\n  x: 1\n---\n# Body\n";
        let map = parse_frontmatter("doc.md", doc).unwrap();
        assert_eq!(map.get("title"), Some(&JsonValue::String("Hello".into())));
        assert_eq!(map.get("count"), Some(&JsonValue::from(42)));
        assert_eq!(map.get("active"), Some(&JsonValue::Bool(true)));
        assert_eq!(map.get("empty"), Some(&JsonValue::Null));
        assert!(!map.contains_key("tags"));
        assert!(!map.contains_key("nested"));
    }

    #[test]
    fn bad_frontmatter_rejected() {
        assert!(parse_frontmatter("doc.md", b"---\nunterminated: true\n").is_err());
        assert!(parse_frontmatter("doc.md", b"---\n- list-not-map\n---\n").is_err());
        assert!(parse_frontmatter("doc.md", b"---\n: invalid: [yaml\n---\n").is_err());
        assert!(parse_frontmatter("doc.md", b"---\n---\n").is_err());
    }
}
