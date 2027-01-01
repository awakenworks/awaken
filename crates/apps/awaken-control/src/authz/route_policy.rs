// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Bounded route-family authorization policy table mapping HTTP routes to required Workspace permissions.
//! Sole bounded route-family policy table shared by the PEP and Hosted export.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

/// A2A v1 discovery is intentionally anonymous: peers need the standard card
/// before they can learn which authenticated runtime interface to call. Keep
/// this exception exact and read-only; every `/v1/a2a` operation still enters
/// the normal management/runtime authorization table.
pub(super) fn is_public_protocol_discovery(method: &Method, path: &str) -> bool {
    method == Method::GET && path == "/.well-known/agent-card.json"
}

pub(super) fn in_family(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// Resolve the concrete IAM target from one centrally classified resource
/// family. Runtime authorization intentionally stops at Workspace.
pub(super) fn target_scope(class: ScopeClass, workspace: &str, _path: &str) -> Option<ScopeRef> {
    match class {
        ScopeClass::Workspace => Some(ScopeRef::Workspace {
            workspace_id: WorkspaceId(workspace.to_string()),
        }),
    }
}

pub(super) const ROUTE_POLICIES: &[RoutePolicyDescriptor] = &[
    RoutePolicyDescriptor::hosted_runtime("/v1/sessions", HOSTED_RUN_POLICY),
    // Fleet readiness is an internal Flow-to-Coordinator read of a
    // deployment-wide projection. It still requires the caller's hosted Run
    // authority, but must not enter the public hosted-runtime route export.
    RoutePolicyDescriptor {
        prefix: "/v1/workers/readiness",
        policy: HOSTED_RUN_POLICY,
        hosted_runtime_route: None,
    },
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/dreams",
        RouteFamilyPolicy::Resource {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime("/v1/a2a", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/message:send", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/message:stream", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/messages", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/openai", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/chat/completions", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/responses", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/ai-sdk", RouteFamilyPolicy::Application),
    RoutePolicyDescriptor::hosted_runtime("/v1/ag-ui", RouteFamilyPolicy::Application),
    RoutePolicyDescriptor::hosted_runtime("/v1/client", RouteFamilyPolicy::Application),
    RoutePolicyDescriptor::hosted_runtime("/v1/durable", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/files",
        RouteFamilyPolicy::Resource {
            read: FILE_READ,
            write: FILE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/awaken/files",
        RouteFamilyPolicy::Resource {
            read: FILE_READ,
            write: FILE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/skills",
        RouteFamilyPolicy::Resource {
            read: SKILL_READ,
            write: SKILL_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/memory_stores",
        RouteFamilyPolicy::Resource {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/models",
        RouteFamilyPolicy::Resource {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/awaken/repositories",
        RouteFamilyPolicy::Resource {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime("/v1/awaken/sessions", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::control("/v1/config/iam/tokens", RouteFamilyPolicy::TokenAdmin),
    RoutePolicyDescriptor::control(
        "/v1/config/iam/local-browser-handoff",
        RouteFamilyPolicy::TokenAdmin,
    ),
    RoutePolicyDescriptor::hosted_runtime("/v1/application-access-tokens", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/awaken/client-tokens", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::hosted_runtime("/v1/awaken/client-sessions", HOSTED_RUN_POLICY),
    RoutePolicyDescriptor::control(
        "/v1/config/credentials",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/workspace-context",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/credential-pools",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/vaults",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/mcp-servers",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/mcp-catalog",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/telemetry",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/permission",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/application-mcp-credentials",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/application-credentials",
        RouteFamilyPolicy::Scoped {
            read: APIKEY_READ,
            write: APIKEY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/provider-connections",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_CONNECT,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/provider-descriptors",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/executable-models",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/model-attributes",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/catalog",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/capabilities",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/brokered-models",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/inference-profiles",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/inference",
        RouteFamilyPolicy::Scoped {
            read: MODEL_SUPPLY_READ,
            write: MODEL_SUPPLY_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/agents",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/assist",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/agent-previews",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/publications",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/config/webhook-subscriptions",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/user_profiles",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    // MCP Tunnels are Cloud-owned resources exposed through the canonical
    // Management router.  Keep their public ACL in the same Workspace policy
    // namespace as the injected application boundary: reads may inspect only the
    // authenticated Workspace and every lifecycle operation is a write.  An
    // absent Cloud application still leaves the routes unmounted.
    RoutePolicyDescriptor::control(
        "/v1/tunnels",
        RouteFamilyPolicy::Scoped {
            read: TUNNEL_MANAGE,
            write: TUNNEL_MANAGE,
        },
    ),
    // Deprecated organization-shaped Tunnel wire. The credential remains
    // workspace-bound in Awaken, providing a deterministic migration mapping
    // without selecting an arbitrary Workspace from an Organization.
    RoutePolicyDescriptor::control(
        "/v1/organizations/tunnels",
        RouteFamilyPolicy::Scoped {
            read: TUNNEL_MANAGE,
            write: TUNNEL_MANAGE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/awaken/agents",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/agents",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/deployments",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/deployment_runs",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    // Environment definitions are authored by Control, while only the
    // per-environment Work subtree is execution-owned by Coordinator.
    RoutePolicyDescriptor::control_with_hosted_subtree(
        "/v1/environments",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
        "/v1/environments/{environment_id}/work",
    ),
    RoutePolicyDescriptor::control(
        "/v1/awaken/sandbox-execution-policies",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/awaken/environments",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::hosted_runtime(
        "/v1/awaken/memory-stores",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
    RoutePolicyDescriptor::control(
        "/v1/capabilities",
        RouteFamilyPolicy::Scoped {
            read: WORKSPACE_READ,
            write: WORKSPACE_WRITE,
        },
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_worker_readiness_uses_run_read_without_exporting_fleet_routes() {
        // Cause/effect rules: R1 exact GET readiness + hosted Run authority ->
        // E1 the canonical guard selects run.read at the token Workspace;
        // R2 an unrelated Worker path -> E2 unmapped/denied; R3 registered
        // internal readiness -> E3 no public hosted-runtime route projection.
        // This is one policy table, not a second allowlist in Cloud or Flow.
        use axum::http::Method;
        assert!(matches!(
            action_for(&Method::GET, "/v1/workers/readiness"),
            Some(RouteAuthz::HostedRuntime {
                action: RUN_READ,
                scope: ScopeClass::Workspace,
                ..
            })
        ));
        assert!(action_for(&Method::GET, "/v1/workers/identities").is_none());
        assert!(ROUTE_POLICIES.iter().any(|descriptor| {
            descriptor.prefix == "/v1/workers/readiness"
                && descriptor.hosted_runtime_route.is_none()
        }));
    }

    #[test]
    fn mcp_configuration_routes_keep_catalog_and_credential_permissions_separate() {
        // A1 definition/candidate/probe/default/pin-preview -> existing credential
        // authority; A2 cloud source management -> Workspace configuration authority.
        // No new unauthenticated route or model-supply privilege is implied.
        use axum::http::Method;
        assert!(matches!(
            action_for(&Method::GET, "/v1/config/mcp-servers"),
            Some(RouteAuthz::Scoped {
                action: APIKEY_READ,
                ..
            })
        ));
        for path in [
            "/v1/config/mcp-servers/local:x/inspect",
            "/v1/config/mcp-servers/local:x/prepare",
            "/v1/config/mcp-servers/local:x/default-credential",
        ] {
            assert!(matches!(
                action_for(&Method::POST, path),
                Some(RouteAuthz::Scoped {
                    action: APIKEY_WRITE,
                    ..
                })
            ));
        }
        assert!(matches!(
            action_for(&Method::PUT, "/v1/config/mcp-catalog/source"),
            Some(RouteAuthz::Scoped {
                action: WORKSPACE_WRITE,
                ..
            })
        ));
    }

    #[test]
    fn telemetry_narrowing_is_workspace_configuration() {
        // Reading and tightening the Workspace capture narrowing use the
        // Workspace configuration authority, never a credential or IAM one.
        use axum::http::Method;
        for (method, action) in [
            (Method::GET, WORKSPACE_READ),
            (Method::PUT, WORKSPACE_WRITE),
        ] {
            assert!(matches!(
                action_for(&method, "/v1/config/telemetry"),
                Some(RouteAuthz::Scoped { action: found, .. }) if found == action
            ));
        }
    }

    #[test]
    fn every_route_family_belongs_to_one_explicit_api_surface_tier_and_frozen_naming_rule() {
        // 3-Plane API Surface + Frozen Extension Naming Governance:
        // - Browser Data Plane (`RouteFamilyPolicy::Application`, `Bearer aat_*`):
        //   strictly bounded to `/v1/ai-sdk`, `/v1/ag-ui`, and protocol-neutral
        //   `/v1/client` (browser attachments).
        // - Backend Application Plane (Tier 1 standard protocols + Tier 2
        //   `/v1/awaken/*` extensions + `GET /v1/config/catalog`, `AWAKEN_API_KEY`).
        // - Console / Admin Plane (Tier 3 `/v1/config/*`, all lowercase kebab-case).
        // - Grandfathered legacy / non-standard prefixes are frozen: new
        //   Awaken-native extensions MUST live under `/v1/awaken/*` (or
        //   `/v1/config/*` for admin/console) and must never introduce new
        //   scattered top-level `/v1/*` prefixes or `__` magic segments.
        const BROWSER_DATA_PLANE_PREFIXES: &[&str] = &["/v1/ai-sdk", "/v1/ag-ui", "/v1/client"];
        const STANDARD_EXTERNAL_PROTOCOLS: &[&str] = &[
            "/v1/sessions",
            "/v1/agents",
            "/v1/environments",
            "/v1/vaults",
            "/v1/files",
            "/v1/skills",
            "/v1/memory_stores",
            "/v1/models",
            "/v1/deployments",
            "/v1/deployment_runs",
            "/v1/dreams",
            "/v1/user_profiles",
            "/v1/messages",
            "/v1/openai",
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/a2a",
            "/v1/message:send",
            "/v1/message:stream",
            "/v1/durable",
        ];
        const FROZEN_LEGACY_TOP_LEVEL: &[&str] = &[
            "/v1/application-access-tokens",
            "/v1/capabilities",
            "/v1/tunnels",
            "/v1/organizations/tunnels",
            "/v1/workers/readiness",
        ];

        for descriptor in ROUTE_POLICIES {
            let prefix = descriptor.prefix;
            assert!(
                !prefix.contains("__"),
                "route family `{prefix}` must not introduce `__` magic segments"
            );
            if matches!(descriptor.policy, RouteFamilyPolicy::Application) {
                assert!(
                    BROWSER_DATA_PLANE_PREFIXES.contains(&prefix),
                    "browser data-plane route family `{prefix}` must be one of {BROWSER_DATA_PLANE_PREFIXES:?}"
                );
            }
            if let Some(rest) = prefix
                .strip_prefix("/v1/awaken/")
                .or_else(|| prefix.strip_prefix("/v1/config/"))
            {
                assert!(
                    !rest.is_empty(),
                    "route family `{prefix}` must have a resource segment"
                );
                for segment in rest.split('/') {
                    assert!(
                        !segment.is_empty()
                            && segment
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                        "Awaken/Config route family `{prefix}` segment `{segment}` must be lowercase kebab-case"
                    );
                }
            } else {
                assert!(
                    BROWSER_DATA_PLANE_PREFIXES.contains(&prefix)
                        || STANDARD_EXTERNAL_PROTOCOLS.contains(&prefix)
                        || FROZEN_LEGACY_TOP_LEVEL.contains(&prefix),
                    "new non-standard route family `{prefix}` must be mounted under `/v1/awaken/*` or `/v1/config/*`"
                );
            }
        }
    }

    #[test]
    fn dual_plane_openapi_contracts_align_with_route_policy_authority_domains() {
        // Decision table (OpenAPI artifact <-> PEP RouteAuthz):
        // - Every (method, path) in contracts/openapi.app-backend.generated.json MUST
        //   resolve in ROUTE_POLICIES to a server-only authority (never None, never Application).
        // - Every (method, path) in contracts/openapi.browser-client.generated.json MUST
        //   resolve in ROUTE_POLICIES to RouteAuthz::Application (browser aat_* plane only).
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .expect("repo root");

        let parse_method = |verb: &str| -> Method {
            match verb {
                "get" => Method::GET,
                "post" => Method::POST,
                "put" => Method::PUT,
                "patch" => Method::PATCH,
                "delete" => Method::DELETE,
                other => panic!("unexpected OpenAPI HTTP method `{other}`"),
            }
        };
        let materialize = |template: &str| -> String {
            template
                .replace("{id}", "probe-id")
                .replace("{token_id}", "probe-tok")
                .replace("{version}", "1")
                .replace("{thread_id}", "probe-thread")
                .replace("{agent_id}", "probe-agent")
                .replace("{resource_id}", "probe-res")
        };

        let app_backend: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                repo_root.join("contracts/openapi.app-backend.generated.json"),
            )
            .expect("read app-backend OpenAPI"),
        )
        .expect("parse app-backend OpenAPI");
        let app_paths = app_backend["paths"].as_object().expect("app-backend paths");
        assert!(!app_paths.is_empty());
        for (template, item) in app_paths {
            let path = materialize(template);
            for verb in item.as_object().expect("path item").keys() {
                let method = parse_method(verb);
                let resolved = action_for(&method, &path);
                assert!(
                    resolved.is_some() && !matches!(resolved, Some(RouteAuthz::Application)),
                    "app-backend route `{method} {template}` must authorize on a server-only RouteAuthz, got {resolved:?}"
                );
            }
        }

        let browser_client: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                repo_root.join("contracts/openapi.browser-client.generated.json"),
            )
            .expect("read browser-client OpenAPI"),
        )
        .expect("parse browser-client OpenAPI");
        let browser_paths = browser_client["paths"]
            .as_object()
            .expect("browser-client paths");
        assert!(!browser_paths.is_empty());
        for (template, item) in browser_paths {
            let path = materialize(template);
            for verb in item.as_object().expect("path item").keys() {
                let method = parse_method(verb);
                let resolved = action_for(&method, &path);
                assert!(
                    matches!(resolved, Some(RouteAuthz::Application)),
                    "browser-client route `{method} {template}` must resolve strictly to RouteAuthz::Application, got {resolved:?}"
                );
            }
        }
    }
}
