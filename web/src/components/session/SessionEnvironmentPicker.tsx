import { Button, InlineNotice, SelectField } from "@awaken/ui/core";
import type { Environment } from "../../lib/api/types";
import { DEFAULT_ENVIRONMENT_ID } from "../../lib/api/client";
import { environmentNeedsPackages, sessionEnvironmentAvailable, useDefaultEnvironment } from "../../lib/session-environments";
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
  const defaultEnv = useDefaultEnvironment();
  const defaultEnvironmentId = defaultEnv.data?.environment_id ?? DEFAULT_ENVIRONMENT_ID;
  const available = sessionEnvironmentAvailable(value, environments, defaultEnvironmentId);
  const activeEnvironments = environments?.filter((environment) => !environment.archived_at) ?? [];
  const selected = environments?.find((environment) => environment.id === value);
  return <div className="ui-stack">
    {onManage ? <div className="row"><Button variant="ghost" onClick={onManage}>{uiText("Manage")} · {uiText("Environment")}</Button></div> : null}
    <SelectField label={label ?? uiText("Environment")} value={value} disabled={disabled} onChange={(event) => onChange(event.target.value)}>
      {!environments ? <option value={defaultEnvironmentId}>{uiText("Default")}</option> : null}
      {!available ? <option value={value} disabled>{uiText("Selected Environment unavailable")}</option> : null}
      {activeEnvironments.map((environment) => {
        const display = entityDisplayName(environment.name, identifierLabel(environment.id));
        const suffix = environment.id === defaultEnvironmentId ? ` (${uiText("Default")})` : "";
        return <option key={environment.id} value={environment.id}>{`${display}${suffix}`}</option>;
      })}
    </SelectField>
    {!available ? <InlineNotice tone="warning">{uiText("Choose an available Environment before starting a new Session.")}</InlineNotice> : null}
    {error ? <ApiProblemNotice error={error} tone="warning" actions={onRetry ? <Button onClick={onRetry}>{uiText("Retry")}</Button> : undefined} /> : null}
    {environmentNeedsPackages(selected) ? <InlineNotice tone="info">{uiText("This Environment requires package installation. Use it only with a package-capable Environment provider.")}</InlineNotice> : null}
  </div>;
}
