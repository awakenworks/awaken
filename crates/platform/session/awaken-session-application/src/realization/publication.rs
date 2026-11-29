// @formal evidence session_realization.publication_excludes_staged_retired_generation
//! Caller-level tests of aggregate transitions through the canonical phase projection.
use awaken_session_configuration_contract::mcp::McpAttachmentState;
use awaken_session_execution_contract::{
    SessionRealizationAction, SessionRealizationControlFailure,
    realization_publication_action as publication_action,
};
#[cfg(test)]
mod collection_tests;
