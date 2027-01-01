# Developer Guide — Production & Verification Checklist

## 1. Static Security Gates
- Zero `AWAKEN_API_KEY`, `localStorage`, `sessionStorage`, `VITE_*` secrets, or direct upstream LLM URLs in browser code.
- Zero custom Agent/tool loops or `AWAKEN_API_KEY` fallbacks in server proxy code.
- Express / Node 22 streaming proxies listen to `res.on('close')` (never `req.on('close')`) and pipe via `Readable.fromWeb(upstream.body).pipe(res)`.
- Token issuance and preview-ticket responses always include `Cache-Control: no-store`.

## 2. Artifact Isolation (Dual-Origin Preview Contract)
- Never render Agent-generated HTML/JS/CSS via `dangerouslySetInnerHTML` or a same-origin `iframe`.
- Serve previews from an **independent Preview Origin** (distinct port/domain from the App Origin) enforcing:
  1. **Short-lived HMAC ticket** (TTL `60–300s`) bound to `(projectId, revisionId, contentSha256)` verified with `crypto.timingSafeEqual`; reject missing, expired, tampered, or mismatched tickets with `403`.
  2. **Strict response headers on Preview Origin**:
     ```text
     Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; connect-src 'none'; frame-ancestors <APP_ORIGIN>
     Cache-Control: no-store
     X-Content-Type-Options: nosniff
     ```
  3. **Cross-origin `iframe` & Nonce bridge**: Mount `<iframe sandbox="allow-scripts allow-same-origin" src="<PREVIEW_ORIGIN>/preview/...">` (safe because Preview Origin is distinct from App Origin, keeping `event.origin` verifiable instead of opaque `"null"`). Bind every `postMessage` exchange to a per-render random `nonce` and strictly check `event.origin === PREVIEW_ORIGIN` (and vice versa).
  4. **Immutable Revisions & Optimistic Locking**: Never overwrite an existing Revision; persist each validated snapshot immutably (and to `/v1/files`). Require `lockVersion` on direct-edit and explicit acceptance endpoints, returning **`409 Conflict`** on stale versions.

## 3. Runtime Hygiene
- Suspend idle sandboxes explicitly via `POST /v1/awaken/client-sessions/:id/suspend` (or `POST /v1/awaken/sessions/:sid/sandbox/suspend`).
- Archive unused idle sessions via `DELETE /v1/awaken/client-sessions/:id`.
- Keep companion `awaken-sandbox` (built with `--features hand`) alongside the `awaken` binary in local/release installs.
