#![no_main]

use std::collections::HashSet;

use awaken_protocol_ag_ui::{RunAgentInput, request as ag_ui_request};
use awaken_protocol_ai_sdk::{AiSdkChatRequest, request as ai_sdk_request};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Untrusted AG-UI `RunAgentInput` JSON wire decoding & validation.
    if let Ok(input) = serde_json::from_slice::<RunAgentInput>(data) {
        let has_tools = !input.tools.is_empty();
        let has_context = !input.context.is_empty();
        let has_resume = !input.resume.is_empty();
        let known = HashSet::new();
        match ag_ui_request::process(input, None, &known) {
            Ok(processed) => {
                assert!(!has_tools && !has_context && !has_resume);
                assert!(!processed.thread_id.is_empty());
                assert!(!processed.run_id.is_empty());
                assert_eq!(
                    processed.is_resume_only(),
                    processed.messages.is_empty() && !processed.tool_results.is_empty()
                );
            }
            Err(_) => {}
        }
    }

    // 2. Untrusted AI SDK `AiSdkChatRequest` JSON wire decoding & validation.
    if let Ok(payload) = serde_json::from_slice::<AiSdkChatRequest>(data) {
        if let Ok(processed) = ai_sdk_request::process_request(payload, &[]) {
            assert!(!processed.thread_id.is_empty());
            assert!(!processed.operation_id.is_empty());
            assert_eq!(
                processed.is_resume_only(),
                processed.messages.is_empty() && !processed.decisions.is_empty()
            );
        }
    }
});
