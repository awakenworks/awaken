//! Browser-facing protocol admission resolved from deployment configuration.

use super::Role;

pub(super) fn resolve(
    ai_sdk_origins: Option<Vec<String>>,
    browser_origins: Option<Vec<String>>,
    client_base_url: Option<String>,
    role: Role,
) -> Result<(awaken_coordinator::AiSdkBrowserCors, &'static str), String> {
    let configured =
        ai_sdk_origins.is_some() || browser_origins.is_some() || client_base_url.is_some();
    let cors = awaken_coordinator::AiSdkBrowserCors::try_from_config(
        ai_sdk_origins.unwrap_or_default(),
        browser_origins.unwrap_or_default(),
        client_base_url,
    )?;
    let has_any = !cors.origins().is_empty()
        || !cors.ag_ui_origins().is_empty()
        || cors.client_base_url().is_some();
    if has_any && !matches!(role, Role::AllInOne | Role::Coordinator) {
        return Err(
            "ai_sdk_browser_origins, browser_origins, and client_base_url are valid only for all-in-one or coordinator roles"
                .to_owned(),
        );
    }
    Ok((
        cors,
        if configured {
            "config.toml"
        } else {
            "default closed"
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_origins_are_explicit_and_owned_by_runtime_roles() {
        // Test design — C1 origins/base_url omitted/present, C2 owning/non-owning role, and C3 exact/unsafe
        // origin/url form produce: E1 default-closed empty policy; E2 exact ordered allowlist & base_url retained;
        // E3 non-runtime roles reject ignored authority; E4 the coordinator value object rejects
        // wildcard, path, or cleartext remote origins/urls before listener startup.
        let (closed, source) = resolve(None, None, None, Role::AllInOne).unwrap();
        assert!(closed.origins().is_empty(), "!C1=>E1");
        assert!(closed.ag_ui_origins().is_empty(), "!C1=>E1");
        assert!(closed.client_base_url().is_none(), "!C1=>E1");
        assert_eq!(source, "default closed", "!C1=>E1");

        let configured = Some(vec![
            "https://one.workspace.example".to_owned(),
            "https://two.workspace.example:8443".to_owned(),
        ]);
        for role in [Role::AllInOne, Role::Coordinator] {
            let (open, source) = resolve(configured.clone(), None, None, role).unwrap();
            assert_eq!(
                open.origins(),
                [
                    "https://one.workspace.example",
                    "https://two.workspace.example:8443"
                ],
                "C1+C2+C3=>E2"
            );
            assert!(
                open.ag_ui_origins().is_empty(),
                "legacy ai_sdk_browser_origins must keep AG-UI closed"
            );
            assert_eq!(source, "config.toml", "C1+C2+C3=>E2");

            let (unified, _) = resolve(
                None,
                Some(vec!["https://app.customer.example".to_owned()]),
                Some("https://client.awaken.example".to_owned()),
                role,
            )
            .unwrap();
            assert_eq!(unified.origins(), ["https://app.customer.example"]);
            assert_eq!(unified.ag_ui_origins(), ["https://app.customer.example"]);
            assert_eq!(
                unified.client_base_url(),
                Some("https://client.awaken.example")
            );
        }

        for role in [Role::Control, Role::Worker] {
            let error = resolve(
                Some(vec!["https://workspace.example".to_owned()]),
                None,
                None,
                role,
            )
            .unwrap_err();
            assert!(
                error.contains("only for all-in-one or coordinator"),
                "C1+!C2=>E3"
            );
            let error_browser = resolve(
                None,
                Some(vec!["https://workspace.example".to_owned()]),
                None,
                role,
            )
            .unwrap_err();
            assert!(
                error_browser.contains("only for all-in-one or coordinator"),
                "C1+!C2=>E3 (browser_origins)"
            );
            let error_base = resolve(
                None,
                None,
                Some("https://client.awaken.example".to_owned()),
                role,
            )
            .unwrap_err();
            assert!(
                error_base.contains("only for all-in-one or coordinator"),
                "C1+!C2=>E3 (client_base_url)"
            );
        }

        for invalid in [
            "*",
            "http://workspace.example",
            "https://workspace.example/path",
        ] {
            let error =
                resolve(Some(vec![invalid.to_owned()]), None, None, Role::AllInOne).unwrap_err();
            assert!(
                error.contains("ai_sdk_browser_origins"),
                "C1+C2+!C3=>E4: {error}"
            );
            let error_unified =
                resolve(None, Some(vec![invalid.to_owned()]), None, Role::AllInOne).unwrap_err();
            assert!(
                error_unified.contains("browser_origins"),
                "C1+C2+!C3=>E4 (browser_origins): {error_unified}"
            );
        }

        assert!(
            resolve(
                None,
                None,
                Some("http://client.awaken.example".to_owned()),
                Role::AllInOne,
            )
            .is_err()
        );
    }
}
