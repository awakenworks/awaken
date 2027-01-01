// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Per-Session operational control panel wired to canonical /v1/awaken/sessions/{id}
// @formal reason: permission, retention, suspend, and release routes; server owns all enforcement.
import { useEffect, useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Clock, Pause, RotateCcw, Save, ShieldCheck, Trash2, TriangleAlert } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, LoadingState } from "@awaken/ui/core";
import { InlineConfirmButton } from "@awaken/ui/glassbox";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Pill, TextAreaField, TextField, useToast } from "../ui";
import PermissionGuardrailsEditor from "../permissions/PermissionGuardrailsEditor";
import {
  buildSessionPermissionPatch,
  formatDurationHint,
  parseRetentionDraft,
  retentionDraftFromView,
  sessionPermissionDraftFromView,
  validateSessionPermissionDraft,
  type SessionPermissionDraft,
  type SessionPermissionView,
  type SessionRetentionDraft,
  type SessionRetentionView,
  type SessionSuspendResponse,
} from "../../lib/session-controls";
import type { AutoErrorFallback, AutoEvaluationMode } from "../../lib/permission-config";

export default function SessionControlsPanel({
  workspaceId,
  sessionId,
  isTerminal,
}: {
  readonly workspaceId: string;
  readonly sessionId: string;
  readonly isTerminal: boolean;
}) {
  useTranslationUpdates();
  const qc = useQueryClient();
  const toast = useToast();
  const encodedId = encodeURIComponent(sessionId);

  const permQuery = useQuery({
    queryKey: ["session-permission", workspaceId, sessionId],
    queryFn: () => api.get<SessionPermissionView>(ws(`/v1/awaken/sessions/${encodedId}/permission`)),
  });

  const retentionQuery = useQuery({
    queryKey: ["session-retention", workspaceId, sessionId],
    queryFn: () => api.get<SessionRetentionView>(ws(`/v1/awaken/sessions/${encodedId}/retention`)),
  });

  const [permDraft, setPermDraft] = useState<SessionPermissionDraft>(() =>
    sessionPermissionDraftFromView(undefined),
  );
  const [hydratedPermRev, setHydratedPermRev] = useState<number | null>(null);
  useEffect(() => {
    if (permQuery.data && hydratedPermRev !== permQuery.data.revision) {
      setPermDraft(sessionPermissionDraftFromView(permQuery.data));
      setHydratedPermRev(permQuery.data.revision);
    }
  }, [permQuery.data, hydratedPermRev]);

  const [retDraft, setRetDraft] = useState<SessionRetentionDraft>(() =>
    retentionDraftFromView(undefined),
  );
  const [hydratedRet, setHydratedRet] = useState<string>("");
  useEffect(() => {
    if (retentionQuery.data) {
      const sig = JSON.stringify(retentionQuery.data);
      if (sig !== hydratedRet) {
        setRetDraft(retentionDraftFromView(retentionQuery.data));
        setHydratedRet(sig);
      }
    }
  }, [retentionQuery.data, hydratedRet]);

  const [sandboxNotice, setSandboxNotice] = useState<string | null>(null);

  const suspendMutation = useMutation({
    mutationFn: () =>
      api.post<SessionSuspendResponse>(ws(`/v1/awaken/sessions/${encodedId}/suspend`)),
    onSuccess: (res) => {
      const msg = res.checkpoint_id
        ? uiText("Sandbox state: {value0} (checkpoint {value1}).", {
            values: { value0: res.sandbox_state, value1: res.checkpoint_id },
          })
        : uiText("Sandbox state: {value0}.", { values: { value0: res.sandbox_state } });
      setSandboxNotice(msg);
      toast.ok(msg);
      void qc.invalidateQueries({ queryKey: ["session", workspaceId, sessionId] });
    },
    onError: (err) => toast.err(err instanceof Error ? err : "error"),
  });

  const releaseMutation = useMutation({
    mutationFn: () =>
      api.post<Record<string, unknown>>(ws(`/v1/awaken/sessions/${encodedId}/release`)),
    onSuccess: () => {
      const msg = uiText("Active Sandbox compute resources released.");
      setSandboxNotice(msg);
      toast.ok(msg);
      void qc.invalidateQueries({ queryKey: ["session", workspaceId, sessionId] });
    },
    onError: (err) => {
      toast.err(err instanceof Error ? err : "error");
    },
  });

  const saveRetention = useMutation({
    mutationFn: (payload: ReturnType<typeof parseRetentionDraft>["payload"]) =>
      api.patch<SessionRetentionView>(ws(`/v1/awaken/sessions/${encodedId}/retention`), payload),
    onSuccess: (saved) => {
      setRetDraft(retentionDraftFromView(saved));
      setHydratedRet(JSON.stringify(saved));
      toast.ok(uiText("Session retention policy updated."));
      void qc.invalidateQueries({ queryKey: ["session-retention", workspaceId, sessionId] });
    },
    onError: (err) => toast.err(err instanceof Error ? err : "error"),
  });

  const savePermission = useMutation({
    mutationFn: (payload: Record<string, unknown>) =>
      api.patch<SessionPermissionView>(ws(`/v1/awaken/sessions/${encodedId}/permission`), payload),
    onSuccess: (saved) => {
      setPermDraft(sessionPermissionDraftFromView(saved));
      setHydratedPermRev(saved.revision);
      toast.ok(uiText("Session permission overrides saved (revision {value0}).", { values: { value0: saved.revision } }));
      void qc.invalidateQueries({ queryKey: ["session-permission", workspaceId, sessionId] });
    },
    onError: (err) => {
      toast.err(err instanceof Error ? err : "error");
    },
  });

  const permErrors = useMemo(() => validateSessionPermissionDraft(permDraft), [permDraft]);
  const retentionParsed = useMemo(() => parseRetentionDraft(retDraft), [retDraft]);

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 14, paddingBottom: 24 }}>
      {isTerminal ? (
        <InlineNotice tone="info" icon={<TriangleAlert />}>
          <span>{uiText("This Session is terminal or archived. Permission and compute mutations are locked.")}</span>
        </InlineNotice>
      ) : null}

      {/* 1. Sandbox Compute Controls */}
      <Card>
        <h2 className="section-title">{uiText("Sandbox compute")}</h2>
        <p className="hint">
          {uiText("Hibernate idle Sandbox compute while keeping the Session resumable, or release active compute resources.")}
        </p>
        <div className="row" style={{ gap: 8, marginTop: 10, flexWrap: "wrap" }}>
          <Button
            variant="ghost"
            disabled={isTerminal || suspendMutation.isPending}
            onClick={() => suspendMutation.mutate()}
          >
            <Pause size={14} aria-hidden="true" />
            {suspendMutation.isPending ? uiText("Hibernating…") : uiText("Hibernate Sandbox")}
          </Button>
          <InlineConfirmButton
            variant="ghost"
            confirmVariant="danger"
            icon={<Trash2 size={14} aria-hidden="true" />}
            label={uiText("Release compute")}
            confirmLabel={uiText("Confirm release compute")}
            loading={releaseMutation.isPending}
            loadingLabel={uiText("Releasing…")}
            disabled={isTerminal}
            onConfirm={() => { releaseMutation.mutate(); }}
          />
        </div>
        {sandboxNotice ? (
          <InlineNotice tone="info" style={{ marginTop: 10 }}>
            <span>{sandboxNotice}</span>
          </InlineNotice>
        ) : null}
        {suspendMutation.error ? <div style={{ marginTop: 8 }}><ApiProblemNotice error={suspendMutation.error} /></div> : null}
        {releaseMutation.error ? <div style={{ marginTop: 8 }}><ApiProblemNotice error={releaseMutation.error} /></div> : null}
      </Card>

      {/* 2. Session Retention Policy */}
      <Card>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
          <h2 className="section-title" style={{ display: "flex", alignItems: "center", gap: 6, margin: 0 }}>
            <Clock size={15} aria-hidden="true" />
            {uiText("Retention & idle lifecycle")}
          </h2>
          {retentionQuery.data ? (
            <Pill tone="neutral">
              {uiText("Effective suspend")}: {formatDurationHint(retentionQuery.data.effective_idle_suspend_after_secs)}
            </Pill>
          ) : null}
        </div>
        {retentionQuery.isLoading ? (
          <LoadingState label={uiText("Loading retention policy…")} />
        ) : retentionQuery.error ? (
          <ApiProblemNotice error={retentionQuery.error} />
        ) : (
          <>
            <p className="hint" style={{ marginTop: 6 }}>
              {uiText("Inherited Environment idle mode: {value0} ({value1}). Leave a field blank to inherit defaults.", {
                values: {
                  value0: retentionQuery.data?.inherited_environment_idle_mode ?? "unknown",
                  value1: formatDurationHint(retentionQuery.data?.inherited_environment_idle_suspend_after_secs),
                },
              })}
            </p>
            <div className="row" style={{ gap: 10, flexWrap: "wrap", marginTop: 10, alignItems: "flex-end" }}>
              <TextField
                label={uiText("Idle suspend (secs)")}
                hint={formatDurationHint(retentionParsed.payload.idle_suspend_after_secs)}
                placeholder={uiText("Inherit")}
                mono
                value={retDraft.idle_suspend_after_secs}
                onChange={(event) => setRetDraft((prev) => ({ ...prev, idle_suspend_after_secs: event.target.value }))}
              />
              <TextField
                label={uiText("Auto-archive idle (secs)")}
                hint={formatDurationHint(retentionParsed.payload.idle_archive_after_secs)}
                placeholder={uiText("Disabled")}
                mono
                value={retDraft.idle_archive_after_secs}
                onChange={(event) => setRetDraft((prev) => ({ ...prev, idle_archive_after_secs: event.target.value }))}
              />
              <TextField
                label={uiText("Auto-delete archived (secs)")}
                hint={formatDurationHint(retentionParsed.payload.archived_delete_after_secs)}
                placeholder={uiText("Disabled")}
                mono
                value={retDraft.archived_delete_after_secs}
                onChange={(event) => setRetDraft((prev) => ({ ...prev, archived_delete_after_secs: event.target.value }))}
              />
            </div>
            {retentionParsed.errors.length > 0 ? (
              <InlineNotice tone="warning" icon={<TriangleAlert />} style={{ marginTop: 8 }}>
                <span>{retentionParsed.errors[0]}</span>
              </InlineNotice>
            ) : null}
            {saveRetention.error ? <div style={{ marginTop: 8 }}><ApiProblemNotice error={saveRetention.error} /></div> : null}
            <div className="row" style={{ gap: 8, marginTop: 10 }}>
              <Button
                variant="primary"
                disabled={isTerminal || retentionParsed.errors.length > 0 || saveRetention.isPending}
                onClick={() => saveRetention.mutate(retentionParsed.payload)}
              >
                <Save size={14} aria-hidden="true" />
                {saveRetention.isPending ? uiText("Saving…") : uiText("Save retention")}
              </Button>
              <Button
                variant="ghost"
                disabled={isTerminal || saveRetention.isPending}
                onClick={() =>
                  setRetDraft({
                    idle_suspend_after_secs: "",
                    idle_archive_after_secs: "",
                    archived_delete_after_secs: "",
                  })
                }
              >
                <RotateCcw size={14} aria-hidden="true" /> {uiText("Clear overrides")}
              </Button>
            </div>
          </>
        )}
      </Card>

      {/* 3. Per-Session Permission Overrides */}
      <Card>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
          <h2 className="section-title" style={{ display: "flex", alignItems: "center", gap: 6, margin: 0 }}>
            <ShieldCheck size={15} aria-hidden="true" />
            {uiText("Per-Session permission overrides")}
          </h2>
          {permQuery.data ? (
            <Pill tone="neutral">
              {uiText("Revision {value0}", { values: { value0: permQuery.data.revision } })}
            </Pill>
          ) : null}
        </div>
        {permQuery.isLoading ? (
          <LoadingState label={uiText("Loading Session permissions…")} />
        ) : permQuery.error ? (
          <ApiProblemNotice error={permQuery.error} />
        ) : (
          <>
            <p className="hint" style={{ marginTop: 6 }}>
              {uiText("Bounded by Workspace policy: narrowing overrides always work; switching to a wider mode requires Workspace allowlisting.")}
            </p>
            <div className="row" style={{ gap: 10, flexWrap: "wrap", marginTop: 10 }}>
              <label className="ui-field">
                <span>{uiText("Mode override")}</span>
                <select
                  className="ui-input"
                  disabled={isTerminal}
                  value={permDraft.mode}
                  onChange={(event) =>
                    setPermDraft((prev) => ({ ...prev, mode: event.target.value as "" | AutoEvaluationMode }))
                  }
                >
                  <option value="">{uiText("Inherit Workspace mode")}</option>
                  <option value="observing_only">{uiText("observing_only (read-only auto)")}</option>
                  <option value="disabled">{uiText("disabled (fail-closed)")}</option>
                  <option value="hybrid">{uiText("hybrid (if allowlisted)")}</option>
                  <option value="llm">{uiText("llm (if allowlisted)")}</option>
                  <option value="system_one">{uiText("system_one (if allowlisted)")}</option>
                </select>
              </label>
              <label className="ui-field">
                <span>{uiText("Error fallback override")}</span>
                <select
                  className="ui-input"
                  disabled={isTerminal}
                  value={permDraft.on_error}
                  onChange={(event) =>
                    setPermDraft((prev) => ({ ...prev, on_error: event.target.value as "" | AutoErrorFallback }))
                  }
                >
                  <option value="">{uiText("Inherit Workspace fallback")}</option>
                  <option value="indeterminate">{uiText("Ask human (indeterminate)")}</option>
                  <option value="deny">{uiText("Deny immediately (strict)")}</option>
                </select>
              </label>
            </div>
            <TextAreaField
              label={uiText("Session guidance (appended after Workspace guidance)")}
              rows={2}
              placeholder={uiText("e.g. Only edit files inside docs/ during this Session.")}
              value={permDraft.guidance}
              onChange={(event) => setPermDraft((prev) => ({ ...prev, guidance: event.target.value }))}
            />
            <PermissionGuardrailsEditor
              checks={permDraft.checks}
              onChange={(checks) => setPermDraft((prev) => ({ ...prev, checks }))}
            />
            {permErrors.length > 0 ? (
              <InlineNotice tone="warning" icon={<TriangleAlert />} style={{ marginTop: 10 }}>
                <span>{permErrors[0]}</span>
              </InlineNotice>
            ) : null}
            {savePermission.error ? <div style={{ marginTop: 10 }}><ApiProblemNotice error={savePermission.error} /></div> : null}
            <div className="row" style={{ gap: 8, marginTop: 12 }}>
              <Button
                variant="primary"
                disabled={isTerminal || permErrors.length > 0 || savePermission.isPending}
                onClick={() => savePermission.mutate(buildSessionPermissionPatch(permDraft))}
              >
                <Save size={14} aria-hidden="true" />
                {savePermission.isPending ? uiText("Saving…") : uiText("Save overrides")}
              </Button>
              <InlineConfirmButton
                variant="ghost"
                confirmVariant="danger"
                icon={<RotateCcw size={14} aria-hidden="true" />}
                label={uiText("Reset overrides")}
                confirmLabel={uiText("Confirm reset to Workspace default")}
                loading={savePermission.isPending}
                disabled={isTerminal}
                onConfirm={() => { savePermission.mutate({ checks: [] }); }}
              />
            </div>
          </>
        )}
      </Card>
    </div>
  );
}
