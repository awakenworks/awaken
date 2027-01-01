// @formal surface requirement=product.dream.dream_job
// @formal reason: The modal authors and submits Dream jobs; generated semantics and browser completion are
// @formal reason: unproved.
import { useCapabilities } from "../../lib/useCapabilities";
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router";
import type {
  Dream,
  ListSessionsResponse,
} from "../../lib/api/types";
import { api, managedModelsQuery, memoryStoresQuery, ws } from "../../lib/api/client";
import { eligibleDreamSessions, readyDreamModels, selectPreferredDreamModel, toBaseModelId } from "../../lib/dreams";
import { useApp } from "../../lib/app-state";
import { formatDateTime } from "../../lib/format";
import { Modal, Pill, SelectField, TextAreaField } from "../ui";
import { dreamDetailPath } from "../../lib/navigation/paths";

export default function DreamCreateModal({
  initialStoreId,
  onClose,
}: {
  initialStoreId?: string;
  onClose: () => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const nav = useNavigate();
  const { ws: wsId = "default" } = useParams();
  const [memoryContext] = useSearchParams();
  const [step, setStep] = useState<1 | 2 | 3>(1);
  const [memoryStoreId, setMemoryStoreId] = useState(initialStoreId ?? "");
  const [sessionIds, setSessionIds] = useState<string[]>([]);
  const [model, setModel] = useState("");
  const [instructions, setInstructions] = useState("");
  const capabilities = useCapabilities();
  const executableModels = useQuery(managedModelsQuery());
  const stores = useQuery({
    ...memoryStoresQuery(),
  });
  const sessions = useQuery({
    queryKey: ["sessions", wsId],
    queryFn: () => api.get<ListSessionsResponse>(ws("/v1/sessions")),
  });
  const cap = capabilities.data?.dreams;
  const candidates = eligibleDreamSessions(sessions.data?.data ?? []);
  const models = readyDreamModels(cap?.supported_models ?? [], executableModels.data?.data);
  const preferredModel = selectPreferredDreamModel(models, toBaseModelId("claude-sonnet-5"));
  const selectedModel = model || preferredModel || "";
  const selectedStore = stores.data?.data.find((store) => store.id === memoryStoreId);
  const selectedSessions = useMemo(
    () => candidates.filter((session) => sessionIds.includes(session.id)),
    [candidates, sessionIds],
  );
  const create = useMutation({
    mutationFn: () => api.post<Dream>(ws("/v1/dreams"), {
      inputs: [
        { type: "memory_store", memory_store_id: memoryStoreId },
        { type: "sessions", session_ids: sessionIds },
      ],
      model: { id: selectedModel, speed: "standard" },
      ...(instructions.trim() ? { instructions: instructions.trim() } : {}),
    }),
    onSuccess: (dream) => {
      void qc.invalidateQueries({ queryKey: ["dreams", wsId] });
      nav(dreamDetailPath(wsId, dream.id, memoryContext));
    },
  });
  const canContinue = step === 1
    ? !!memoryStoreId && sessionIds.length > 0
    : step === 2
      ? !!selectedModel && instructions.length <= (cap?.max_instructions_chars ?? 4096)
      : true;

  return (
    <Modal
      title={<span className="row">{uiText("Start Dream")} <Pill tone="info"><UiText message="research preview" /></Pill></span>}
      onClose={onClose}
      width="min(900px, 96vw)"
      footer={<>
        <Button onClick={step === 1 ? onClose : () => setStep((step - 1) as 1 | 2)}>
          {(step === 1 ? uiText("Cancel") : uiText("Back"))}
        </Button>
        {(step < 3 ? (
          <Button variant="primary" disabled={!canContinue} onClick={() => setStep((step + 1) as 2 | 3)}>
            {uiText("Continue")}
          </Button>
        ) : (
          <Button variant="primary" disabled={create.isPending || !canContinue} onClick={() => create.mutate()}>
            {(create.isPending ? uiText("Starting…") : uiText("Start Dream"))}
          </Button>
        ))}
      </>}
    >
      <div className="stack dream-create">
        <div className="row dream-stepper">
          {[1, 2, 3].map((value) => <Pill key={value} tone={step === value ? "agent" : "neutral"}>{value} · {(value === 1 ? uiText("Evidence") : (value === 2 ? uiText("Guidance") : uiText("Review")))}</Pill>)}
        </div>
        {step === 1 && <>
          <SelectField label={uiText("Source memory store")} value={memoryStoreId} onChange={(event) => setMemoryStoreId(event.target.value)} disabled={!!initialStoreId}>
            <option value="">{uiText("Select a memory store…")}</option>
            {(stores.data?.data ?? []).filter((store) => !store.archived_at).map((store) => <option value={store.id} key={store.id}>{store.name} · {store.id}</option>)}
          </SelectField>
          <div className="row" style={{ justifyContent: "space-between" }}>
            <strong>{uiText("Sessions")}</strong>
            <span className="mut">{sessionIds.length}/{cap?.max_sessions ?? 100}</span>
          </div>
          <div className="dream-session-picker">
            {candidates.map((session) => {
              const checked = sessionIds.includes(session.id);
              return <label className="dream-session-option" key={session.id}>
                <input type="checkbox" checked={checked} onChange={() => setSessionIds(checked ? sessionIds.filter((id) => id !== session.id) : [...sessionIds, session.id].slice(0, cap?.max_sessions ?? 100))} />
                <span><strong>{session.title || session.id}</strong><span className="mono mut">{session.id}</span></span>
                <span className="mut">{formatDateTime(session.updated_at, app.locale)}</span>
              </label>;
            })}
            {!sessions.isLoading && candidates.length === 0 && <div className="mut">{uiText("No eligible idle sessions. Running, archived, and Dream-generated sessions are excluded.")}</div>}
          </div>
        </>}
        {step === 2 && <>
          <SelectField label={uiText("Model")} value={selectedModel} onChange={(event) => setModel(event.target.value)}>
            {models.map((id) => <option value={id} key={id}>{id}</option>)}
          </SelectField>
          {models.length === 0 && <div className="err">{uiText("No Dream-compatible model is active. Connect a supported Anthropic model before starting.")}</div>}
          <TextAreaField
            label={uiText("Synthesis guidance (optional)")}
            rows={9}
            value={instructions}
            onChange={(event) => setInstructions(event.target.value)}
            hint={uiText("{value0}/{value1} · {value2}", { values: { value0: instructions.length, value1: cap?.max_instructions_chars ?? 4096, value2: uiText("High-level curation guidance; it cannot widen Dream permissions.") } })}
          />
        </>}
        {step === 3 && <div className="stack">
          <div className="dream-review-grid">
            <span className="mut">{uiText("Source")}</span><strong>{selectedStore?.name ?? memoryStoreId}</strong>
            <span className="mut">{uiText("Sessions")}</span><strong>{selectedSessions.length}</strong>
            <span className="mut">{uiText("Model")}</span><code>{selectedModel}</code>
            <span className="mut">{uiText("Output")}</span><strong>{uiText("A new independent Memory Store")}</strong>
          </div>
          <InlineNotice tone="warning">{uiText("Dream is asynchronous and incurs model usage. It never changes the source store; review the output before attaching it to an Agent.")}</InlineNotice>
        </div>}
        {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
      </div>
    </Modal>
  );
}
