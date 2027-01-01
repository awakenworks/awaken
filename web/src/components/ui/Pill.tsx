import { StatusPill, type CoreUiTone } from "@awaken/ui/core";
import type { HTMLAttributes } from "react";
import type { Tone } from "./cx";

const TONE: Record<Tone, CoreUiTone> = {
  ok: "success",
  warn: "warning",
  danger: "danger",
  agent: "info",
  neutral: "neutral",
  info: "info",
};

export interface PillProps extends HTMLAttributes<HTMLSpanElement> {
  readonly tone?: Tone;
  readonly dot?: boolean;
}

export function Pill({ tone = "neutral", dot, className, children, ...props }: PillProps) {
  return (
    <StatusPill {...props} tone={TONE[tone]} className={className}>
      {(dot ? <span className="dot" /> : null)}
      {children}
    </StatusPill>
  );
}
