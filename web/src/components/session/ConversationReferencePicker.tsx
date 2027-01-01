// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Conversation reference selection reads prior Session inputs for reuse.
import { useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button, InlineNotice } from "@awaken/ui/core";
import { api } from "../../lib/api/client";
import type { Session, SessionEvent } from "../../lib/api/types";
import { conversationSnapshot, quotableMessages, CONVERSATION_REFERENCE_MESSAGE_LIMIT } from "../../lib/conversation-inputs";
import { dateTimeLabel, sessionDisplayTitle } from "../../lib/presentation";
import { useApp } from "../../lib/app-state";
import { text as uiText } from "../../i18n";
import { Modal, SelectField } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";

export default function ConversationReferencePicker({ base, onClose, onSelected }: { base: string; onClose: () => void; onSelected: (files: File[]) => void }) {
  const app = useApp();
  const lock = useRef(false);
  const [busy, setBusy] = useState(false);
  const [id, setId] = useState("");
  const [selected, setSelected] = useState<string[]>([]);
  const [error, setError] = useState<Error>();
  const collection = base.replace(/\/[^/]+$/, "");
  const sessions = useQuery({ queryKey: ["reference-sessions", collection], queryFn: ({ signal }) => api.getAll<Session>(collection, signal), retry: false });
  const available = (sessions.data ?? []).filter(session => !session.agent.id.startsWith("__") && session.id !== base.split("/").at(-1));
  const session = available.find(session => session.id === id);
  const history = useQuery({ queryKey: ["reference-history", collection, id], enabled: Boolean(session), queryFn: ({ signal }) => api.getAll<SessionEvent>(`${collection}/${encodeURIComponent(id)}/events`, signal), retry: false });
  const messages = quotableMessages(session && !sessions.isError && !history.isError ? history.data ?? [] : []);
  const selectedMessages = messages.filter(message => selected.includes(message.id));
  const readingBlocked = sessions.isFetching || history.isFetching || sessions.isError || history.isError;
  const selectAllAvailable = messages.length <= CONVERSATION_REFERENCE_MESSAGE_LIMIT;
  const clearSelection = !selectAllAvailable || selectedMessages.length === messages.length;
  const add = async () => {
    if (!session || lock.current || readingBlocked || !selectedMessages.length) return;
    lock.current = true; setBusy(true);
    try {
      const text = conversationSnapshot(session, app.workspaceId, selectedMessages, new Date().toISOString());
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
      const suffix = Array.from(new Uint8Array(digest)).slice(0, 6).map(byte => byte.toString(16).padStart(2, "0")).join("");
      // The existing Files contract rejects portable-path punctuation and
      // controls. Bound code points so the generated basename also fits a
      // 255-byte filesystem component; keep the full title in the snapshot.
      const title = Array.from((session.title || "Conversation").replace(/[<>:"|?*\/\\\x00-\x1f\x7f-\x9f]/g, "_")).slice(0, 48).join("");
      onSelected([new File([text], `Conversation - ${title} - ${suffix}.txt`, { type: "text/plain" })]);
      onClose();
    } catch (cause) { setError(cause instanceof Error ? cause : new Error(String(cause))); }
    finally { lock.current = false; setBusy(false); }
  };
  return <Modal title={uiText("Reference a conversation")} onClose={() => busy ? false : onClose()} footer={<>
    <Button disabled={busy} onClick={onClose}>{uiText("Cancel")}</Button><Button variant="primary" disabled={busy || !selectedMessages.length || !session || readingBlocked} onClick={() => void add()}>{uiText("Add selected messages")}</Button>
  </>}>
    <InlineNotice tone="info">{uiText("Selected messages become a read-only file in this Workspace. The snapshot does not update automatically.")}</InlineNotice>
    <p className="hint">{uiText("Only message text is included. Add any files separately.")}</p>
    {sessions.isPending && <p role="status">{uiText("Loading…")}</p>}
    {sessions.isSuccess && !sessions.isFetching && !available.length && <p className="hint" role="status">{uiText("No other conversations in this Workspace. Start another conversation, then return here to reference its messages.")}</p>}
    <SelectField label={uiText("Source conversation")} disabled={busy || sessions.isPending || sessions.isError || !available.length} value={id} onChange={event => { setId(event.target.value); setSelected([]); setError(undefined); }}>
      <option value="">{uiText("Choose a conversation")}</option>
      {available.map(session => <option key={session.id} value={session.id}>{sessionDisplayTitle(session.title, session.agent.id, app.locale)} · {dateTimeLabel(session.created_at, app.locale)}</option>)}
    </SelectField>
    {history.isFetching && <p role="status">{uiText("Loading…")}</p>}
    {session && history.isSuccess && !history.isFetching && !messages.length && <p className="hint" role="status">{uiText("This conversation has no message text to reference yet. Choose another conversation or send a message there first.")}</p>}
    {messages.length > CONVERSATION_REFERENCE_MESSAGE_LIMIT && <p className="hint" role="status">{uiText("Choose between 1 and {value0} messages.", { values: { value0: CONVERSATION_REFERENCE_MESSAGE_LIMIT } })} {selectedMessages.length} / {CONVERSATION_REFERENCE_MESSAGE_LIMIT}</p>}
    {messages.length > 0 && (selectAllAvailable || selectedMessages.length > 0) && <Button disabled={busy || readingBlocked} onClick={() => setSelected(clearSelection ? [] : messages.map(message => message.id))}>{uiText(clearSelection ? "Clear selection" : "Select all messages")}</Button>}
    <div className="conversation-reference-messages">
      {messages.map(message => <label key={message.id} className="conversation-reference-message"><input type="checkbox" disabled={busy || readingBlocked || (!selected.includes(message.id) && selectedMessages.length >= CONVERSATION_REFERENCE_MESSAGE_LIMIT)} checked={selected.includes(message.id)} onChange={event => setSelected(event.target.checked ? [...selected, message.id] : selected.filter(id => id !== message.id))} />
        <span><strong>{message.role === "user" ? uiText("You") : "Agent"}</strong><pre>{message.text}</pre></span></label>)}
    </div>
    {[sessions, history].map((query, index) => query.error instanceof Error ? <ApiProblemNotice key={index} error={query.error} intent="read" actions={<Button disabled={busy || query.isFetching} onClick={() => void query.refetch()}>{uiText("Retry")}</Button>} /> : null)}
    {error && <InlineNotice tone="danger">{error.message}</InlineNotice>}
  </Modal>;
}
