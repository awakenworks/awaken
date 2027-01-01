# 开发者指南 — 生产交付与安全验证清单

## 1. 静态安全门禁
- 浏览器代码中**零** `AWAKEN_API_KEY`、`localStorage`、`sessionStorage`、`VITE_*` 密钥或直连上游模型 URL。
- 服务端代理代码中**零**自建 Agent/工具循环，且不得将未认证请求回退到 `AWAKEN_API_KEY`。
- Express / Node 22 流式代理必须监听 `res.on('close')`（严禁 `req.on('close')`）并通过 `Readable.fromWeb(upstream.body).pipe(res)` 透传流。
- 令牌签发与预览票据响应始终携带 `Cache-Control: no-store`。

## 2. 产物隔离（双源 Preview 契约）
- 严禁通过 `dangerouslySetInnerHTML` 或同源 `iframe` 渲染 Agent 生成的 HTML/JS/CSS。
- 从**独立 Preview Origin**（与 App Origin 端口或域名不同）提供预览，并强制满足以下四项：
  1. **短生命周期 HMAC 票据**（TTL `60–300s`）：绑定 `(projectId, revisionId, contentSha256)`，使用 `crypto.timingSafeEqual` 校验；缺失、过期、篡改或不匹配的票据一律返回 `403`。
  2. **Preview Origin 严格响应头**：
     ```text
     Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; connect-src 'none'; frame-ancestors <APP_ORIGIN>
     Cache-Control: no-store
     X-Content-Type-Options: nosniff
     ```
  3. **跨源 `iframe` 与 Nonce 桥接**：使用 `<iframe sandbox="allow-scripts allow-same-origin" src="<PREVIEW_ORIGIN>/preview/...">`（因 Preview Origin 与 App Origin 物理隔离，既安全又能保留可验证的 `event.origin`，避免不透明 `"null"`）。每次渲染生成随机 `nonce` 绑定 `postMessage` 通道，双方严格校验 `event.origin === PREVIEW_ORIGIN`（以及反向校验 `APP_ORIGIN`）。
  4. **不可变 Revision 与乐观锁**：绝不覆写已有 Revision；每次校验通过的快照不可变持久化（并同步到 `/v1/files`）。直接编辑与显式采纳接口必须校验 `lockVersion`，版本过期时返回 **`409 Conflict`**。

## 3. 运行时资源治理
- 空闲沙箱通过 `POST /v1/awaken/client-sessions/:id/suspend`（或 `POST /v1/awaken/sessions/:sid/sandbox/suspend`）显式挂起。
- 不再使用的会话通过 `DELETE /v1/awaken/client-sessions/:id` 归档清理。
- 本地与发布部署时，保持伴生二进制 `awaken-sandbox`（使用 `--features hand` 构建）与 `awaken` 同目录或位于 `PATH` 中。
