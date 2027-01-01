//! Compile-time release sandbox image pin validation.
//!
//! Ordinary development builds leave `AWAKEN_RELEASE_SANDBOX_IMAGE` unset so
//! developers can pass local images via `--container-image` / `AWAKEN_CONTAINER_IMAGE`.
//! Official release builds set `AWAKEN_REQUIRE_RELEASE_SANDBOX_IMAGE=1` alongside
//! `AWAKEN_RELEASE_SANDBOX_IMAGE=<remote-registry>/<repo>@sha256:<64-hex>` so a
//! release binary can never ship with a local, unqualified, or mutable image reference.

#[expect(
    clippy::disallowed_methods,
    reason = "build script reads compile-time release image environment variables"
)]
fn main() {
    println!("cargo:rerun-if-env-changed=AWAKEN_RELEASE_SANDBOX_IMAGE");
    println!("cargo:rerun-if-env-changed=AWAKEN_REQUIRE_RELEASE_SANDBOX_IMAGE");

    let require = std::env::var("AWAKEN_REQUIRE_RELEASE_SANDBOX_IMAGE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    let raw = std::env::var("AWAKEN_RELEASE_SANDBOX_IMAGE").ok();
    let trimmed = raw.as_deref().map(str::trim).filter(|s| !s.is_empty());

    match (require, trimmed) {
        (true, None) => {
            panic!(
                "AWAKEN_REQUIRE_RELEASE_SANDBOX_IMAGE=1 requires AWAKEN_RELEASE_SANDBOX_IMAGE \
                 set to a remote digest-pinned cloud image (e.g. ghcr.io/awakenworks/awaken-sandbox@sha256:<64-hex>)"
            );
        }
        (_, Some(image)) => {
            if let Err(err) = validate_release_image(image) {
                panic!("invalid AWAKEN_RELEASE_SANDBOX_IMAGE={image:?}: {err}");
            }
        }
        (false, None) => {}
    }
}

fn validate_release_image(image: &str) -> Result<(), String> {
    if image.chars().any(char::is_whitespace) {
        return Err("image reference must not contain whitespace".into());
    }
    let Some((name_part, digest_hex)) = image.split_once("@sha256:") else {
        return Err("must be pinned with an immutable @sha256:<64-hex> digest".into());
    };
    if digest_hex.len() != 64
        || !digest_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("@sha256 digest must be exactly 64 lowercase hexadecimal characters".into());
    }
    let Some((registry, repo)) = name_part.split_once('/') else {
        return Err("must include an explicit remote registry host (unqualified local image names are forbidden)".into());
    };
    if repo.is_empty() || repo.contains(':') {
        return Err(
            "repository path must be non-empty and must not carry a mutable tag alongside @sha256"
                .into(),
        );
    }
    let host = registry
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty()
        || !host.contains('.')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".invalid")
        || host == "127.0.0.1"
        || host == "0.0.0.0"
        || host.starts_with('[')
    {
        return Err(format!(
            "registry host {registry:?} must be a remote cloud registry (localhost/local/IP hosts are forbidden in releases)"
        ));
    }
    Ok(())
}
