// @awaken/server — Server-only BFF SDK for Awaken.
// Never import this package in browser code; the "browser" conditional export
// and runtime guard both fail closed.

export {
  AwakenApiError,
  AwakenBrowserUsageError,
  AwakenValidationError,
  assertServerRuntime,
  type ProblemDetails,
  type RuntimeEnvironmentProbe,
} from "./errors.js";

export {
  AwakenServerClient,
  CLIENT_TOKEN_MAX_TTL_SECONDS,
  createAwakenServerClient,
  type AgentRefInput,
  type AwakenServerClientOptions,
  type ClientTokenEndpoints,
  type ClientTokenOperation,
  type ClientTokenProtocol,
  type CreateClientSessionInput,
  type IssueClientTokenInput,
  type IssuedClientToken,
  type RequestOptions,
  type SandboxSuspendState,
  type SessionSandboxSuspendResult,
} from "./client.js";

export {
  createClientTokenHandler,
  type AuthorizeClientTokenContext,
  type BrowserClientTokenResponse,
  type ClientTokenAuthorization,
  type ClientTokenHandlerOptions,
} from "./handler.js";
