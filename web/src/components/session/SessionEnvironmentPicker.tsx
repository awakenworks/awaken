import { Button, InlineNotice, SelectField } from "@awaken/ui";
import type { Environment } from "../../lib/api/types";
import { BUILTIN_LOCAL_ENVIRONMENT_ID } from "../../lib/api/client";
import { environmentNeedsPackages, sessionEnvironmentAvailable } from "../../lib/session-environments";
import { entityDisplayName, identifierLabel } from "../../lib/presentation";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";

/** One product selector over the Environment authority. It neither provisions
 * an Environment nor silently replaces a missing/archived selection. */
export default function SessionEnvironmentPicker({ value, onChange, environments, disabled, label,
  error, onRetry, onManage }: {
  value: string;
  onChange: (value: string) => void;
  environments?: readonly Environment[];
  disabled?: boolean;
  label?: string;
  error?: Error | null;
  onRetry?: () => void;
  onManage?: () => void;
}) {
  useTranslationUpdates();
  const available = sessionEnvironmentAvailable(value, environments);
  const selected = environments?.find((environment) => environment.id === value);
  return <div className="ui-stack">
    {onManage ? <div className="row"><Button variant="ghost" onClick={onManage}>{uiText("Manage")} · {uiText("Environment")}</Button></div> : null}
    <SelectField label={label ?? uiText("Environment")} value={value} disabled={disabled} onChange={(event) => onChange(event.target.value)}>
      <option value={BUILTIN_LOCAL_ENVIRONMENT_ID}>{uiText("Local Environment")}</option>
      {!available ? <option value={value} disabled>{uiText("Selected Environment unavailable")}</option> : null}
      {environments?.filter((environment) => environment.id !== BUILTIN_LOCAL_ENVIRONMENT_ID && !environment.archived_at)
        .map((environment) => <option key={environment.id} value={environment.id}>{entityDisplayName(environment.name, identifierLabel(environment.id))}</option>)}
    </SelectField>
    {!available ? <InlineNotice tone="warning">{uiText("Choose an available Environment before starting a new Session.")}</InlineNotice> : null}
    {error ? <ApiProblemNotice error={error} tone="warning" actions={onRetry ? <Button onClick={onRetry}>{uiText("Retry")}</Button> : undefined} /> : null}
    {environmentNeedsPackages(selected) ? <InlineNotice tone="info">{uiText("This Environment requires package installation. Use it only with a package-capable Environment provider.")}</InlineNotice> : null}
  </div>;
}
