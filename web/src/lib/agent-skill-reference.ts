import { exactSkillVersion } from "./skill-bundle";

/** The one browser projection of a Skill binding's stable owner identity. */
export function skillReferenceId(value: unknown): string {
  if (typeof value === "string") return value;
  if (!value || typeof value !== "object" || Array.isArray(value)) return "";
  const reference = value as Record<string, unknown>;
  if (typeof reference.skill_id === "string") return reference.skill_id;
  return typeof reference.id === "string" ? reference.id : "";
}

export function skillReferenceVersion(value: unknown): string {
  if (!value || typeof value !== "object" || Array.isArray(value)) return "";
  const version = (value as Record<string, unknown>).version;
  return typeof version === "string" ? version : "";
}

/** Explicit edits serialize the backend's one typed binding shape. Replacing
 * the owner cannot retain a competing legacy `id` alongside `skill_id`. */
export function updateSkillReference(value: unknown, patch: { id?: string; version?: string }) {
  const old = value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
  return {
    type: patch.id === undefined && old.type === "anthropic" ? "anthropic" as const : "custom" as const,
    skill_id: patch.id ?? skillReferenceId(value),
    version: patch.version ?? (skillReferenceVersion(value) || "latest"),
  };
}

export function skillTestIntent(query: URLSearchParams) {
  const id = query.get("skill")?.trim();
  if (!id) return {};
  try { return { binding: updateSkillReference(undefined, { id, version: exactSkillVersion(query.get("skill_version")) }) }; }
  catch { return { error: "Choose an exact saved Skill version before testing." }; }
}
