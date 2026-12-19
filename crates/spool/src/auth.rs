//! Bearer-token authentication and prefix-based authorization shared by HTTP and MCP.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::Response;
use subtle::ConstantTimeEq;

use crate::config::{Config, ResolvedToken};

/// Authenticated caller identity inserted into request extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub name: String,
    pub read: Vec<String>,
    pub write: Vec<String>,
}

impl Caller {
    /// Returns `true` if the caller has read permission for `key_or_prefix`.
    ///
    /// An empty prefix `""` grants read access to everything. Non-empty
    /// prefixes match on path-segment boundaries (see [`prefix_matches`]).
    #[must_use]
    pub fn can_read(&self, key_or_prefix: &str) -> bool {
        prefix_matches_any(&self.read, key_or_prefix)
    }

    /// Returns `true` if the caller has write permission for `key`.
    ///
    /// An empty prefix `""` grants write access to everything. Non-empty
    /// prefixes match on path-segment boundaries (see [`prefix_matches`]).
    #[must_use]
    pub fn can_write(&self, key: &str) -> bool {
        prefix_matches_any(&self.write, key)
    }
}

/// Normalize a configured authorization prefix by stripping trailing `'/'`
/// characters so `"proj"` and `"proj/"` are treated identically.
#[must_use]
pub fn normalize_prefix(prefix: &str) -> String {
    if prefix.is_empty() {
        String::new()
    } else {
        prefix.trim_end_matches('/').to_owned()
    }
}

/// Returns `true` if `key_or_prefix` falls within the path-segment subtree
/// `prefix`.
///
/// A configured prefix `p` (ignoring trailing `'/'`) matches `k` (ignoring
/// trailing `'/'`) iff:
/// - `p` is empty (`""` matches everything),
/// - `k == p`, or
/// - `k` starts with `p` followed by `'/'`.
#[must_use]
pub fn prefix_matches(prefix: &str, key_or_prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let p = prefix.trim_end_matches('/');
    if p.is_empty() {
        return false;
    }
    let k = key_or_prefix.trim_end_matches('/');
    k == p || (k.starts_with(p) && k.as_bytes().get(p.len()) == Some(&b'/'))
}

fn prefix_matches_any(prefixes: &[String], key_or_prefix: &str) -> bool {
    prefixes.iter().any(|p| prefix_matches(p, key_or_prefix))
}

/// Authenticate a raw bearer token against `tokens` using constant-time comparison.
///
/// Iterates through all configured tokens without short-circuiting.
#[must_use]
pub fn authenticate(tokens: &[ResolvedToken], bearer: &str) -> Option<Caller> {
    let candidate = bearer.as_bytes();
    let mut matched: Option<&ResolvedToken> = None;
    for tok in tokens {
        if bool::from(tok.secret.as_bytes().ct_eq(candidate)) {
            matched = Some(tok);
        }
    }
    matched.map(|tok| Caller {
        name: tok.name.clone(),
        read: tok.read.clone(),
        write: tok.write.clone(),
    })
}

/// Axum middleware that enforces `Authorization: Bearer <token>` and inserts
/// [`Caller`] into request extensions.
///
/// Returns plain `401 Unauthorized` (with no `WWW-Authenticate` header) when
/// credentials are missing or invalid.
pub async fn require_auth(
    State(config): State<Arc<Config>>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let bearer = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    let Some(token) = bearer else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    let Some(caller) = authenticate(&config.tokens, token) else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    req.extensions_mut().insert(caller);
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tokens() -> Vec<ResolvedToken> {
        vec![
            ResolvedToken {
                name: "admin".into(),
                secret: "tok-admin".into(),
                read: vec!["".into()],
                write: vec!["".into()],
            },
            ResolvedToken {
                name: "worker".into(),
                secret: "tok-worker".into(),
                read: vec!["proj/".into()],
                write: vec!["proj/drafts/".into()],
            },
        ]
    }

    #[test]
    fn authenticate_matches_and_rejects() {
        let tokens = sample_tokens();
        let admin = authenticate(&tokens, "tok-admin").unwrap();
        assert_eq!(admin.name, "admin");
        assert!(admin.can_read("anything/at/all.md"));
        assert!(admin.can_write("anything/at/all.md"));

        let worker = authenticate(&tokens, "tok-worker").unwrap();
        assert!(worker.can_read("proj/status.md"));
        assert!(worker.can_read("proj/"));
        assert!(!worker.can_read(""));
        assert!(!worker.can_read("other/status.md"));
        assert!(worker.can_write("proj/drafts/r1.md"));
        assert!(!worker.can_write("proj/status.md"));

        assert!(authenticate(&tokens, "wrong").is_none());
        assert!(authenticate(&tokens, "").is_none());
    }

    #[test]
    fn prefix_matching_enforces_segment_boundaries() {
        // Without trailing slash.
        assert!(prefix_matches("proj", "proj"));
        assert!(prefix_matches("proj", "proj/"));
        assert!(prefix_matches("proj", "proj/a.md"));
        assert!(prefix_matches("proj", "proj/sub/b.md"));
        assert!(!prefix_matches("proj", "proj2"));
        assert!(!prefix_matches("proj", "proj2/"));
        assert!(!prefix_matches("proj", "proj2/a.md"));
        assert!(!prefix_matches("proj", "projects/a.md"));
        assert!(!prefix_matches("proj", ""));

        // With trailing slash — identical semantics.
        assert!(prefix_matches("proj/", "proj"));
        assert!(prefix_matches("proj/", "proj/"));
        assert!(prefix_matches("proj/", "proj/a.md"));
        assert!(!prefix_matches("proj/", "proj2"));
        assert!(!prefix_matches("proj/", "proj2/a.md"));

        // Empty prefix matches everything; leading slash matches nothing.
        assert!(prefix_matches("", ""));
        assert!(prefix_matches("", "any/key.md"));
        assert!(!prefix_matches("/", "any/key.md"));
        assert!(!prefix_matches("/", ""));

        // Normalization strips trailing slashes only.
        assert_eq!(normalize_prefix(""), "");
        assert_eq!(normalize_prefix("proj"), "proj");
        assert_eq!(normalize_prefix("proj/"), "proj");
        assert_eq!(normalize_prefix("proj/drafts///"), "proj/drafts");
    }
}
