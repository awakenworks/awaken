// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The component renders capability gates but cannot itself enforce server authority.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { LoaderCircle } from "@awaken/ui/icons";
import { Button, InlineNotice, Skeleton } from "@awaken/ui/core";
// Presentational wrapper over a GateState: renders a skeleton while loading, the
// a user-facing capability state when absent, an error line on other failures,
// and delegates to `children(data)` when the face is live. Surfaces stay declarative:
//   const g = useGate<Foo>("/v1/foo");
//   return <Gate state={g} endpoint="/v1/foo">{(foo) => <FooView data={foo} />}</Gate>;

import type { ReactNode } from "react";
import type { GateState } from "../../lib/useGate";
import ApiProblemNotice from "./ApiProblemNotice";

export default function Gate<T>({
  state,
  endpoint: _endpoint,
  note,
  action,
  children,
  loading,
  retry,
}: {
  state: GateState<T>;
  /** Endpoint used by the caller to identify this capability. Never shown. */
  endpoint: string;
  note?: string;
  action?: ReactNode;
  children: (data: T) => ReactNode;
  /** Custom loading node (default: a skeleton). */
  loading?: ReactNode;
  /** Re-read the same original capability; never a domain command retry. */
  retry?: () => void;
}) {
  useTranslationUpdates();
  switch (state.status) {
    case "loading":
      return <>{loading ?? <Skeleton height={60} />}</>;
    case "absent":
      return (
        <InlineNotice tone="neutral" icon={<LoaderCircle />}>
          <span>
            {uiText("This optional capability is not available in this deployment.")}
            {(note ? <> {note}</> : null)}
            {(action ? <span className="row" style={{ marginTop: 10 }}>{action}</span> : null)}
          </span>
        </InlineNotice>
      );
    case "error":
      return <ApiProblemNotice intent="read" error={state.error}
        actions={retry ? <Button onClick={retry}>{uiText("Retry read")}</Button> : undefined} />;
    case "live":
      return <>{children(state.data)}</>;
  }
}
