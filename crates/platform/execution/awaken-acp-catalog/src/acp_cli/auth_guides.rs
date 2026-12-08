// @formal surface exclude=authorization,secret_boundary
// @formal reason: Static secret-free onboarding text and CLI command hints; runtime authorization and secret decoding live in awaken-run-executor-acp and awaken-credential-materializer.
// @formal owner crates/platform/execution/awaken-credential-materializer/src/credential_artifact.rs
//! Declarative auth-onboarding guides for every built-in ACP CLI.
//!
//! Single source of truth for operator instructions, CLI login commands,
//! cross-platform credential-artifact paths, and expiry semantics. Both local
//! CLI diagnostics and cloud web consoles project these static tables directly
//! without adapter-specific branches.

use awaken_acp_contract::{
    AuthSetupMode, DeploymentScope, StaticAuthArtifactHint, StaticAuthSetupGuide,
    StaticAuthSetupStep, managed_credential::CredentialArtifactCodec,
};

pub(super) const CLAUDE_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect Anthropic-compatible API Provider",
        summary: "Supply an API key and optional custom base URL once; Claude Code and native runs reuse the same Vault credential and route.",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Open Anthropic Console → Settings → API keys (https://console.anthropic.com/settings/keys) and create an API key (or copy a key from an Anthropic-compatible gateway such as DeepSeek / Kimi).",
                command: None,
            },
            StaticAuthSetupStep {
                instruction: "Connect an `anthropic_messages` provider in Awaken with your API key and optional custom base URL.",
                command: None,
            },
        ],
        artifact_hint: None,
        expiry_note: Some(
            "API keys remain valid until rotated or revoked in the provider console.",
        ),
        documentation_url: Some("https://docs.anthropic.com/en/api/getting-started"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local Claude Code login",
        summary: "Sign in on the host running awaken-worker; Awaken probes liveness without copying local OAuth tokens.",
        steps: &[StaticAuthSetupStep {
            instruction: "Run the Claude Code login command on the worker host.",
            command: Some("claude auth login"),
        }],
        artifact_hint: None,
        expiry_note: Some(
            "Managed by Claude Code; re-run `claude auth login` if the worker reports `acp_login_required`.",
        ),
        documentation_url: Some("https://docs.anthropic.com/en/docs/claude-code"),
    },
];

pub(super) const CODEX_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect OpenAI Responses API Provider",
        summary: "Supply an API key and optional custom base URL once; Codex materializes an isolated per-run `.codex/auth.json` and `.codex/config.toml` from Vault.",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Open OpenAI Platform → API keys (https://platform.openai.com/api-keys) and create an API key (or copy a key from an OpenAI-Responses compatible provider such as OpenRouter / DeepSeek).",
                command: None,
            },
            StaticAuthSetupStep {
                instruction: "Connect an `open_ai_responses` provider in Awaken with your API key and optional custom endpoint URL.",
                command: None,
            },
        ],
        artifact_hint: None,
        expiry_note: Some("API keys remain valid until rotated or revoked."),
        documentation_url: Some("https://developers.openai.com/api/docs"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::OAuthArtifactImport,
        target_deployment: DeploymentScope::Cloud,
        title: "Import Codex OAuth auth.json into Cloud Vault",
        summary: "Import your local Codex OAuth JSON so stateless cloud workers materialize an isolated per-run `.codex/auth.json` and destroy it after the run.",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Sign in locally with Codex CLI.",
                command: Some("codex login"),
            },
            StaticAuthSetupStep {
                instruction: "Copy the JSON contents of `~/.codex/auth.json` and submit it into Awaken Vault.",
                command: Some("cat ~/.codex/auth.json"),
            },
        ],
        artifact_hint: Some(StaticAuthArtifactHint {
            codec: CredentialArtifactCodec::CodexAuthJson,
            default_paths: &[
                ("linux", "~/.codex/auth.json"),
                ("macos", "~/.codex/auth.json"),
            ],
            format: "json",
            required_fields: &["tokens.refresh_token"],
            accepts_bare_refresh_token: false,
            additional_properties_allowed: true,
            redaction_hint: "Allowlisted fields are stored encrypted in Awaken Vault and never echoed back.",
        }),
        expiry_note: Some(
            "Access token refreshes automatically while the OAuth refresh_token remains valid.",
        ),
        documentation_url: Some("https://github.com/openai/codex"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local Codex CLI login",
        summary: "Sign in on the worker host and select `acp:codex` with backend-owned credentials.",
        steps: &[StaticAuthSetupStep {
            instruction: "Run Codex login on the worker host.",
            command: Some("codex login"),
        }],
        artifact_hint: None,
        expiry_note: Some("Re-run `codex login` if the worker reports `acp_login_required`."),
        documentation_url: Some("https://github.com/openai/codex"),
    },
];

