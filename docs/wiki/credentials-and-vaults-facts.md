---
type: Fact Index
title: Credentials And Vaults Facts
description: Cross-document facts for credential refs, vault lifecycle, selection, and availability.
tags: [credentials, vaults, selection, availability]
timestamp: 2026-06-25T00:00:00+08:00
---

# Credentials And Vaults Facts

Owner: [credentials-and-vaults.md](../design/credentials-and-vaults.md).

## FACT-CRED-001: Runtime receives opaque credential refs

- Status: active
- Owner: [Runtime boundary](../design/credentials-and-vaults.md#runtime-boundary)
- Fact: resolved runtime input may name credential references and allowed ids, but secret values and vault handles remain in product or environment code.
- Links: guardrail G8
- Verification: no-secret serialization tests and config materialization tests.

## FACT-CRED-002: Selection and probes never authorize

- Status: active
- Owner: [Selection is not authorization](../design/credentials-and-vaults.md#selection-is-not-authorization)
- Fact: candidate selection, pool membership, availability, and health checks produce operational signals only; grants come from the explicit permission path.
- Links: guardrail G9; [tool facts](tool-and-capability-facts.md)
- Verification: result type checks and permission tests.

## FACT-CRED-003: Vault lifecycle is product-owned

- Status: active
- Owner: [Domain model](../design/credentials-and-vaults.md#domain-model)
- Fact: vault records, account grouping, refresh, rotation, cooldown, and operator overrides are product data-plane concerns, not runtime core state.
- Links: guardrail G8
- Verification: dependency checks and secret-free output contract tests.

## FACT-CRED-004: Credential support starts with ref resolution

- Status: active
- Owner: [First vertical slice](../design/credentials-and-vaults.md#first-vertical-slice)
- Fact: the first implementation slice resolves a named credential ref, verifies policy separately, materializes opaque runtime input, and proves secret-free replay.
- Links: guardrails G8, G9, and G14
- Verification: docs review checklist and replay/serialization tests.

## FACT-CRED-005: Session mutation authority is baseline-owned

- Status: accepted target landing in verified slices; whole G42 is not yet promoted
- Owner: [ADR-0066 mutation authority](../adr/0066-session-service-binding-and-realization.md#2026-08-27-amendment-immutable-post-create-mutation-authority)
- Fact: one immutable baseline policy preserves ordinary Managed authoring while profiled modes fail closed at canonical Agent, Resource, and Repository-credential commands; typed Vault lifecycle adoption is the only cross-policy MCP exception. Preparation and recovery share the retirement rule for a claimed predecessor and a viable same-name, same-source successor with a newer revision. Ordinary replacement and failed successors retain the required Active Stage receipt.
- Links: [architecture invariants](../INVARIANTS.md); [complete profiled creation](../adr/0075-unified-managed-session-worker-execution.md#amendment-2026-08-27-profiled-creation-is-one-complete-insert); [credential lifecycle](../design/credentials-and-vaults.md#front-door-wire-alignment-managed-agents)
- Verification: policy/fingerprint, complete-create, Resource replacement, Repository credential, public MCP replacement and typed credential-lifecycle decisions; eager preparation without MCP, same-root recovery, startup index repair and lease-only no-effect cases. Local library checks do not qualify PostgreSQL or actual Worker recovery.

Run-free eager local preparation requires the original durable Environment receipt even without MCP or a model Run. A retained Idle request missing that receipt stays pending through the same root and repaired index. Lease-only renewal never creates an Environment. See [ADR-0066](../adr/0066-session-service-binding-and-realization.md#2026-10-30-correction-eager-preparation-without-mcp).

## FACT-CRED-006: Plaintext boundary and model exposure are separate

- Status: accepted target landing in verified slices; partial mechanisms do not establish the whole target policy
- Owner: [ADR-0067](../adr/0067-credential-custody-model-exposure-and-secret-delivery.md)
- Fact: Vault is storage at rest. Published access separates material source from a recipient-bound sealed payload reference, exact resolver and optional OAuth refresh/reseal access, and lists allowed plaintext-holder trust domains independently from `Forbidden`/`VirtualOnly` model exposure. MCP and Repository Resource generations or the atomic dispatch claim epoch pin purpose-specific exact Environment-requested holders before materialization; claim admission checks frozen Session MCP pins against the selected Worker's installed capabilities through the common admission kernel. A hosted deployment may seal only that already-authorized exact Vault revision and binding through the one issuer port; the actual mechanism appears only in a secret-free receipt. Model, MCP, and Repository share one exact material resolver without sharing an aggregate, and Runtime has no bare Repository source-materialization path. There is no custody order, inference Service attachment, runtime holder fallback, plaintext material API, or URL/current-Vault refresh rediscovery. Automatic LLM Vault authoring is a separate, not-yet-designed application workflow.
- Links: [credentials and vaults](../design/credentials-and-vaults.md); [ADR-0066](../adr/0066-session-service-binding-and-realization.md)
- Verification: access source/envelope migration, explicit trust-domain selection and attempt/MCP/Repository generation pinning, Repository admission decision table, workload/Worker network conformance, model-exposure, Native/ACP parity, secret-leak, and no-downgrade tests.

## FACT-CRED-007: Hosted application MCP bearers reuse the Vault aggregate

- Status: active
- Owner: [Hosted application static-bearer admission](../design/credentials-and-vaults.md#hosted-application-static-bearer-admission)
- Fact: a trusted hosted application creates or monotonically rotates its stable MCP bearer through the existing Credential/Vault WAL and CAS; the current material reference itself fences delayed older generations, while legacy references upgrade from generation zero without a receipt table. The command reads its rollout by the existing primary event id while only the supervisor enumerates the outbox. The application waits for exact existing-target adoption to converge, then gives the returned Vault id to ordinary idempotent Managed Session creation; one exported server-owned helper predicts that Session address without metadata identity, a local mirror, or fallback.
- Links: [ADR-0066](../adr/0066-session-service-binding-and-realization.md#2026-08-24-amendment-hosted-session-identity-and-credential-adoption)
- Verification: idempotent Session prediction/create; positive/zero, exact replay, same-generation conflict, newer rotation, delayed-older rejection, legacy-zero upgrade, concurrent CAS, and no-extra-secret credential rules; no-target/pending/failure/converged adoption, exact acknowledgement, normalized-target, and secret-free response tests.

## FACT-CRED-008: Hosted governance credentials extend the canonical CRUD

- Status: active
- Owner: [Hosted governance Credential Resources](../design/credentials-and-vaults.md#hosted-governance-credential-resources)
- Fact: hosted governance products create, recover, list, rotate, retire, and validate generic business Credential Resource backing references through Awaken's existing `/v1/config/credentials` owner and Credential repository. The descriptor on the same source row owns immutable provider identity, material shape, and exact target+usage contracts. Provider, MCP, A2A, Repository, HTTP-effect, signature, and Extension consumers compile their exact target through the one Vault compiler; network/provider access without a target fails closed. MCP URL normalization and the frozen Environment `mcp_holder` are single authorities, and the narrow application-MCP legacy cutover reuses the expected-revision WAL/CAS. Targetless Secret mounts remain legacy-only and reject described rows. No parallel store, selector, holder decision, or compatibility path is introduced.
- Links: Flow ADR-0041 (resource credential mechanism delegates to the execution secret-by-reference seam).
- Verification: operation-identity create/replay/conflict, purpose/usage support matrix, exact target+usage/source-access admission, descriptor/material create and rotate decision tables, scoped lookup/list, reference-validation, and secret-free response tests.

## FACT-CRED-009: Hosted Connector effects use one platform-held materializer

- Status: active
- Owner: [ADR-0067 platform-held Connector effects](../adr/0067-credential-custody-model-exposure-and-secret-delivery.md#amendment-platform-held-connector-effects-2026-08-13)
- Fact: the trusted Gateway process composes Awaken's canonical Credential repository, SecretStore, and pinned materializer under one exact `PlatformRelay` holder; built-in `CredentialUsage::HttpEffect` freezes every material field's exact header, query, or RFC 6901 JSON-pointer destinations, and Flow receives no material and owns neither a raw-secret endpoint nor a duplicate Vault.
- Links: [credentials and vaults](../design/credentials-and-vaults.md#hosted-governance-credential-resources)
- Verification: exact holder, Workspace, source revision, field/placement set, material shape, usage, and effect-target binding tests plus the hosted Gateway effect E2E; deployments without the canonical in-process adapter fail closed because envelope metadata is not a cryptographic transport.

## FACT-CRED-010: Vault rollout discovers the actual desired source

- Status: active
- Owner: [Managed Agents credential lifecycle](../design/credentials-and-vaults.md#front-door-wire-alignment-managed-agents)
- Fact: the Managed Session repository derives an additive exact credential-source index from canonical desired MCP attachments, synchronizes it in the root transaction, and transactionally rebuilds it from canonical roots before SQLite/Postgres constructors serve. Vault rollout queries exact Workspace plus source id; the older Vault-membership index is not reinterpreted. Session-owned Repository compensation and terminal cleanup archive only the exact owned source revision through the same Vault lifecycle.
- Links: [Session-owned Repository lifecycle](../design/resources-memory-files-skills.md#session-ownership-and-root-adoption)
- Verification: V1-to-V2 migration/backfill/restart, root update/archive/delete/unrelated-source, SQLite/Postgres conformance, exact rollout, and inline Repository credential reclamation tests.

## FACT-CRED-011: Repository Git uses one Sandbox credential transport

- Status: active
- Owner: [Sandbox Repository credential transport boundary](../design/credentials-and-vaults.md#sandbox-repository-credential-transport-boundary)
- Fact: Repository clone, remote observation, and push execute only inside the selected Sandbox through one fixed Git-helper protocol. Self-hosted execution delivers exact upstream plaintext to the Sandbox and connects directly; hosted execution delivers a short Gateway capability over the same carrier. Runtime Host coordinates but has no external Git or bundle-transfer path, and credentialed Workdir/legacy Namespace paths fail closed.
- Links: [ADR-0067 Sandbox-only amendment](../adr/0067-credential-custody-model-exposure-and-secret-delivery.md#2026-09-10-amendment-repository-git-is-a-sandbox-only-effect); [ADR-0041 Amendment 7](../adr/0041-sandbox-execution-environment-provider.md#amendment-7-2026-08-29-dormant-provider-neutral-sandbox-control-transport)
- Verification: closed holder/route/payload table; exact-target and redaction tests; Sandbox clone/push/CAS command tests; architecture fitness rejecting host bundle and credentialed non-container paths.

## FACT-CRED-012: Hosted BYOK shares Workspace credential and publication owners

- Status: active
- Owner: [Hosted Workspace provider connections](../design/credentials-and-vaults.md#hosted-workspace-provider-connections)
- Fact: hosted BYOK requires exact IAM permission and deployment capability. Workspace-owned endpoints, Vault ingress and Profile compilation use existing product authorities; brokered candidates retain Cloud's route authority.
- Links: [ADR-0061](../adr/0061-selectable-identity-and-platform-managed-resource-scopes.md)
- Verification: exact-role, request-capability, Workspace isolation, idempotent material replay and hosted catalog lifecycle tests; composed Cloud HTTP E2E.
