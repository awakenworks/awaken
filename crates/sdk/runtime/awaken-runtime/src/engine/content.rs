//! Content-telemetry rendering for the GenAI spans (ADR-0050).
//!
//! Turns chat messages into the compact text form recorded under
//! `gen_ai.input.messages` / `gen_ai.output.messages`. The call site gates the
//! result on the [`CaptureDecision`](awaken_runtime_contract::CaptureDecision)
//! (default `Structured` records nothing) and scrubs it through the redactor.

use std::borrow::Cow;
use std::sync::Arc;

use awaken_runtime_contract::llm::ChatMessage;
use awaken_runtime_contract::{
    CaptureDecision, CaptureError, CaptureSink, ContentKind, DataSubjectId, Purpose,
};

/// The subject + sink to persist captured content to, when both are present.
pub(crate) type SinkTarget<'a> = Option<(&'a Arc<dyn CaptureSink>, &'a DataSubjectId)>;

/// Gate one piece of content on the capture decision (ADR-0050) and the
/// subject-tagged sink. Persistence is checked before returning the scrubbed
/// payload so an erased data subject (`CaptureError::SubjectErased`) or failed
/// capture boundary never leaks content onto the active tracing span.
async fn gate_content_for_span<'a>(
    capture: &'a CaptureDecision,
    sink: SinkTarget<'_>,
    kind: ContentKind,
    text: &'a str,
) -> Option<Cow<'a, str>> {
    let scrubbed = capture.content(kind, text)?;
    if let Some((sink, subject)) = sink
        && let Err(error) = sink
            .record(subject, Purpose::TelemetryContent, kind, scrubbed.as_ref())
            .await
    {
        if !matches!(error, CaptureError::SubjectErased) {
            tracing::error!(error = %error, "captured content was not persisted");
        }
        return None;
    }
    Some(scrubbed)
}

/// Gate one piece of content on the capture decision (ADR-0050): if the level
/// permits it and the subject-tagged sink accepts it, record the
/// redactor-scrubbed text onto the current span's `field`.
pub(crate) async fn emit_content(
    capture: &CaptureDecision,
    sink: SinkTarget<'_>,
    kind: ContentKind,
    field: &'static str,
    text: &str,
) {
    if let Some(scrubbed) = gate_content_for_span(capture, sink, kind, text).await {
        tracing::Span::current().record(field, scrubbed.as_ref());
    }
}

/// Render chat messages to a compact text form for content telemetry. Only each
/// block's text — the PII-bearing part — is included; non-text blocks (e.g.
/// images) are omitted. The result is redactor-scrubbed before recording.
pub(crate) fn render_chat_messages(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .map(|m| {
            format!(
                "{:?}: {}",
                m.role,
                awaken_agent_contract::agent::content::extract_text(&m.content)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::agent::message::Role;
    use awaken_runtime_contract::llm::ChatMessage;
    use awaken_runtime_contract::{
        CaptureDecision, CaptureError, CaptureSink, ContentCapture, ContentKind, DataSubjectId,
        Purpose,
    };

    use super::{gate_content_for_span, render_chat_messages};

    struct ScriptedSink(Result<(), CaptureError>);

    #[async_trait]
    impl CaptureSink for ScriptedSink {
        async fn record(
            &self,
            _subject: &DataSubjectId,
            _purpose: Purpose,
            _kind: ContentKind,
            _content: &str,
        ) -> Result<(), CaptureError> {
            self.0.clone()
        }
    }

    #[test]
    fn render_chat_messages_joins_role_and_text() {
        let msgs = vec![
            ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text("be nice")],
            },
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("hi there")],
            },
        ];
        assert_eq!(
            render_chat_messages(&msgs),
            "System: be nice\nUser: hi there"
        );
    }

    #[tokio::test]
    async fn erased_or_failed_sink_suppresses_span_content_recording() {
        let subject = DataSubjectId("dsub_erased".into());
        let decision = CaptureDecision::new(ContentCapture::Full);

        let erased: Arc<dyn CaptureSink> = Arc::new(ScriptedSink(Err(CaptureError::SubjectErased)));
        assert_eq!(
            gate_content_for_span(
                &decision,
                Some((&erased, &subject)),
                ContentKind::InputMessages,
                "secret user pii",
            )
            .await,
            None
        );

        let failed: Arc<dyn CaptureSink> =
            Arc::new(ScriptedSink(Err(CaptureError::Store("db down".into()))));
        assert_eq!(
            gate_content_for_span(
                &decision,
                Some((&failed, &subject)),
                ContentKind::InputMessages,
                "secret user pii",
            )
            .await,
            None
        );

        let allowed: Arc<dyn CaptureSink> = Arc::new(ScriptedSink(Ok(())));
        assert_eq!(
            gate_content_for_span(
                &decision,
                Some((&allowed, &subject)),
                ContentKind::InputMessages,
                "allowed text",
            )
            .await
            .as_deref(),
            Some("allowed text")
        );
    }
}