pub(super) const GEMINI_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect Google AI Studio (Gemini) API Provider",
        summary: "Supply a Gemini API key and optional custom `GOOGLE_GEMINI_BASE_URL` for stateless local or cloud runs.",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Open Google AI Studio → API keys (https://aistudio.google.com/apikey) and create a Gemini API key.",
                command: None,
            },
            StaticAuthSetupStep {
                instruction: "Connect a `gemini` provider in Awaken with your API key and optional custom base URL.",
                command: None,
            },
        ],
        artifact_hint: None,
        expiry_note: Some("API keys remain valid until rotated or revoked in Google AI Studio."),
        documentation_url: Some("https://ai.google.dev/gemini-api/docs"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local Gemini CLI login",
        summary: "Complete the interactive Google login flow on the worker host.",
        steps: &[StaticAuthSetupStep {
            instruction: "Launch Gemini CLI once on the worker host and sign in.",
            command: Some("gemini"),
        }],
        artifact_hint: None,
        expiry_note: Some(
            "OAuth access tokens auto-refresh while the local refresh token stays valid.",
        ),
        documentation_url: Some("https://github.com/google-gemini/gemini-cli"),
    },
];

pub(super) const OPENCODE_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect OpenAI-Chat compatible API Provider",
        summary: "Supply an API key and optional custom base URL; Awaken renders `OPENCODE_CONFIG_CONTENT` per run with model limits.",
        steps: &[StaticAuthSetupStep {
            instruction: "Connect any `open_ai_chat` provider (OpenAI, DeepSeek, OpenRouter, or custom gateway) in Awaken.",
            command: None,
        }],
        artifact_hint: None,
        expiry_note: Some("API keys remain valid until rotated or revoked."),
        documentation_url: Some("https://opencode.ai/docs"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local OpenCode login",
        summary: "Sign in on the worker host using OpenCode's built-in auth manager.",
        steps: &[StaticAuthSetupStep {
            instruction: "Run OpenCode auth login on the worker host.",
            command: Some("opencode auth login"),
        }],
        artifact_hint: None,
        expiry_note: Some("Managed locally by OpenCode."),
        documentation_url: Some("https://opencode.ai/docs"),
    },
];

pub(super) const HERMES_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect OpenAI-Chat compatible API Provider",
        summary: "Supply an API key and optional custom base URL; Awaken projects `AWAKEN_ACP_PROVIDER_CONFIG`, `config.yaml`, and `HERMES_CONTEXT_WINDOW` per run.",
        steps: &[StaticAuthSetupStep {
            instruction: "Connect an `open_ai_chat` provider (e.g. DeepSeek, OpenAI, OpenRouter, or custom endpoint) in Awaken.",
            command: None,
        }],
        artifact_hint: None,
        expiry_note: Some("API keys remain valid until rotated or revoked."),
        documentation_url: None,
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local Hermes provider configuration",
        summary: "Configure Hermes credentials on the worker host.",
        steps: &[StaticAuthSetupStep {
            instruction: "Configure a Hermes provider or run `hermes setup` on the worker host.",
            command: Some("hermes setup"),
        }],
        artifact_hint: None,
        expiry_note: Some("Depends on the upstream provider configured in Hermes."),
        documentation_url: None,
    },
];

