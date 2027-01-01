// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Side-by-side trial reads the Draft beside an immutable published Agent profile.
import { Button, CheckboxField, InlineNotice, TextAreaField } from "@awaken/ui/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { isManagedSessionActiveStatus } from "@awaken/managed-session-projection";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { Agent, AgentConfig, InputBinding } from "../../lib/api/types";
import { comparisonSignature, disposeAgentComparison, executeAgentComparison, selectComparisonAttempt,
  type AgentComparisonAttempt, type AgentComparisonResult } from "../../lib/agent-comparison";
import AgentTestSessionView from "../session/AgentTestSessionView";
import ApiProblemNotice from "../app/ApiProblemNotice";

export default function AgentComparisonPane({ draft, resources, published, environmentId, enabled }: {
  draft: AgentConfig;
  resources: InputBinding[];
  published?: Pick<Agent, "id" | "version">;
  environmentId: string;
  enabled: boolean;
}) {
  useTranslationUpdates();
  const [task, setTask] = useState("");
  const [acknowledged, setAcknowledged] = useState(false);
  const [starting, setStarting] = useState(false);
  const [result, setResult] = useState<AgentComparisonResult>();
  const [active, setActive] = useState({ draft: false, published: false });
  const attempt = useRef<AgentComparisonAttempt | undefined>(undefined);
  const draftActive = useCallback((value: boolean) => setActive((state) => state.draft === value ? state : { ...state, draft: value }), []);
  const publishedActive = useCallback((value: boolean) => setActive((state) => state.published === value ? state : { ...state, published: value }), []);
  const input = { draft, resources, published: { id: published?.id ?? "", version: published?.version ?? 0 }, environmentId, task,
    titles: { draft: uiText("Agent comparison · Draft"), published: uiText("Agent comparison · v{value0}", { values: { value0: published?.version } }) } };
  const signature = comparisonSignature(input);
  const previous = attempt.current;
  const changed = previous && previous.signature !== signature;
  const running = active.draft || active.published;
  const needsRetry = Boolean(result?.draft.error || result?.published.error);
  const canStart = enabled && task.trim().length > 0 && acknowledged && !starting && !running;
  const start = async (retry: boolean) => {
    if (starting || !acknowledged || (!retry && !canStart)) return;
    if (!retry && previous) disposeAgentComparison(previous);
    const selected = retry && previous ? previous : selectComparisonAttempt(undefined, input);
    attempt.current = selected;
    setStarting(true);
    try {
      const received = await executeAgentComparison(selected);
      setActive({ draft: Boolean(received.draft.session && isManagedSessionActiveStatus(received.draft.session.status)),
        published: Boolean(received.published.session && isManagedSessionActiveStatus(received.published.session.status)) });
      setResult(received);
    }
    finally { setStarting(false); }
  };
  useEffect(() => () => { if (attempt.current) disposeAgentComparison(attempt.current); }, []);

  return <div className="ui-stack">
    <TextAreaField label={uiText("Comparison task")} value={task} onChange={(event) => setTask(event.target.value)} rows={4} disabled={starting || running} />
    <InlineNotice tone="info">{uiText("Both versions receive the same first task in fresh Sessions and the selected Environment. Each uses its own model, tools and resource bindings.")}</InlineNotice>
    <CheckboxField label={uiText("I understand this starts two real Runs. Use isolated test resources; external changes are not automatically rolled back.")}
      checked={acknowledged} disabled={starting || running} onChange={(event) => setAcknowledged(event.target.checked)} />
    <div className="row">
      <Button disabled={!canStart || needsRetry} loading={starting} loadingLabel={uiText("Starting…")} onClick={() => void start(false)}>
        {previous ? uiText("Start new comparison") : uiText("Run comparison")}
      </Button>
      {needsRetry ? <Button disabled={!acknowledged || starting} onClick={() => void start(true)}>{uiText("Retry original comparison setup")}</Button> : null}
    </div>
    {changed ? <InlineNotice tone="warning">{uiText("The selected task or definition changed. Existing results still belong to the original comparison.")}</InlineNotice> : null}
    {needsRetry ? <InlineNotice tone="warning">{uiText("One setup request failed or its acknowledgement is unknown. Keep existing receipts; retry uses the same creation identity and does not repeat the successful side.")}</InlineNotice> : null}
    {previous ? <p className="hint">{uiText("Comparison uses Draft and published v{value0} in {value1}.", { values: { value0: previous.input.published.version, value1: previous.input.environmentId } })}</p> : null}
    <div className="agent-comparison-grid">
      <section aria-label={uiText("Draft comparison result")}>
        {result?.draft.session ? <AgentTestSessionView session={result.draft.session} title={uiText("Current draft")} onActive={draftActive} /> : null}
        {result?.draft.error ? <ApiProblemNotice error={result.draft.error} /> : null}
      </section>
      <section aria-label={uiText("Published comparison result")}>
        {result?.published.session ? <AgentTestSessionView session={result.published.session} title={uiText("Published v{value0}", { values: { value0: previous?.input.published.version } })} onActive={publishedActive} /> : null}
        {result?.published.error ? <ApiProblemNotice error={result.published.error} /> : null}
      </section>
    </div>
    {result ? <p className="hint">{uiText("Compare the committed replies, tool effects and acceptance criteria. A model reply alone does not certify that the design is correct.")}</p> : null}
  </div>;
}
