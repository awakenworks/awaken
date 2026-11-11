//! Published backend values and their one exact Worker-requirement compiler.

use awaken_agent_contract::agent::operator_input::{DurableInput, DurableInputRequirement};

/// The execution backend a resolved agent binds to (R3/R4): the in-process awaken
/// runtime, or a launched external ACP CLI. A *typed view* over the model binding's
/// runtime-selection axis — the string `backend_ref` (`"genai"`, `"acp:claude"`)
/// stays the wire/storage encoding, but every routing decision matches this sum so
/// the choice is exhaustive and each variant carries only its own data (the ACP
/// profile). `Backend` owns *only* the runtime axis, never the native provider
/// (`backend_ref: "genai"` routes a provider inside `Native`, not a fourth kind).
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// The in-process awaken model+tool loop. Any non-`acp:`/`a2a:` backend.
    Native,
    /// A launched external ACP CLI (Claude Code, Codex, …).
    Acp(AcpBackend),
    /// A remote agent reached over A2A HTTP (no local process). `endpoint` is the
    /// dial URL parsed from `a2a:<endpoint>`; the A2A executor consumes it.
    Remote(A2aBackend),
    /// A malformed or incomplete route. It is a parse outcome, never an
    /// executable backend, so every exhaustive routing decision must fail it.
    Invalid(InvalidBackendRef),
}

/// Exact ACP executor coordinate parsed from `acp:<cli>`.
/// Its payload is private, so an empty CLI cannot be constructed.
///
/// ```compile_fail
/// use awaken_runtime_contract::resolved::AcpBackend;
/// let _ = AcpBackend(String::new());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpBackend(String);

impl AcpBackend {
    pub fn parse(backend_ref: impl Into<String>) -> Result<Self, InvalidBackendRef> {
        let backend_ref = backend_ref.into();
        match Backend::from_ref(&backend_ref) {
            Backend::Acp(backend) => Ok(backend),
            _ => Err(InvalidBackendRef(backend_ref)),
        }
    }

    #[must_use]
    pub fn cli(&self) -> &str {
        &self.0["acp:".len()..]
    }

    #[must_use]
    pub fn backend_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AcpBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.cli())
    }
}

/// Exact HTTP(S) A2A endpoint parsed from `a2a:<url>`.
/// Its payload is private, so an empty or non-network endpoint cannot exist.
///
/// ```compile_fail
/// use awaken_runtime_contract::resolved::A2aBackend;
/// let _ = A2aBackend("relative/path".into());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aBackend(String);

impl A2aBackend {
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for A2aBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Exact rejected backend spelling. The payload is diagnostic-only and private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidBackendRef(String);

impl InvalidBackendRef {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for InvalidBackendRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid backend reference `{}`", self.0)
    }
}

impl std::error::Error for InvalidBackendRef {}

/// An A2A endpoint is executable when it is an absolute `http`/`https` URL
/// with a host. The `url` crate is the production authority for that syntax.
#[cfg(not(kani))]
fn a2a_endpoint_is_executable(endpoint: &str) -> bool {
    url::Url::parse(endpoint)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

/// Under Kani the `url` crate's IDNA tables are outside the supported codegen,
/// so proofs treat every non-empty, unpadded `a2a:` endpoint as executable.
/// URL syntax is a declared TCB assumption of the ModelBinding proofs, never a
/// claim they establish; the executable tests cover the real parser.
#[cfg(kani)]
fn a2a_endpoint_is_executable(endpoint: &str) -> bool {
    !endpoint.is_empty() && endpoint.trim() == endpoint
}

impl Backend {
    /// Classify and validate a `backend_ref`. The result is total so inspection
    /// code can retain the rejected spelling, while runnable variants themselves
    /// carry only valid payloads.
    #[must_use]
    pub fn from_ref(backend_ref: &str) -> Self {
        if let Some(cli) = backend_ref.strip_prefix("acp:") {
            if !cli.is_empty() && cli.trim() == cli {
                Backend::Acp(AcpBackend(backend_ref.to_string()))
            } else {
                Backend::Invalid(InvalidBackendRef(backend_ref.to_string()))
            }
        } else if let Some(endpoint) = backend_ref.strip_prefix("a2a:") {
            if a2a_endpoint_is_executable(endpoint) {
                Backend::Remote(A2aBackend(endpoint.to_string()))
            } else {
                Backend::Invalid(InvalidBackendRef(backend_ref.to_string()))
            }
        } else if backend_ref.is_empty()
            || backend_ref.trim() != backend_ref
            || backend_ref == "acp"
        {
            Backend::Invalid(InvalidBackendRef(backend_ref.to_string()))
        } else {
            Backend::Native
        }
    }

    /// The remote dial endpoint if this is an A2A backend.
    #[must_use]
    pub fn remote_endpoint(&self) -> Option<&str> {
        match self {
            Backend::Remote(endpoint) => Some(endpoint.endpoint()),
            _ => None,
        }
    }

    /// Whether this run is served by an external ACP CLI rather than the native loop.
    #[must_use]
    pub fn is_acp(&self) -> bool {
        matches!(self, Backend::Acp(_))
    }
}

/// Exact Worker capability for the built-in in-process runtime.
pub const NATIVE_RUNTIME_CAPABILITY: &str = "native-runtime";

/// Worker capability for the built-in generic A2A attempt executor.
///
/// The immutable `backend_ref` still carries the exact remote endpoint. Placement
/// admits against this finite capability because one installed A2A transport can
/// execute any valid endpoint; a Worker manifest cannot enumerate future URLs.
pub const A2A_RUNTIME_CAPABILITY: &str = "a2a-runtime";

/// Manifest/placement capability required by an immutable `backend_ref`.
#[must_use]
pub fn execution_capability(backend_ref: &str) -> String {
    match Backend::from_ref(backend_ref) {
        Backend::Native => NATIVE_RUNTIME_CAPABILITY.to_string(),
        Backend::Acp(_) => backend_ref.to_string(),
        Backend::Remote(_) => A2A_RUNTIME_CAPABILITY.to_string(),
        Backend::Invalid(invalid) => format!("invalid-backend-ref:{}", invalid.as_str()),
    }
}

/// The one vocabulary for frozen Run requirements and installed Worker leaves.
/// Remote/A2A has no accepted-Root boundary contract in this version. Neither a
/// backend label nor this COMPILER advertises the required implementation.
#[must_use]
pub fn durable_operator_requirement(backend_ref: &str) -> Option<DurableInputRequirement> {
    let (boundary, prefix) = match Backend::from_ref(backend_ref) {
        Backend::Native => (
            DurableInput::BeforeInferenceV1,
            "operator-input-before-inference-v1",
        ),
        Backend::Acp(_) => (DurableInput::OpaqueStepV1, "operator-input-host-turn-v1"),
        Backend::Remote(_) | Backend::Invalid(_) => return None,
    };
    Some(DurableInputRequirement {
        boundary,
        capability: format!("{prefix}:{}", execution_capability(backend_ref)),
    })
}

/// Reserved executor-capability namespace, not proof of installation. Concrete
/// Worker compositions use this only to prevent free-form labels from claiming
/// a boundary their actual leaf does not implement.
#[must_use]
pub fn is_durable_operator_capability(value: &str) -> bool {
    value.starts_with("operator-input-before-inference-v1:")
        || value.starts_with("operator-input-host-turn-v1:")
}
