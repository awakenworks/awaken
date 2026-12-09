// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Pure host-path and local `file:///` URL containment validator
// @formal reason: shared by sandbox and protocol adapters so both enforce one
// @formal reason: fail-closed boundary over `allowed_local_repository_roots`.

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Fail-closed validation error for local `file:///` URLs and host paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalFileUrlError {
    /// No `allowed_roots` were configured; local file access is disabled.
    Disabled,
    /// The URL or path syntax is malformed, relative, contains whitespace or
    /// control characters, or attempts parent-directory traversal (`..`).
    Invalid(String),
    /// The target path does not exist or could not be canonicalized.
    NotFound(String),
    /// The canonicalized target path is outside every absolute root in
    /// `allowed_roots`.
    OutsideAllowedRoots(PathBuf),
}

impl fmt::Display for LocalFileUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("local file access is disabled: allowed roots are empty"),
            Self::Invalid(reason) => f.write_str(reason),
            Self::NotFound(reason) => f.write_str(reason),
            Self::OutsideAllowedRoots(path) => {
                write!(f, "path `{}` is outside allowed roots", path.display())
            }
        }
    }
}

impl std::error::Error for LocalFileUrlError {}

/// Parse one strict local `file:///` URL without host, userinfo, query,
/// fragment, whitespace, control characters, or parent-directory traversal
/// (including percent-encoded `%2e%2e`, `%2f`, `%5c`, or `%00`..`%1f`).
pub fn parse_local_file_url(url: &str) -> Result<PathBuf, LocalFileUrlError> {
    if url
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\0')
    {
        return Err(LocalFileUrlError::Invalid(
            "local file:// URL must not contain whitespace or control characters".into(),
        ));
    }
    let Some(raw_after_scheme) = url.strip_prefix("file://") else {
        return Err(LocalFileUrlError::Invalid(
            "local repository transport must be a valid file:/// URL".into(),
        ));
    };
    if !raw_after_scheme.starts_with('/') {
        return Err(LocalFileUrlError::Invalid(
            "local file:// URL must be an absolute file:/// path without host or userinfo".into(),
        ));
    }
    if raw_after_scheme.contains('?') || raw_after_scheme.contains('#') {
        return Err(LocalFileUrlError::Invalid(
            "local file:// URL must not contain query or fragment".into(),
        ));
    }
    reject_encoded_traversal_or_controls(raw_after_scheme)?;

    let parsed = url::Url::parse(url).map_err(|_| {
        LocalFileUrlError::Invalid("local repository transport must be a valid file:// URL".into())
    })?;
    if parsed.scheme() != "file"
        || parsed.host().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(LocalFileUrlError::Invalid(
            "local file:// URL must be a bare file:/// path without host, userinfo, query, or fragment".into(),
        ));
    }
    let path = parsed.to_file_path().map_err(|()| {
        LocalFileUrlError::Invalid("local file:// URL did not resolve to a local path".into())
    })?;
    validate_clean_absolute_path(&path)?;
    Ok(path)
}

