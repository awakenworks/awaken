// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: This explicit operator action consumes the existing protected
// @formal reason: IAM handoff; the browser creates no credential or policy.
import { useEffect, useRef, useState } from "react";
import { Button, CopyButton } from "@awaken/ui/core";
import { text as uiText } from "../../i18n";
import { api, ApiClientError } from "../../lib/api/client";

export default function LocalBrowserHandoff() {
  const [handoff, setHandoff] = useState<{url:string;expires:number}>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const request = useRef<AbortController | undefined>(undefined);
  useEffect(() => () => request.current?.abort(), []);
  useEffect(() => {
    if (!handoff) return;
    const timer = window.setTimeout(() => setHandoff(undefined), Math.max(0,handoff.expires-Date.now()));
    return () => window.clearTimeout(timer);
  }, [handoff]);
  async function issue() {
    if (request.current) return;
    const controller = new AbortController(); request.current=controller;
    setPending(true);setError("");setHandoff(undefined);
    try {
      const reply = await api.post<{setup_token:string;expires_at:string}>(
        "/v1/config/iam/local-browser-handoff",undefined,undefined,
        AbortSignal.any([controller.signal,AbortSignal.timeout(15_000)]));
      if (controller.signal.aborted) return;
      const expires=Date.parse(reply.expires_at);
      if (!reply.setup_token || !Number.isFinite(expires) || expires<=Date.now()) throw new Error("invalid handoff");
      const url=new URL(window.location.href);
      url.hash=new URLSearchParams({"local-setup":reply.setup_token}).toString();
      setHandoff({url:url.href,expires});
    } catch(cause) {
      if (!controller.signal.aborted) setError(cause instanceof ApiClientError && cause.status===403
        ? "Only an organization administrator can authorize another browser."
        : "Link creation was not confirmed. Try again to replace any earlier unused link.");
    } finally {
      if (!controller.signal.aborted) {setPending(false);request.current=undefined;}
    }
  }
  return <div>
    <Button disabled={pending} loading={pending} onClick={()=>void issue()}>{uiText("Authorize another browser")}</Button>
    {error && <p role="alert">{uiText(error)}</p>}
    {handoff && <>
      <p className="hint">{uiText("Copy this private link to the other browser. It works once within five minutes and opens this same page. Keep it to yourself.")}</p>
      <CopyButton value={handoff.url} label={uiText("Copy sign-in link")} copiedLabel={uiText("Copied")} />
    </>}
  </div>;
}
