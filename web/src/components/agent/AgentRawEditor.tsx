// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: The sole raw Agent view delegates editing buffers to the shared renderer; domain admission stays server-owned.
import { useRef } from "react";
import { Braces } from "@awaken/ui/icons";
import { InlineNotice } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig } from "../../lib/api/types";
import { SchemaForm } from "../ui";

export default function AgentRawEditor({ value, onChange, onValidityChange }: {
  value: AgentConfig; onChange: (value: AgentConfig) => void; onValidityChange: (valid: boolean) => void;
}) {
  useTranslationUpdates();
  const reported = useRef<boolean | undefined>(undefined);
  return <div className="agent-raw-editor">
    <InlineNotice tone="info" icon={<Braces />}>
      {uiText("Lossless Agent object view. Valid edits update the same current draft used by Try, Save draft, Validate, and Publish.")}
    </InlineNotice>
    <SchemaForm presentation="source" schema={{ type: "object", title: uiText("Agent JSON") }} value={value}
      onChange={(next) => onChange(next as AgentConfig)} onValidityChange={(valid) => {
        if (reported.current === valid) return;
        reported.current = valid; onValidityChange(valid);
      }} />
  </div>;
}