pub(super) const AGY_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local Antigravity CLI login",
        summary: "Sign in once on the worker host; Awaken probes `agy models` and never copies local Google OAuth tokens.",
        steps: &[StaticAuthSetupStep {
            instruction: "Run Antigravity ACP login on the worker host and complete the Google OAuth flow.",
            command: Some("agy acp --login"),
        }],
        artifact_hint: None,
        expiry_note: Some(
            "Access token expires every 1h and auto-refreshes via refresh_token; re-run `agy acp --login` if Workspace policy revokes the session.",
        ),
        documentation_url: None,
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::OAuthArtifactImport,
        target_deployment: DeploymentScope::Cloud,
        title: "Import Antigravity OAuth token into Cloud Vault",
        summary: "Paste `~/.gemini/antigravity-cli/antigravity-oauth-token` (or just `token.refresh_token`) into Awaken Vault; cloud workers materialize it into an isolated per-run `--gemini-dir` and destroy it after completion.",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Sign in on your workstation using Antigravity CLI so Google issues a client-bound refresh_token.",
                command: Some("agy acp --login"),
            },
            StaticAuthSetupStep {
                instruction: "Read the OAuth token JSON file and paste its full JSON (or `token.refresh_token`) into Awaken Vault.",
                command: Some("cat ~/.gemini/antigravity-cli/antigravity-oauth-token"),
            },
        ],
        artifact_hint: Some(StaticAuthArtifactHint {
            codec: CredentialArtifactCodec::AgyOAuthJson,
            default_paths: &[
                ("linux", "~/.gemini/antigravity-cli/antigravity-oauth-token"),
                ("macos", "~/.gemini/antigravity-cli/antigravity-oauth-token"),
            ],
            format: "json",
            required_fields: &["token.refresh_token"],
            accepts_bare_refresh_token: true,
            additional_properties_allowed: true,
            redaction_hint: "Only allowlisted OAuth fields are sealed in Awaken Vault; raw input is never logged or echoed.",
        }),
        expiry_note: Some(
            "Access token TTL is 1h (auto-refreshed by `agy`); refresh_token stays valid until 6 months idle, Workspace session policy expiry, or manual revocation.",
        ),
        documentation_url: None,
    },
];

pub(super) const OPENCLAW_GUIDES: &[StaticAuthSetupGuide] = &[
    StaticAuthSetupGuide {
        mode: AuthSetupMode::ApiKeyProvider,
        target_deployment: DeploymentScope::Both,
        title: "Connect OpenAI-Chat or Anthropic API Provider",
        summary: "Configure an OpenAI-Chat or Anthropic-Messages provider in Awaken so OpenClaw uses Vault-managed keys and custom endpoints.",
        steps: &[StaticAuthSetupStep {
            instruction: "Connect an `open_ai_chat` or `anthropic_messages` provider in Awaken with your API key and optional custom base URL.",
            command: None,
        }],
        artifact_hint: None,
        expiry_note: Some("API keys remain valid until rotated or revoked."),
        documentation_url: Some("https://docs.openclaw.ai/cli/acp"),
    },
    StaticAuthSetupGuide {
        mode: AuthSetupMode::HostCliLogin,
        target_deployment: DeploymentScope::Local,
        title: "Use local OpenClaw auth profile & gateway",
        summary: "Configure OpenClaw credentials and gateway on the worker host (`~/.openclaw/openclaw.json`).",
        steps: &[
            StaticAuthSetupStep {
                instruction: "Run interactive OpenClaw configuration or model auth setup on the worker host.",
                command: Some("openclaw configure"),
            },
            StaticAuthSetupStep {
                instruction: "Verify configured model auth profiles.",
                command: Some("openclaw models status --json"),
            },
        ],
        artifact_hint: None,
        expiry_note: Some(
            "Managed by OpenClaw auth profiles under `~/.openclaw/agents/<agent>/agent/auth-profiles.json`.",
        ),
        documentation_url: Some("https://docs.openclaw.ai/cli/acp"),
    },
];
