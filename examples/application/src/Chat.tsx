import { useEffect, useMemo, useRef, useState } from 'react';
import { useChat } from '@ai-sdk/react';
import { DefaultChatTransport, type UIMessage } from 'ai';
import { connectAwaken, type BrowserAccess, type BrowserAccessOptions } from './browser-access';

function Conversation({ access, scopeBlocked }: { access: BrowserAccess<UIMessage>; scopeBlocked: boolean }) {
  // A replacement access object cannot silently rebind an unresolved request.
  // Keep one mounted instance per authorized conversation; the host application
  // owns its navigation/discard decision, not another browser execution store.
  const owned = useRef(access).current;
  const readOnly = scopeBlocked || access !== owned;
  const threadId = owned.threadId;
  const [input, setInput] = useState('');
  const [stopError, setStopError] = useState('');
  const [recoveryError, setRecoveryError] = useState('');
  const [recovering, setRecovering] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [originalInput, setOriginalInput] = useState<UIMessage>();
  const committedTail = useRef(owned.messages.at(-1)?.id);
  const textOf = (message: UIMessage | undefined) => message?.parts
    .filter(part => part.type === 'text').map(part => part.text).join('') || '';
  const transport = useMemo(() => new DefaultChatTransport<UIMessage>({
    api: owned.runUrl, fetch: owned.request,
    prepareReconnectToStreamRequest: () => ({ api: owned.reconnectUrl(committedTail.current) }),
  }), [owned]);
  const chat = useChat({
    id: threadId,
    messages: owned.messages, transport,
    resume: !readOnly,
    onError: () => setInput(current => current || textOf(originalInput)),
    onFinish: ({ isError, isDisconnect, isAbort, finishReason }) => {
      // Only a real successful SDK finish resolves this local request. A
      // disconnect, local abort or Stop ACK cannot erase an unknown message.
      if (!isError && !isDisconnect && !isAbort && finishReason !== undefined && finishReason !== 'error') {
        setOriginalInput(undefined);
      }
    },
  });
  const busy = chat.status === 'streaming' || chat.status === 'submitted';
  const unresolved = Boolean(originalInput && !busy);
  // History recovery blocks Stop until dispatch. The SDK owns a submitted/
  // streaming retry, so keep cancellation available without releasing input.
  const stopBlocked = stopping || (recovering && !busy) || readOnly;

  async function retryOriginal() {
    const original = originalInput;
    if (!original || busy || recovering || stopping || readOnly) return;
    setRecovering(true); setRecoveryError('');
    try {
      await owned.readMessages();
      // The official SDK retains this exact full UIMessage/id. Native remains
      // the same-id/payload replay authority; history is not an Applied receipt.
      await chat.sendMessage({ ...structuredClone(original), messageId: original.id });
    } catch (error) {
      setRecoveryError(error instanceof Error ? error.message : 'Recovery failed; retain the original request');
    } finally { setRecovering(false); }
  }

  async function stop() {
    if (stopBlocked) return;
    setStopping(true);
    try {
      await owned.stop();
      setStopError('');
      await chat.stop();
      // No originalInput/input reset: accepted Stop is not physical completion
      // or proof that an unconfirmed input was never applied.
    } catch (error) {
      setStopError(error instanceof Error ? error.message : 'Stop failed; keep observing the same Session');
    } finally { setStopping(false); }
  }

  async function reconnect() {
    if (busy || recovering || stopping || originalInput || readOnly) return;
    setRecovering(true); setRecoveryError('');
    try {
      const messages = await owned.readMessages();
      committedTail.current = messages.at(-1)?.id;
      chat.setMessages(messages);
      await chat.resumeStream();
    }
    catch (error) { setRecoveryError(error instanceof Error ? error.message : 'History unavailable'); }
    finally { setRecovering(false); }
  }
  return <>
    <p>Conversation: {threadId} · Status: <span data-testid="status">{chat.status}</span></p>
    <ol aria-label="Conversation">
      {chat.messages.map(message => <li key={message.id}>
        <strong>{message.role}</strong>: {message.parts.map((part, index) => part.type === 'text'
          ? <span key={index}>{part.text}</span>
          : <span key={index}> [{part.type}: inspect tools and approvals in Console] </span>)}
      </li>)}
    </ol>
    <form onSubmit={event => {
      event.preventDefault();
      if (!input.trim() || busy || recovering || stopping || originalInput || readOnly) return;
      // One client-authored message identity is supplied through the official
      // SDK contract. No second Run id or idempotency allocator is created.
      const message: UIMessage = { id: crypto.randomUUID(), role: 'user', parts: [{ type: 'text', text: input }] };
      setOriginalInput(structuredClone(message));
      setInput(''); setRecoveryError('');
      void chat.sendMessage(message).catch(error => {
        setInput(current => current || textOf(message));
        setRecoveryError(error instanceof Error ? error.message : 'Keep the original request for recovery');
      });
    }}>
      <label>Message <input value={input} onChange={event => setInput(event.target.value)} disabled={busy || recovering || stopping || readOnly} /></label>
      <button disabled={busy || recovering || stopping || unresolved || readOnly || !input.trim()}>Send</button>
    </form>
    <button type="button" disabled={stopBlocked} onClick={() => void stop()}>Stop</button>
    {unresolved && <button disabled={busy || recovering || stopping || readOnly} onClick={() => void retryOriginal()}>Inspect history and retry original request</button>}
    {unresolved && <p>The original request is retained. An acknowledged Stop does not prove the model finished; inspect Console before new work.</p>}
    <button disabled={busy || recovering || stopping || unresolved || readOnly} onClick={() => void reconnect()}>Reconnect and read history</button>
    {(readOnly || chat.error || stopError || recoveryError) && <p role="alert">{readOnly
      ? 'Conversation scope changed. Keep this original request and draft until it is resolved.'
      : stopError || recoveryError || chat.error?.message}. Check Console; retain the original request before sending again.</p>}
  </>;
}

export default function App({ connectionOptions = {} }: { connectionOptions?: BrowserAccessOptions } = {}) {
  const owned = useRef({ ...connectionOptions }).current;
  const scopeBlocked = connectionOptions.protocol !== owned.protocol
    || connectionOptions.authorizationUrl !== owned.authorizationUrl
    || connectionOptions.protocolBase !== owned.protocolBase
    || connectionOptions.conversationId !== owned.conversationId;
  const [loaded, setLoaded] = useState<BrowserAccess<UIMessage>>();
  const [error, setError] = useState('');
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setError('');
    void connectAwaken<UIMessage>({ ...owned, signal: controller.signal })
      .then(access => { if (!controller.signal.aborted) setLoaded(access); })
      .catch(reason => { if (!controller.signal.aborted) setError(reason.message); });
    return () => controller.abort();
  }, [owned, attempt]);
  return <main>
    <h1>Your first Awaken application</h1>
    <p>This local example reuses one published Session. Messages and results remain in Awaken.</p>
    {!loaded && !error && <p>Connecting and reading committed history…</p>}
    {error && <p role="alert">{error}</p>}
    {loaded && <Conversation access={loaded} scopeBlocked={scopeBlocked} />}
    {!loaded && <button disabled={scopeBlocked} onClick={() => setAttempt(value => value + 1)}>Reconnect and read history</button>}
  </main>;
}
