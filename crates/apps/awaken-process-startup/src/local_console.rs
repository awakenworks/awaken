// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The operator adapter consumes the existing credential and IAM
// @formal reason: route; this is product classification, not a proof claim.
//! Operator recovery adapter over Control's existing IAM authority.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use awaken_outbound_http::{InternalHttpClient, JsonRequest};
use awaken_service_auth_contract::{
    ProjectedFileServiceBearerTokenSource, ServiceBearerTokenSource,
};

use crate::config::{ConfigOverrides, ResolvedDeployment};
use crate::console::ConsoleArgs;

/// Reopen a running self-managed console without starting or restarting it.
pub async fn open(
    args: ConsoleArgs,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    let deployment = ResolvedDeployment::load(
        ConfigOverrides {
            config_path: args.service.config_path,
            data_dir: args.service.data_dir,
            port: args.service.port,
            identity_mode: args.service.identity_mode,
            cloud_models: args.service.cloud_models,
            sandbox_tier: args.service.sandbox,
            sandbox_workdir: args.service.workdir,
            container_image: args.service.container_image,
            ..Default::default()
        },
        clock,
    )?;
    if deployment.identity_mode != awaken_control::ManagementIdentityMode::SelfManaged {
        return Err("`awaken console` recovery requires self-managed identity; open the configured console to sign in".into());
    }
    let address = deployment
        .bind
        .parse::<SocketAddr>()
        .map_err(|_| "invalid console bind")?;
    let target = console_target(address, &args.path)?;
    let path = args
        .token_file
        .unwrap_or_else(|| deployment.data_layout.admin_token_file());
    validate_operator_file(&path)?;
    let token = ProjectedFileServiceBearerTokenSource::new(&path, "local console operator")
        .current_token()?;
    let handoff = request_handoff(&target, &token).await?;
    let entry =
        crate::service::local_console_browser_url(target.as_str(), Some(&handoff.setup_token));
    if !args.service.no_browser && crate::service::open_browser(&entry).is_ok() {
        println!("Opened Awaken. Existing browser sessions remain signed in.");
    } else {
        println!("Open this one-time link (expires in five minutes):\n{entry}");
        println!(
            "Or paste this setup token into your original page:\n{}",
            handoff.setup_token
        );
    }
    Ok(())
}

fn console_target(address: SocketAddr, path: &str) -> Result<url::Url, String> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err("console recovery requires a configured loopback IP and nonzero port".into());
    }
    let origin =
        url::Url::parse(&format!("http://{address}/")).map_err(|_| "invalid console address")?;
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['\\', '#'])
        || path.chars().any(char::is_control)
    {
        return Err("--path must be a local absolute path without a fragment".into());
    }
    let target = origin.join(path).map_err(|_| "invalid console path")?;
    if target.origin() != origin.origin() {
        return Err("console path must retain the configured origin".into());
    }
    Ok(target)
}

fn validate_operator_file(path: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| format!(
        "operator credential {} is unavailable; use --data-dir for this installation or --token-file for its current Org administrator credential", path.display()))?;
    if !metadata.is_file() {
        return Err("operator credential must be a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("operator credential must have owner-only permissions (chmod 600)".into());
        }
    }
    Ok(())
}

