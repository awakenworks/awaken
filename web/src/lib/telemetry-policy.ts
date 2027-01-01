// @formal surface requirement=analytics.observability.projection_only
// @formal reason: Pure client-side ContentCapture lattice projection matching /v1/config/telemetry
// @formal reason: (Off < Structured < Full); the backend remains the binding narrowing authority.

export type ContentCapture = "off" | "structured" | "full";

export interface TelemetryConfigurationView {
  workspace_id: string;
  revision: number;
  /** Workspace narrowing override; null inherits the deployment ceiling. */
  content_capture: ContentCapture | null;
  /** Binding top-layer deployment ceiling. */
  ceiling: ContentCapture;
  /** Effective meet(ceiling, content_capture). */
  effective: ContentCapture;
}

const CAPTURE_RANK: Record<ContentCapture, number> = {
  off: 0,
  structured: 1,
  full: 2,
};

export function isCaptureAllowedUnderCeiling(
  level: ContentCapture,
  ceiling: ContentCapture,
): boolean {
  return CAPTURE_RANK[level] <= CAPTURE_RANK[ceiling];
}

export function effectiveCaptureLevel(
  narrowing: ContentCapture | null,
  ceiling: ContentCapture,
): ContentCapture {
  if (narrowing == null) return ceiling;
  return CAPTURE_RANK[narrowing] <= CAPTURE_RANK[ceiling] ? narrowing : ceiling;
}

export interface ContentCaptureOption {
  readonly level: ContentCapture;
  readonly title: string;
  readonly badge: string;
  readonly recorded: string;
  readonly omitted: string;
}

export const CONTENT_CAPTURE_OPTIONS: readonly ContentCaptureOption[] = [
  {
    level: "off",
    title: "Off (Strict Privacy)",
    badge: "Zero Content",
    recorded: "No telemetry content is captured for Runs in this Workspace.",
    omitted: "Prompts, completions, tool arguments, tool outputs, and content spans.",
  },
  {
    level: "structured",
    title: "Structured Metadata Only",
    badge: "Operational Default",
    recorded: "Span tree, execution timings, latency, status, and token/cost counts.",
    omitted: "Raw prompts, assistant replies, tool arguments, and tool result payloads.",
  },
  {
    level: "full",
    title: "Full Content (PII-Redacted)",
    badge: "Diagnostics & Evals",
    recorded: "Structured metrics plus prompts, replies, and tool payloads scrubbed by the configured redactor.",
    omitted: "Patterns stripped by the deployment's PII redactor prior to persistence.",
  },
];
