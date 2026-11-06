// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: One composer owns draft recovery; protocol execution stays with each original client.
import { useCallback, useEffect, useReducer, type SetStateAction } from "react";
import { parseInputReferences, type InputReference } from "./conversation-inputs";

export interface SubmittedDraft { draft: string; attachments?: InputReference[]; submitted?: string; submittedAttachments?: InputReference[] }
type DraftAction = { type: "edit"; value: SetStateAction<string> } | { type: "attach"; reference: InputReference } | { type: "detach"; id: string } | { type: "submit" | "restore" | "finish" };
const attached = (references?: InputReference[]) => references?.length ? { attachments: references } : {};
/** Presentation transitions only. Attachment references do not grant access. */
export function submittedDraftTransition(state: SubmittedDraft, action: DraftAction): SubmittedDraft {
  switch (action.type) {
    case "edit": return { ...state, draft: typeof action.value === "function" ? action.value(state.draft) : action.value };
    case "attach": return { ...state, attachments: [...(state.attachments ?? []).filter(reference => !(reference.kind === action.reference.kind && reference.id === action.reference.id)), action.reference] };
    case "detach": return { ...state, attachments: state.attachments?.filter(reference => reference.id !== action.id) };
    case "submit": return { draft: "", submitted: state.draft, ...(state.attachments?.length ? { submittedAttachments: state.attachments } : {}) };
    case "restore": return state.draft || state.attachments?.length
      ? { draft: state.draft, ...attached(state.attachments) }
      : { draft: state.submitted ?? "", ...attached(state.submittedAttachments) };
    case "finish": return { draft: state.draft, ...attached(state.attachments) };
  }
}
const storageKey = (key: string) => `awaken.composer:v1:${key}`;
const legacyKey = (key: string) => `awaken.composer:${key}`;
export function readDraftState(key: string | undefined, initial: string): SubmittedDraft {
  if (!key) return { draft: initial };
  try {
    const raw = globalThis.sessionStorage?.getItem(storageKey(key));
    if (raw == null) return { draft: globalThis.sessionStorage?.getItem(legacyKey(key)) ?? initial };
    let value;
    try { value = JSON.parse(raw); } catch { return { draft: raw }; }
    if (value?.version !== 1 || typeof value.draft !== "string") return { draft: raw };
    return submittedDraftTransition({ draft: value.draft, attachments: parseInputReferences(value.attachments), submitted: typeof value.submitted === "string" ? value.submitted : undefined, submittedAttachments: parseInputReferences(value.submittedAttachments) }, { type: "restore" });
  } catch { return { draft: initial }; }
}
export function retainSubmittedDraft(key: string | undefined, state: SubmittedDraft): void {
  if (!key) return;
  try {
    if (state.draft || state.submitted || state.attachments?.length || state.submittedAttachments?.length) globalThis.sessionStorage?.setItem(storageKey(key), JSON.stringify({ version: 1, ...state }));
    else globalThis.sessionStorage?.removeItem(storageKey(key));
    // One-time text-store migration. Writes use only the current draft format.
    globalThis.sessionStorage?.removeItem(legacyKey(key));
  } catch { /* Unavailable storage must not discard the live draft. */ }
}

/** Shared by Managed, AI SDK and AG-UI. One scoped tab draft retains text and
 * reference ids, including an unconfirmed submission backup. File bytes,
 * credentials and protocol request identities never enter this store. */
export function useSubmittedDraft(initialDraft = "", key?: string) {
  const [state, dispatch] = useReducer(submittedDraftTransition, { initialDraft, key }, input => readDraftState(input.key, input.initialDraft));
  useEffect(() => retainSubmittedDraft(key, state), [key, state]);
  const setDraft = useCallback((value: SetStateAction<string>) => dispatch({ type: "edit", value }), []);
  const addAttachment = useCallback((reference: InputReference) => dispatch({ type: "attach", reference }), []);
  const removeAttachment = useCallback((id: string) => dispatch({ type: "detach", id }), []);
  const restoreSubmission = useCallback(() => dispatch({ type: "restore" }), []);
  const finishSubmission = useCallback(() => dispatch({ type: "finish" }), []);
  const beginSubmission = () => { dispatch({ type: "submit" }); return state.draft; };
  return { draft: state.draft, attachments: state.attachments ?? [], setDraft, addAttachment, removeAttachment, beginSubmission, restoreSubmission, finishSubmission };
}

export type ComposerDraft = ReturnType<typeof useSubmittedDraft>;
