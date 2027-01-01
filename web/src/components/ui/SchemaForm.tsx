// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The localized SchemaForm is a visual adapter over the shared renderer; browser
// @formal reason: validation and human-authored values remain a console workflow boundary.
import { text as uiText, textForLocale, useTranslationUpdates } from "../../i18n";
import {
  type JsonSchema,
  SchemaForm as SharedSchemaForm,
  type SchemaFormProps as SharedSchemaFormProps,
  stringControlForSchema,
} from "@awaken/ui/core";
import { useMemo } from "react";
import { useApp, type Locale } from "../../lib/app-state";

export type { JsonSchema };
export { stringControlForSchema };

export type SchemaFormProps = Omit<SharedSchemaFormProps, "classes" | "labels">;



const SCHEMA_FIELDS: Record<string, string> = {
  "agent_id": "Agent ID",
  "system_prompt": "System prompt",
  "threshold": "Threshold",
  "keep_last": "Keep last",
  "max_tokens": "Max tokens",
  "trigger_ratio": "Trigger ratio",
  "prefetch_ratio": "Prefetch ratio",
  "prompt": "Prompt",
  "binding_id": "Binding ID",
  "recall_enabled": "Recall enabled",
  "extraction_enabled": "Extraction enabled",
  "max_chars_per_memory": "Max chars per memory",
  "max_total_chars": "Max total chars",
  "max_memories": "Max memories",
  "relevance_threshold": "Relevance threshold",
  "extractor_agent_id": "Extractor agent ID",
  "extractor_system_prompt": "Extractor system prompt",
  "extraction_task_prompt": "Extraction task prompt",
  "selector_agent_id": "Selector agent ID",
  "selector_system_prompt": "Selector system prompt",
  "tools": "Tools"
};

export function localizeSchema(schema: JsonSchema, locale: Locale): JsonSchema {
  if (locale === "en") return schema;
  const translate = (value: unknown, property?: string): unknown => {
    if (Array.isArray(value)) return value.map(entry => translate(entry));
    if (!value || typeof value !== "object") return value;
    const translated = { ...value } as Record<string, unknown>;
    for (const [key, entry] of Object.entries(translated)) {
      if ((key === "title" || key === "description") && typeof entry === "string") {
        translated[key] = textForLocale(locale, entry);
      } else if (["properties", "patternProperties", "$defs", "definitions", "dependentSchemas"].includes(key)
        && entry && typeof entry === "object" && !Array.isArray(entry)) {
        translated[key] = Object.fromEntries(Object.entries(entry)
          .map(([name, child]) => [name, translate(child, key === "properties" ? name : undefined)]));
      } else if (["items", "prefixItems", "allOf", "anyOf", "oneOf", "not", "if", "then", "else",
        "contains", "additionalProperties", "unevaluatedProperties", "unevaluatedItems", "propertyNames", "contentSchema"].includes(key)) {
        translated[key] = translate(entry);
      }
      // Everything else is a constraint or authored data (default/const/enum/
      // examples included), never another schema to search for display copy.
    }
    if (property && SCHEMA_FIELDS[property] && !("title" in translated)) {
      translated.title = textForLocale(locale, SCHEMA_FIELDS[property]);
    }
    return translated;
  };
  return translate(schema) as JsonSchema;
}

/** Awaken visual/copy adapter over the shared JSON Schema renderer. */
export function SchemaForm(props: SchemaFormProps) {
  useTranslationUpdates();
  const app = useApp();
  const schema = useMemo(() => localizeSchema(props.schema, app.locale), [props.schema, app.locale]);
  return (
    <SharedSchemaForm
      {...props}
      schema={schema}
      labels={{
        addItem: uiText("+ add"),
        invalidJson: uiText("invalid JSON — not saved"),
        invalidType: uiText("Enter a JSON value of the required type."),
        removeItem: uiText("Remove item"),
      }}
    />
  );
}
