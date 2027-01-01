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

/// Upper bound for content recorded onto a tracing span attribute so long
/// contexts never overflow OTLP batch payload limits. Full scrubbed content is
/// still persisted to `CaptureSink` when configured.
const MAX_SPAN_CONTENT_BYTES: usize = 32 * 1024;
const TRUNCATED_SUFFIX: &str = "...[truncated]";

fn bound_span_content(text: &str, max_bytes: usize) -> (Cow<'_, str>, bool) {
    if text.len() <= max_bytes {
        return (Cow::Borrowed(text), false);
    }
    let keep = max_bytes.saturating_sub(TRUNCATED_SUFFIX.len());
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + TRUNCATED_SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATED_SUFFIX);
    (Cow::Owned(out), true)
}

/// Gate one piece of content on the capture decision (ADR-0050): if the level
/// permits it and the subject-tagged sink accepts it, record the
/// redactor-scrubbed (and size-bounded) text onto the current span's `field`.
pub(crate) async fn emit_content(
    capture: &CaptureDecision,
    sink: SinkTarget<'_>,
    kind: ContentKind,
    field: &'static str,
    text: &str,
) {
    if let Some(scrubbed) = gate_content_for_span(capture, sink, kind, text).await {
        let (bounded, truncated) = bound_span_content(scrubbed.as_ref(), MAX_SPAN_CONTENT_BYTES);
        let span = tracing::Span::current();
        span.record(field, bounded.as_ref());
        if truncated {
            span.record("awaken.content.truncated", true);
        }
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

    use super::{bound_span_content, gate_content_for_span, render_chat_messages};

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

    #[test]
    fn bound_span_content_preserves_utf8_boundaries_and_marks_truncation() {
        let (unchanged, truncated) = bound_span_content("short", 64);
        assert_eq!(unchanged, "short");
        assert!(!truncated);

        // Multi-byte UTF-8 characters must never split mid-codepoint.
        let text = "你好世界你好世界你好世界";
        let (bounded, truncated) = bound_span_content(text, 20);
        assert!(truncated);
        assert!(bounded.len() <= 20, "bounded len={}", bounded.len());
        assert!(bounded.ends_with("...[truncated]"), "{bounded:?}");
    }
}
