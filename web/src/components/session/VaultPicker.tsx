// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Chooses which Vaults a Session may draw credentials from, by reference; the Vault owner
// @formal reason: still admits every use. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useId } from "react";
import { CheckPicker } from "@awaken/ui/core";
import { useQuery } from "@tanstack/react-query";
import { api, ws } from "../../lib/api/client";
import type { Page, Vault } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
export default function VaultPicker({ selected, onChange }: { selected: string[]; onChange: (ids: string[]) => void }) {
  useTranslationUpdates();
  const app = useApp(); const hintId = useId();
  const vaults = useQuery({ queryKey: ["vaults", app.workspaceId], queryFn: () => api.get<Page<Vault>>(ws("/v1/vaults")) });
  return <fieldset className="ui-field" aria-describedby={hintId} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}>
    <legend>{uiText("Runtime Secret Vaults for this Session")}</legend>
    <span id={hintId} className="mut">{uiText("Vault order selects the first matching MCP account. Review overlapping accounts before running.")}</span>
    <CheckPicker selected={selected} onChange={onChange} options={(vaults.data?.data ?? []).filter((v) => !v.archived_at).map((v) => ({
      id: v.id,
      label: <>{v.display_name || v.id}<span className="sr-only"> · {uiText("Runtime Secret Vaults for this Session")}</span></>,
      description: <small className="mono mut">{v.id}</small>,
    }))}
      empty={vaults.isPending ? null : uiText("No Runtime Secret Vaults are available.")} />
    {vaults.error instanceof Error && <ApiProblemNotice error={vaults.error} />}
  </fieldset>;
}
