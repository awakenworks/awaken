import { formattingLocale, text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowLeft, ArrowRight } from "@awaken/ui/icons";
import { DataGrid as SharedDataGrid, type DataGridColumn, type DataGridRowProps, Skeleton } from "@awaken/ui/core";
import type { ReactNode } from "react";
import type { ListState } from "../../lib/useListState";
import { EmptyState, SkeletonRows } from "./primitives";

export type Column<Row> = DataGridColumn<Row>;

export interface DataGridProps<Row> {
  readonly rows: Row[];
  readonly columns: Column<Row>[];
  readonly rowKey: (row: Row) => string;
  readonly state: ListState;
  readonly filter?: (row: Row, query: string) => boolean;
  readonly onRowClick?: (row: Row) => void;
  readonly getRowProps?: (row: Row, index: number) => DataGridRowProps;
  readonly pageSize?: number;
  readonly loading?: boolean;
  readonly emptyTitle?: string;
  readonly emptyHint?: string;
  readonly emptyAction?: ReactNode;
  readonly toolbar?: ReactNode;
  readonly searchPlaceholder?: string;
  readonly searchDebounceMs?: number;
  readonly columnVisibility?: boolean;
  readonly columnVisibilityStorageKey?: string;
  readonly className?: string;
  readonly "aria-label"?: string;
  readonly "aria-labelledby"?: string;
  readonly "data-testid"?: string;
}

export function DataGrid<Row>({
  emptyTitle,
  emptyHint,
  emptyAction,
  searchPlaceholder,
  ...props
}: DataGridProps<Row>) {
  useTranslationUpdates();
  return (
    <div data-density="compact">
      <SharedDataGrid
        {...props}
        locale={formattingLocale()}
        labels={{
          formatRange: ({ from, to, total }) =>
            uiText("{value0}–{value1} of {value2}", { values: { value0: from, value1: to, value2: total } }),
          next: <>{uiText("Next")} <ArrowRight /></>,
          previous: <><ArrowLeft /> {uiText("Prev")}</>,
          searchPlaceholder: searchPlaceholder ?? uiText("Filter…"),
        }}
        mobileCards
        mobileRowActionLabel={uiText("Open")}
        renderEmpty={() => (
          <EmptyState
            action={emptyAction}
            hint={emptyHint}
            title={emptyTitle ?? uiText("Nothing here yet.")}
          />
        )}
        renderLoading={(columns) => <SkeletonRows cols={columns} rows={4} />}
        renderMobileLoading={() => <div className="ui-card" style={{ padding: 12 }}><Skeleton height={48} /></div>}
      />
    </div>
  );
}
