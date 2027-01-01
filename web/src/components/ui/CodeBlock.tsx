// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Offline syntax-highlighted read-only code block backed by @awaken/ui CSS tokens.
import { Fragment, useMemo, type ReactNode } from "react";
import { CopyButton } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { tokenizeCodeLines, type CodeLanguage } from "../../lib/code-highlight";

const LANGUAGE_BADGES: Record<CodeLanguage, string> = {
  ts: "TS",
  tsx: "TSX",
  js: "JS",
  bash: "BASH",
  dotenv: ".ENV",
  json: "JSON",
  rust: "RUST",
  markdown: "MD",
  plain: "TEXT",
};

export interface CodeBlockProps {
  readonly code: string;
  readonly language?: CodeLanguage;
  readonly ariaLabel?: string;
  readonly title?: ReactNode;
  readonly copyLabel?: string;
  readonly highlightLines?: readonly number[];
  readonly highlightCaption?: string;
  readonly showLineNumbers?: boolean;
  readonly className?: string;
}

/** Offline, light/dark token-driven code block with optional line highlights and copy control. */
export function CodeBlock({
  code,
  language = "plain",
  ariaLabel,
  title,
  copyLabel,
  highlightLines,
  highlightCaption,
  showLineNumbers = false,
  className = "",
}: CodeBlockProps) {
  useTranslationUpdates();
  const safeCode = typeof code === "string" ? code : "";
  const lines = useMemo(() => tokenizeCodeLines(safeCode, language), [safeCode, language]);
  const highlighted = useMemo(() => new Set(highlightLines ?? []), [highlightLines]);
  const hasHeader = Boolean(title || copyLabel || highlightCaption || language !== "plain");
  const showNumbers = showLineNumbers || lines.length >= 4;

  return (
    <div className={`aw-code-block ${className}`.trim()}>
      {hasHeader ? (
        <div className="aw-code-block__bar">
          <div className="row" style={{ gap: 8, minWidth: 0, flexWrap: "wrap" }}>
            {title ? <span className="aw-code-block__title">{title}</span> : null}
            {language !== "plain" ? (
              <span className="aw-code-block__lang">{LANGUAGE_BADGES[language]}</span>
            ) : null}
            {highlightCaption && highlighted.size > 0 ? (
              <span className="aw-code-block__legend" data-highlighted-count={highlighted.size}>
                {highlightCaption}
              </span>
            ) : null}
          </div>
          {copyLabel ? (
            <CopyButton
              value={safeCode}
              label={copyLabel}
              copiedLabel={uiText("Copied")}
            />
          ) : null}
        </div>
      ) : null}
      <pre
        className="code-block aw-code-block__pre"
        dir="ltr"
        tabIndex={0}
        role="region"
        aria-label={ariaLabel ?? (typeof title === "string" ? title : uiText("Code example"))}
      >
        <code>
          {lines.map((tokens, index) => {
            const lineNumber = index + 1;
            const isHighlighted = highlighted.has(lineNumber);
            return (
              <Fragment key={lineNumber}>
                <span
                  className="aw-code-line"
                  data-line={lineNumber}
                  data-highlighted={isHighlighted ? "true" : undefined}
                >
                  {showNumbers ? (
                    <span className="aw-code-line__num" aria-hidden="true" data-line-num={lineNumber} />
                  ) : null}
                  <span className="aw-code-line__content">
                    {tokens.map((token, tokenIndex) =>
                      token.kind === "plain" ? (
                        token.text
                      ) : (
                        <span key={tokenIndex} className={`aw-tok aw-tok--${token.kind}`}>
                          {token.text}
                        </span>
                      ),
                    )}
                  </span>
                </span>
                {index < lines.length - 1 ? "\n" : null}
              </Fragment>
            );
          })}
        </code>
      </pre>
    </div>
  );
}