async fn request_handoff(
    target: &url::Url,
    token: &str,
) -> Result<awaken_control::LocalSetupHandoff, String> {
    let endpoint = target
        .join("/v1/config/iam/local-browser-handoff")
        .map_err(|_| "invalid console endpoint")?;
    let request = JsonRequest::post(endpoint.as_str())
        .bearer(token)
        .header("Origin", target.origin().ascii_serialization());
    let client = InternalHttpClient::new(Duration::from_secs(10))
        .map_err(|_| "could not create console connection")?;
    let reply = client.send(&request).await.map_err(
        |_| "Awaken is not reachable; check the running service, --config and --port, then retry",
    )?;
    match reply.status() {
        200 => serde_json::from_str(reply.body()).map_err(|_| "Awaken returned an invalid handoff; retry this command".into()),
        401 | 403 => Err("operator authorization was refused; use --token-file with this installation's current Org administrator credential".into()),
        404 => Err("this service does not support local console recovery; check its version and identity mode".into()),
        _ => Err("console authorization was not confirmed; retry this command when the service is available".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_targets_preserve_local_paths_and_reject_other_origins() {
        // DT-CONSOLE C1 loopback/nonzero port, C2 absolute local path with query,
        // C3 hostile authority/fragment/control/backslash. R1 C1+C2+!C3 ->
        // exact original target; all other rows refuse before reading a token.
        let address = "127.0.0.1:9090".parse().unwrap();
        let target = console_target(address, "/w/default/sessions?view=active").unwrap();
        assert_eq!(
            target.as_str(),
            "http://127.0.0.1:9090/w/default/sessions?view=active"
        );
        let entry = crate::service::local_console_browser_url(target.as_str(), Some("inert-setup"));
        let entry = url::Url::parse(&entry).unwrap();
        assert_eq!(entry.path(), target.path());
        assert_eq!(entry.query(), target.query());
        for path in [
            "//evil.invalid/",
            "https://evil.invalid",
            "/\\evil",
            "/#local-setup=other",
            "/\n",
        ] {
            assert!(console_target(address, path).is_err());
        }
        for bind in ["0.0.0.0:8080", "192.0.2.1:8080", "127.0.0.1:0"] {
            assert!(console_target(bind.parse().unwrap(), "/").is_err());
        }
        assert!(console_target("[::1]:8080".parse().unwrap(), "/").is_ok());
    }

    #[test]
    fn recovery_reads_only_an_existing_private_operator_file() {
        // DT-CONSOLE file R5 absent/directory/symlink -> refuse without minting
        // or changing any credential. R6 owner-only regular file -> reuse the
        // original token source; empty file -> refusal; Unix public mode ->
        // refusal before reading the cleartext. This command never bootstraps.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operator");
        assert!(validate_operator_file(&path).is_err());
        assert!(validate_operator_file(dir.path()).is_err());
        std::fs::write(&path, "inert-operator-fixture\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(validate_operator_file(&path).is_err());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(validate_operator_file(&link).is_err());
        }
        validate_operator_file(&path).unwrap();
        let source = ProjectedFileServiceBearerTokenSource::new(&path, "local console operator");
        assert_eq!(
            source.current_token().unwrap().as_ref(),
            "inert-operator-fixture"
        );
        std::fs::write(&path, "\n").unwrap();
        assert!(source.current_token().is_err());
    }

    #[tokio::test]
    async fn recovery_uses_authenticated_internal_http_and_never_follows_redirects() {
        // DT-CONSOLE transport R2 owner request -> original endpoint, bearer and
        // matching Origin. R3 401/403/404/503/redirect/malformed -> coarse error
        // without body/secret; R4 redirect -> zero requests to the other origin.
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::post,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_url = format!("http://{}/", other.local_addr().unwrap());
        let other_task = tokio::spawn(async move {
            axum::serve(
                other,
                Router::new().fallback(move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { "must not reach" }
                }),
            )
            .await
            .unwrap();
        });
        for (status, valid) in [
            (200, true),
            (200, false),
            (401, true),
            (403, true),
            (404, true),
            (503, true),
            (302, true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let target = url::Url::parse(&format!("{origin}/w/default/overview")).unwrap();
            let destination = other_url.clone();
            let app = Router::new().route(
                "/v1/config/iam/local-browser-handoff",
                post(move |headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer inert-operator-fixture");
                    assert_eq!(headers["origin"], origin);
                    if !valid {
                        return (StatusCode::OK, "private-invalid-handoff").into_response();
                    }
                    (StatusCode::from_u16(status).unwrap(), [("location", destination)], axum::Json(serde_json::json!({"setup_token":"inert-successor", "expires_at":"2026-11-06T00:05:00Z"}))).into_response() // awaken-allow(secret): inert HTTP fixture, never issued by IAM
                }),
            );
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let result = request_handoff(&target, "inert-operator-fixture").await;
            if status == 200 && valid {
                assert_eq!(result.unwrap().setup_token, "inert-successor");
            } else {
                let message = result.unwrap_err();
                assert!(!message.contains("inert-"));
            }
            server.abort();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        other_task.abort();
    }
}
