//! The value checks the [distribution manifest](crate::distribution) and the
//! [deploy config](crate::deploy_config) share, and [`ContractError`], what reading either
//! fails with.

use std::time::Duration;

/// Why a distribution manifest or a deploy config was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    /// The text isn't JSON (a manifest) or TOML (a config).
    #[error("{file} is not valid {format}: {message}")]
    Syntax {
        /// The file kind (`manifest.json`, `deploy.toml`).
        file: &'static str,
        /// `JSON` or `TOML`.
        format: &'static str,
        /// The parser's message.
        message: String,
    },
    /// Its `schema` is missing, not an integer, or not the one this crate reads.
    #[error("{file}: {message}")]
    Schema {
        /// The file kind.
        file: &'static str,
        /// What is wrong with it.
        message: String,
    },
    /// It is well formed, but a value in it is not allowed.
    #[error("{file}: {message}")]
    Invalid {
        /// The file kind.
        file: &'static str,
        /// What is wrong, and where.
        message: String,
    },
}

/// The `schema` check both readers run first, so a newer file fails on its schema rather
/// than on a field this crate doesn't know. `found` is the integer `schema`, if there is one,
/// and `present` says whether there is a `schema` at all.
pub(crate) fn check_schema(
    file: &'static str,
    found: Option<i64>,
    present: bool,
    reads: u32,
) -> Result<(), ContractError> {
    let message = match found {
        Some(n) if n == i64::from(reads) => return Ok(()),
        Some(n) => format!("`schema = {n}` is not supported (this reader reads schema {reads})"),
        None if present => format!("`schema` is not an integer (this reader reads schema {reads})"),
        None => format!("`schema` is missing (this reader reads schema {reads})"),
    };
    Err(ContractError::Schema { file, message })
}

/// A function slug: 1 to 20 lowercase ASCII letters and digits (a Neon Function's).
pub fn check_slug(slug: &str) -> Result<(), String> {
    if (1..=20).contains(&slug.len())
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        Ok(())
    } else {
        Err(format!(
            "'{slug}' is not a function slug (1 to 20 lowercase letters and digits)"
        ))
    }
}

/// 64 lowercase hex digits.
pub fn is_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A file name with no directory part, safe to join to a directory.
pub fn is_plain_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\'])
}

/// An environment variable name: ASCII letters, digits and `_`, not starting with a digit.
pub fn is_env_name(s: &str) -> bool {
    s.chars().next().is_some_and(|c| !c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `1.2.3`, optionally with a `-pre` or `+build` suffix (a leading `v` is the caller's to
/// strip).
pub fn is_version(v: &str) -> bool {
    let core = v.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<_> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// One half of a GitHub `owner/name`.
pub(crate) fn is_github_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// An `https://` origin with no path, port, query or credentials.
pub fn check_origin(origin: &str) -> Result<(), String> {
    let url = url::Url::parse(origin).map_err(|_| format!("'{origin}' is not a URL"))?;
    if url.scheme() != "https" {
        return Err(format!("'{origin}' is not https"));
    }
    if url.port().is_some() {
        return Err(format!("'{origin}' has a port"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(format!("'{origin}' has a path; give the origin only"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("'{origin}' has credentials"));
    }
    Ok(())
}

/// `30s`, `5m`, `12h`, `7d`, `2w`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("'{s}' is not a duration like 7d, 12h or 5m");
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err(bad()),
    };
    Ok(Duration::from_secs(n * secs))
}

/// The functions (slugs) an env value refers to as `${<SLUG>_FUNCTION_URL}`, the only
/// reference a deploy config's env may hold; an error for any other `${…}`.
pub fn function_refs(value: &str) -> Result<Vec<String>, String> {
    let mut slugs = Vec::new();
    let mut rest = value;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("an unclosed `${{` in '{value}'"))?;
        let name = &after[..end];
        let slug = name
            .strip_suffix("_FUNCTION_URL")
            .filter(|s| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            })
            .ok_or_else(|| {
                format!(
                    "`${{{name}}}`: env values only refer to `${{<SLUG>_FUNCTION_URL}}`, a \
                     deployed function's URL"
                )
            })?;
        slugs.push(slug.to_ascii_lowercase());
        rest = &after[end + 1..];
    }
    Ok(slugs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        assert!(check_slug("unitycatalog").is_ok());
        for bad in ["", "Unity", "uc-server", "abcdefghijklmnopqrstu"] {
            assert!(check_slug(bad).is_err(), "{bad}");
        }
        assert!(is_sha256(&"a".repeat(64)) && !is_sha256(&"A".repeat(64)));
        assert!(is_plain_name("a.zip") && !is_plain_name("../a") && !is_plain_name(".."));
        assert!(is_env_name("DATABASE_URL") && !is_env_name("1X") && !is_env_name("A-B"));
        assert!(is_version("0.0.7") && is_version("1.2.3-rc.1") && !is_version("0.7"));
        assert!(check_origin("https://example.com").is_ok());
        for bad in [
            "http://example.com",
            "https://example.com:8443",
            "https://example.com/x",
            "https://u:p@example.com",
            "nope",
        ] {
            assert!(check_origin(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_duration("7d"), Ok(Duration::from_secs(604_800)));
        assert!(parse_duration("0d").is_err() && parse_duration("7y").is_err());
        assert_eq!(
            function_refs("${AUTHZ_FUNCTION_URL}/x ${UC2_FUNCTION_URL}"),
            Ok(vec!["authz".to_owned(), "uc2".to_owned()])
        );
        assert!(function_refs("${HOME}").is_err() && function_refs("${X").is_err());
    }

    #[test]
    fn schemas() {
        assert!(check_schema("f", Some(1), true, 1).is_ok());
        let err = check_schema("f", Some(2), true, 1).unwrap_err();
        assert!(err.to_string().contains("`schema = 2`"), "{err}");
        let err = check_schema("f", None, true, 1).unwrap_err();
        assert!(err.to_string().contains("not an integer"), "{err}");
        let err = check_schema("f", None, false, 1).unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }
}