/// Canonicalize `path` and prove it lies within at least one absolute
/// canonicalized root in `allowed_roots`.
pub fn resolve_path_within_allowed_roots(
    path: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, LocalFileUrlError> {
    if allowed_roots.is_empty() {
        return Err(LocalFileUrlError::Disabled);
    }
    validate_clean_absolute_path(path)?;
    let canonical_target = std::fs::canonicalize(path).map_err(|error| {
        LocalFileUrlError::NotFound(format!(
            "local path `{}` does not exist: {error}",
            path.display()
        ))
    })?;
    let admitted = allowed_roots.iter().any(|root| {
        root.is_absolute()
            && std::fs::canonicalize(root)
                .map(|canonical_root| canonical_target.starts_with(&canonical_root))
                .unwrap_or(false)
    });
    if !admitted {
        return Err(LocalFileUrlError::OutsideAllowedRoots(canonical_target));
    }
    Ok(canonical_target)
}

/// Parse one strict local `file:///` URL and prove its canonical path lies
/// within at least one absolute canonicalized root in `allowed_roots`.
pub fn resolve_local_file_url_within_allowed_roots(
    url: &str,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, LocalFileUrlError> {
    if allowed_roots.is_empty() {
        return Err(LocalFileUrlError::Disabled);
    }
    let path = parse_local_file_url(url)?;
    resolve_path_within_allowed_roots(&path, allowed_roots)
}

fn validate_clean_absolute_path(path: &Path) -> Result<(), LocalFileUrlError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LocalFileUrlError::Invalid(
            "local path must be absolute and contain no parent traversal".into(),
        ));
    }
    if path
        .to_string_lossy()
        .chars()
        .any(|ch| ch == '\0' || ch.is_control())
    {
        return Err(LocalFileUrlError::Invalid(
            "local path must not contain control characters".into(),
        ));
    }
    Ok(())
}

/// Inspect raw percent-encoded path segments BEFORE `url::Url::parse` normalizes
/// dot-segments so `%2e%2e`, encoded slashes, and encoded control/NUL bytes fail
/// closed instead of being silently normalized away.
fn reject_encoded_traversal_or_controls(raw_path: &str) -> Result<(), LocalFileUrlError> {
    for segment in raw_path.split('/') {
        let decoded = percent_decode_segment(segment)?;
        if decoded == b".."
            || decoded
                .iter()
                .any(|&b| b == 0 || b == b'/' || b == b'\\' || b.is_ascii_control())
        {
            return Err(LocalFileUrlError::Invalid(
                "local file:// URL contains forbidden traversal or control bytes".into(),
            ));
        }
    }
    Ok(())
}

fn percent_decode_segment(segment: &str) -> Result<Vec<u8>, LocalFileUrlError> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(LocalFileUrlError::Invalid(
                    "local file:// URL contains incomplete percent-encoding".into(),
                ));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                LocalFileUrlError::Invalid("local file:// URL contains invalid hex escape".into())
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                LocalFileUrlError::Invalid("local file:// URL contains invalid hex escape".into())
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_valid_percent_encoded_file_url_and_rejects_escapes_and_controls() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = dir.path().join("my repo.git");
        std::fs::create_dir_all(&target).unwrap();
        let roots = vec![dir.path().to_path_buf()];

        let encoded = format!("file://{}/my%20repo.git", dir.path().display());
        let resolved = resolve_local_file_url_within_allowed_roots(&encoded, &roots).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&target).unwrap());

        assert_eq!(
            resolve_local_file_url_within_allowed_roots(&encoded, &[]),
            Err(LocalFileUrlError::Disabled)
        );
        let outside_url = format!("file://{}", outside.path().display());
        assert!(matches!(
            resolve_local_file_url_within_allowed_roots(&outside_url, &roots),
            Err(LocalFileUrlError::OutsideAllowedRoots(_))
        ));
        for bad in [
            format!("file://{}/sub/%2e%2e/my%20repo.git", dir.path().display()),
            format!("file://{}/../outside", dir.path().display()),
            format!("file://{}/repo%00.git", dir.path().display()),
            format!("file://{}/repo%0a.git", dir.path().display()),
            format!("file://{}/repo\x07.git", dir.path().display()),
            format!("file://localhost{}/my%20repo.git", dir.path().display()),
        ] {
            assert!(
                matches!(
                    resolve_local_file_url_within_allowed_roots(&bad, &roots),
                    Err(LocalFileUrlError::Invalid(_))
                ),
                "expected Invalid for {bad:?}"
            );
        }
        // Relative allowed_roots must never admit a path.
        assert!(matches!(
            resolve_path_within_allowed_roots(&target, &[PathBuf::from(".")]),
            Err(LocalFileUrlError::OutsideAllowedRoots(_))
        ));
    }
}
