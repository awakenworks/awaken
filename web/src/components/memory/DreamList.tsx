// @formal surface requirement=product.dream.dream_job
// @formal reason: Dream list routing and query state project the durable job API into the browser.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Plus } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, SegmentedControl as Segmented } from "@awaken/ui/core";
import { useInfiniteQuery } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import type { DreamPage, DreamStatus } from "../../lib/api/types";
import { api, ws } from "../../lib/api/client";
import { dreamMemoryStoreId, dreamSessionIds } from "../../lib/dreams";
import { useApp } from "../../lib/app-state";
import { EmptyState, Pill, SkeletonRows, TechnicalId, TextField } from "../ui";
import DreamCreateModal from "./DreamCreateModal";
import { dateTimeLabel, identifierLabel, statusLabel } from "../../lib/presentation";
import { dreamDetailPath } from "../../lib/navigation/paths";

export function DreamStatusPill({ status }: { status: DreamStatus }) {
  useTranslationUpdates();
  const app = useApp();
  const tone = status === "completed" ? "ok" : status === "failed" ? "danger" : status === "canceled" ? "neutral" : status === "running" ? "agent" : "info";
  return <Pill tone={tone} dot={status === "running"}>{statusLabel(status, app.locale)}</Pill>;
}

export default function DreamList({ storeId }: { storeId?: string }) {
  useTranslationUpdates();
  const app = useApp();
  const { ws: wsId = "default" } = useParams();
  const [search, setSearch] = useSearchParams();
  const filter = search.get("dream_status") === "active" ? "active" : search.get("dream_status") === "failed" ? "failed" : "all";
  const archived = search.get("dream_archived") === "1";
  const createdAfter = search.get("dream_after") ?? "";
  const createdBefore = search.get("dream_before") ?? "";
  const invalidDates = [createdAfter, createdBefore].some(value => value && !Number.isFinite(new Date(value).valueOf()));
  const update = (key: string, value: string) => setSearch(current => {
    const next = new URLSearchParams(current);
    if (value) next.set(key, value); else next.delete(key);
    return next;
  });
  const [creating, setCreating] = useState(false);
  const queryParams = (page: string | null) => {
    const params = new URLSearchParams({ limit: "25", include_archived: String(archived) });
    if (filter === "active") { params.append("statuses", "pending"); params.append("statuses", "running"); }
    if (filter === "failed") params.append("statuses", "failed");
    if (createdAfter) params.set("created_at[gt]", new Date(createdAfter).toISOString());
    if (createdBefore) params.set("created_at[lt]", new Date(createdBefore).toISOString());
    if (page) params.set("page", page);
    return params;
  };
  const dreams = useInfiniteQuery({
    queryKey: ["dreams", app.workspaceId, filter, archived, createdAfter, createdBefore],
    initialPageParam: null as string | null,
    enabled: !invalidDates,
    queryFn: ({ pageParam }) => api.get<DreamPage>(ws(`/v1/dreams?${queryParams(pageParam)}`)),
    getNextPageParam: (lastPage) => lastPage.next_page ?? undefined,
    refetchInterval: (query) => query.state.data?.pages.some((page) => page.data.some((dream) => dream.status === "pending" || dream.status === "running")) ? 3_000 : 30_000,
  });
  const rows = (dreams.data?.pages.flatMap((page) => page.data) ?? []).filter((dream) => !storeId
    || dreamMemoryStoreId(dream) === storeId
    || dream.outputs.some((output) => output.memory_store_id === storeId));
  return <div className="stack">
    <div className="row" style={{ justifyContent: "space-between" }}>
      <span className="row">
        <Segmented value={filter} onChange={(value) => update("dream_status", value === "all" ? "" : value)} options={[
          { value: "all", label: uiText("All") },
          { value: "active", label: uiText("Active") },
          { value: "failed", label: uiText("Failed") },
        ]} />
        <label className="row mut"><input type="checkbox" checked={archived} onChange={(event) => update("dream_archived", event.target.checked ? "1" : "")} />{uiText("Archived")}</label>
      </span>
      <Button variant="primary" onClick={() => setCreating(true)}><Plus /> {uiText("Start Dream")}</Button>
    </div>
    <div className="row dream-date-filters">
      <TextField type="datetime-local" label={uiText("Created after")} value={createdAfter} onChange={(event) => update("dream_after", event.target.value)} />
      <TextField type="datetime-local" label={uiText("Created before")} value={createdBefore} onChange={(event) => update("dream_before", event.target.value)} />
      {(createdAfter || createdBefore) && <Button onClick={() => setSearch(current => {
        const next = new URLSearchParams(current); next.delete("dream_after"); next.delete("dream_before"); return next;
      })}>{uiText("Clear dates")}</Button>}
    </div>
    {invalidDates && <InlineNotice tone="warning">{uiText("Choose valid dates to filter Dreams.")}</InlineNotice>}
    <Card className="responsive-table-card" style={{ padding: 0, overflow: "hidden" }}>
      <div className="grid-scroll"><table className="ui-data-grid__table">
        <thead><tr><th><UiText message="Dream" /></th><th>{uiText("Status")}</th><th>{uiText("Source")}</th><th>{uiText("Sessions")}</th><th>{uiText("Model")}</th><th>{uiText("Created")}</th><th>{uiText("Output")}</th></tr></thead>
        {(dreams.isLoading ? <SkeletonRows rows={4} cols={7} /> : <tbody>
          {rows.map((dream) => <tr key={dream.id}>
            <td data-label="Dream"><Link to={dreamDetailPath(wsId, dream.id, search)}><strong>{uiText("Dream run")}</strong></Link><TechnicalId value={dream.id} /></td>
            <td data-label={uiText("Status")}><DreamStatusPill status={dream.status} /></td>
            <td data-label={uiText("Source")}>{(dreamMemoryStoreId(dream) ? <>{uiText("Memory Store")}<TechnicalId value={dreamMemoryStoreId(dream)!} /></> : "—")}</td>
            <td data-label={uiText("Sessions")}>{dreamSessionIds(dream).length}</td>
            <td data-label={uiText("Model")}>{identifierLabel(dream.model.id)}</td>
            <td data-label={uiText("Created")} className="mut">{dateTimeLabel(dream.created_at, app.locale)}</td>
            <td data-label={uiText("Output")}>{(dream.outputs[0]?.memory_store_id ? <>{uiText("Memory Store")}<TechnicalId value={dream.outputs[0].memory_store_id} /></> : "—")}</td>
          </tr>)}
          {!invalidDates && !dreams.error && rows.length === 0 && <tr><td colSpan={7}><EmptyState title={uiText("No Dreams yet")} hint={uiText("Start one from reviewed Sessions and a source Memory Store.")}/></td></tr>}
        </tbody>)}
      </table></div>
    </Card>
    {dreams.hasNextPage && <div className="row" style={{ justifyContent: "center" }}>
      <Button disabled={dreams.isFetchingNextPage} onClick={() => dreams.fetchNextPage()}>
        {(dreams.isFetchingNextPage ? uiText("Loading…") : uiText("Load more"))}
      </Button>
    </div>}
    {dreams.error instanceof Error && <ApiProblemNotice intent="read" error={dreams.error} actions={<Button onClick={() => void dreams.refetch()}>{uiText("Try again")}</Button>} />}
    {creating && <DreamCreateModal initialStoreId={storeId} onClose={() => setCreating(false)} />}
  </div>;
}
