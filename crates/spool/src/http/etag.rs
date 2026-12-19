//! RFC 9110 entity-tag list parsing for `If-Match` and `If-None-Match`.

use crate::store::{Etag, IfMatch, Precondition};

/// Parsed representation of a single HTTP entity-tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityTag {
    pub weak: bool,
    pub value: String,
}

/// Parsed `If-Match` / `If-None-Match` header value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityTagHeader {
    Any,
    Tags(Vec<EntityTag>),
}

/// Parse an HTTP `If-Match` or `If-None-Match` header value.
///
/// Splits on commas outside double quotes and validates each tag is either
/// `"..."` (strong) or `W/"..."` (weak).
pub fn parse_entity_tag_header(input: &str) -> Result<EntityTagHeader, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty entity-tag header".into());
    }
    if trimmed == "*" {
        return Ok(EntityTagHeader::Any);
    }

    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;

    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                items.push(trimmed[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated quote in entity-tag header".into());
    }
    items.push(trimmed[start..].trim());

    let mut tags = Vec::new();
    for item in items {
        if item.is_empty() {
            continue;
        }
        tags.push(parse_single_tag(item)?);
    }

    if tags.is_empty() {
        return Err("entity-tag header contains no valid tags".into());
    }
    Ok(EntityTagHeader::Tags(tags))
}

fn parse_single_tag(item: &str) -> Result<EntityTag, String> {
    let (weak, rest) = if let Some(stripped) = item.strip_prefix("W/") {
        (true, stripped)
    } else {
        (false, item)
    };

    if rest.len() < 2 || !rest.starts_with('"') || !rest.ends_with('"') {
        return Err(format!("malformed entity-tag: '{item}'"));
    }

    let inner = &rest[1..rest.len() - 1];
    if inner.contains('"') {
        return Err(format!("unescaped quote inside entity-tag: '{item}'"));
    }

    Ok(EntityTag {
        weak,
        value: inner.to_owned(),
    })
}

impl EntityTagHeader {
    /// Convert an `If-Match` header into a store [`Precondition`] using strong
    /// comparison (weak tags never match).
    #[must_use]
    pub fn into_if_match_precondition(self) -> Precondition {
        match self {
            Self::Any => Precondition::IfMatch(IfMatch::Any),
            Self::Tags(tags) => {
                let strong_etags = tags
                    .into_iter()
                    .filter(|t| !t.weak)
                    .filter_map(|t| Etag::from_hex(&t.value).ok())
                    .collect();
                Precondition::IfMatch(IfMatch::Etags(strong_etags))
            }
        }
    }

    /// Check whether an `If-None-Match` header on `GET`/`HEAD` matches `current`
    /// (weak comparison per RFC 9110 §13.1.2).
    #[must_use]
    pub fn matches_get_if_none_match(&self, current: &Etag) -> bool {
        match self {
            Self::Any => true,
            Self::Tags(tags) => tags
                .iter()
                .any(|t| t.value.eq_ignore_ascii_case(current.as_str())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wildcard_and_lists_with_commas_in_quotes() {
        assert_eq!(parse_entity_tag_header("*").unwrap(), EntityTagHeader::Any);

        let parsed = parse_entity_tag_header(r#""a,b", W/"c,d", "e""#).unwrap();
        assert_eq!(
            parsed,
            EntityTagHeader::Tags(vec![
                EntityTag {
                    weak: false,
                    value: "a,b".into(),
                },
                EntityTag {
                    weak: true,
                    value: "c,d".into(),
                },
                EntityTag {
                    weak: false,
                    value: "e".into(),
                },
            ])
        );
    }

    #[test]
    fn weak_tags_never_match_for_if_match() {
        let etag = Etag::of_bytes(b"hello");
        let header = parse_entity_tag_header(&format!("W/\"{}\"", etag.as_str())).unwrap();
        let precond = header.into_if_match_precondition();
        assert_eq!(precond, Precondition::IfMatch(IfMatch::Etags(vec![])));
    }

    #[test]
    fn rejects_malformed_headers() {
        assert!(parse_entity_tag_header("").is_err());
        assert!(parse_entity_tag_header("unquoted").is_err());
        assert!(parse_entity_tag_header("\"unterminated").is_err());
        assert!(parse_entity_tag_header("W/unquoted").is_err());
    }
}
