// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: Secret entry is a plaintext browser boundary; masking is not proof of custody or
// @formal reason: isolation.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import {
  SecretField as SharedSecretField,
  type SecretIntent,
  type SecretMode,
} from "@awaken/ui/core";

export type { SecretIntent, SecretMode };

/** Product copy adapter. The shared field owns the write-only draft and modes. */
export function SecretField(props: {
  readonly label: string;
  readonly hasStored: boolean;
  readonly onChange: (intent: SecretIntent) => void;
  readonly placeholder?: string;
}) {
  useTranslationUpdates();
  return <SharedSecretField {...props} labels={{
    modeLabel: uiText("Secret update mode"),
    keep: uiText("Keep"),
    replace: uiText("Replace"),
    clear: uiText("Clear"),
    placeholder: uiText("enter new secret…"),
    kept: uiText("Stored secret unchanged."),
    cleared: uiText("Stored secret will be removed."),
  }} />;
}
