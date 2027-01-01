// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session execution details present original Session execution records.
import { Button } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { SessionExecutionEvidence } from "../../lib/session-execution-evidence";
import ApiProblemNotice from "../app/ApiProblemNotice";

function Detail({ label, value }: { label: string; value: unknown }) {
  return <details><summary>{label}</summary><pre className="session-input-preview" tabIndex={0} dir="auto">{JSON.stringify(value, null, 2)}</pre></details>;
}

/** Pure presentation of original records; the containing surface owns one read. */
export default function SessionExecutionDetails({ evidence, loading, error, retry }: {
  evidence?: SessionExecutionEvidence; loading: boolean; error: Error | null; retry: () => void;
}) {
  useTranslationUpdates();
  const configuration = evidence?.configuration;
  const publication = configuration?.publication;
  return <section className="stack" aria-label={uiText("Execution details")}>
    <h3>{uiText("Execution details")}</h3>
    {error ? <div><ApiProblemNotice error={error} /><Button onClick={retry}>{uiText("Retry read")}</Button></div>
      : loading ? <p role="status">{uiText("Loading original execution records…")}</p>
        : !evidence ? <p>{uiText("Execution records are unavailable.")}</p> : <>
          <dl><dt>{uiText("Selected model")}</dt><dd><code>{evidence.model}</code></dd>
            <dt>{uiText("Selected runtime")}</dt><dd><code>{evidence.backend_ref || uiText("Not recorded")}</code></dd></dl>
          {configuration ? <>
            <Detail label={uiText("Frozen Environment")} value={configuration.environment} />
            <Detail label={uiText("Placement & modification policy")} value={{ runtime_placement: configuration.runtime_placement, mutation_policy: configuration.mutation_policy, baseline_fingerprint: configuration.baseline_fingerprint }} />
            <Detail label={uiText("Session model overrides")} value={configuration.model_override_inference ?? uiText("Uses the published inference settings")} />
            <Detail label={uiText("Additional instructions")} value={configuration.additional_instructions} />
            <Detail label={uiText("Environment variables & mounts")} value={{ environment_variables: configuration.environment_variables, mounts: configuration.mounts }} />
          </> : <p className="hint">{uiText("The original configuration snapshot is unavailable. Current defaults are not substituted.")}</p>}
          {publication ? <>
            <Detail label={uiText("Plugins & configuration")} value={{ plugin_ids: publication.plugin_ids, plugin_config: publication.plugin_config }} />
            <p className="hint">{uiText("Published plugin parameters are shown. Implicit plugin defaults and remote backend internals were not captured.")}</p>
            <Detail label={uiText("Context & compaction policy")} value={publication.context_policy} />
            <Detail label={uiText("Step & delegation limits")} value={{ max_steps: publication.max_steps, delegation_limits: publication.delegation_limits }} />
            <p className="hint">{publication.max_steps === null ? uiText("No Agent step ceiling. Budgets, cancellation and backend limits still apply.") : uiText("Limits come from the pinned publication. Each child Agent uses its own published delegation limits.")}</p>
            <Detail label={uiText("Published inference & tool presentation")} value={{ inference: publication.inference, tool_presentation: publication.tool_presentation, publication_fingerprint: publication.fingerprint }} />
          </> : configuration ? <p className="hint">{uiText("The exact Agent publication is unavailable. Plugin and runtime defaults cannot be reconstructed.")}</p> : null}
          <h3>{uiText("Primary Agent Runs")}</h3>
          <p className="hint">{uiText("These are recorded model attempts. Entered does not prove dispatch; returned does not prove business success.")}</p>
          {evidence.runs.length ? evidence.runs.map(run => <details key={run.run_id}>
            <summary><code dir="ltr">{run.run_id}</code></summary>
            <Detail label={uiText("Run state")} value={run.state} />
            {run.model_operations?.length ? <div className="stack">{run.model_operations.map(operation => <div key={operation.ordinal}>
              <strong>#{operation.ordinal} · {operation.model || uiText("Backend-selected model not recorded")}</strong>
              <p><code dir="ltr">{operation.provider} · {operation.backend}</code> · {uiText(operation.phase === "entered" ? "Entered" : operation.phase === "returned" ? "Returned" : "Timed out")}</p>
            </div>)}</div> : <p>{uiText("Actual model routes were not recorded for this Run.")}</p>}
            <Detail label={uiText("Model request completions")} value={run.model_requests} />
          </details>) : <p className="hint">{uiText("No committed Runs yet.")}</p>}
          <h3>{uiText("Final model request")}</h3>
          <p className="hint">{uiText("The complete provider request is not available in these Run records. Captured telemetry may contain redacted message text; it is not a complete request and cannot be reliably joined to this Run. Current instructions and transcript are not used to reconstruct it.")}</p>
          <p className="hint">{uiText("Credential values and execution capabilities are hidden. Viewing details does not change or rerun this Session.")}</p>
        </>}
  </section>;
}
