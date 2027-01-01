// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Session file queries project resource state; storage durability remains external.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Button, Card } from "@awaken/ui/core";
// Associated inputs belong to the conversation's sole SessionInputs controller.
// This view projects files the agent PRODUCED under `outputs/`
// (`GET /v1/files?scope_id=<session>`, downloadable via the content endpoint). Both are
// pure projections of backend truth; polling the artifacts list also flushes the
// session's memory write-back (a backend side effect of the reverse channel).

import { useQuery } from "@tanstack/react-query";
import { EmptyState } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useToast } from "../ui/Toast";
import { api, filesQuery, ws } from "../../lib/api/client";
import type {
  FileArtifact,
} from "../../lib/api/types";

export default function SessionFiles({
  sid,
}: {
  sid: string;
}) {
  useTranslationUpdates();
  const toast = useToast();
  const filesPath = ws("/v1/files");
  const artifactsPath = `${filesPath}?scope_id=${encodeURIComponent(sid)}`;

  const artifacts = useQuery({
    ...filesQuery(artifactsPath),
    // scope_id must be the raw session id (the backend keys artifacts by it).
    retry: false,
    refetchInterval: 15_000,
  });

  const files = artifacts.data ?? [];
  const observation = artifacts;
  if (observation.error instanceof Error) return <ApiProblemNotice error={observation.error}
    actions={<Button onClick={() => void observation.refetch()}>{uiText("Retry")}</Button>} />;
  if (observation.isLoading) return <p className="mut">{uiText("Loading…")}</p>;
  const download = (f: FileArtifact) =>
    api.download(`${filesPath}/${encodeURIComponent(f.id)}/content`, f.filename).catch((e) =>
      toast.err(e instanceof Error ? e : "download failed"),
    );

  return (
    <Card style={{ marginTop: 10, display: "flex", flexDirection: "column", gap: 16 }}>
      <div>
        <h2 style={{ fontSize: 12, textTransform: "uppercase", letterSpacing: ".06em", color: "var(--fg3)" }}>
          {uiText("Session artifacts")}
        </h2>
        <p className="hint">{uiText("Files produced by this Session appear here for review and download.")}</p>
        {(files.length === 0 ? (
          <EmptyState
            title={uiText("No artifacts yet.")}
            hint={uiText("Files created by the Agent will appear here after the run saves them.")}
          />
        ) : (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            {files.map((f) => (
              <div key={f.id} className="row" style={{ justifyContent: "space-between", gap: 8 }}>
                <code style={{ fontSize: 12 }}>{f.filename}</code>
                <Button variant="ghost" style={{ height: 24 }} disabled={f.downloadable === false} onClick={() => download(f)}>
                  ↓ {uiText("download")}
                </Button>
              </div>
            ))}
          </div>
        ))}
      </div>
    </Card>
  );
}
