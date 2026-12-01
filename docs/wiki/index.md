# Wiki Index

Use this wiki to find compact facts, then read the linked owner before changing
code or long-form design.

## Orientation

- [Design corpus guide](../README.md) - rules for this design corpus
- [Design status](../STATUS.md) - document readiness and catalog policy
- [Requirements coverage](../requirements-coverage.md) - whole-runtime coverage map
- [Architecture overview](../design/architecture-overview.md) - bounded contexts and vocabulary
- [Configuration-to-response flow](../design/config-to-run-execution-flow.md) - Control publication, Coordinator registration, Deployment/Session creation, dispatch, materialization, execution, commit, and response
- [Key design decisions](../design/key-design-decisions.md) - load-bearing architecture decisions
- [Attempt-bound Session capabilities](../adr/0108-attempt-bound-session-capabilities.md) - exact claim binding and the single Session tool projection
- [Runtime behavior](../design/runtime-behavior.md) - run lifecycle, live state apply, durable commit, effects, and events
- [Runtime scenario validation](../design/runtime-scenario-validation.md) - GWT scenario ids, test mapping, and scenario organization
- [Recoverable remote Worker protocol](../design/remote-worker-protocol.md) - current gaps and the P0/P1/P2 coordinator, recovery, commit, Worker assembly, and active-active contract
- [ACP capability and tool bridge](../design/acp-harness-capability-and-tool-bridge.md) - publication, tool routing, approval and alias contracts
- [Managed Dream](../design/managed-dream.md) - Dream API, frozen JSONL evidence, read-only source Memory, write-through result Memory, and auxiliary Agent lifecycle
- [Managed Deployments](../design/managed-deployments.md) - durable cron control plane, exact occurrence claims, ordinary Session launch, and lifecycle webhooks
- [Invariants](../INVARIANTS.md) - enforceable guardrails

## Ownership

- [Document ownership](document-ownership.md) - source-to-wiki ownership map

## Facts By Theme

- [Neutral waist](neutral-waist-facts.md) - runtime execution ports and the data-only config edge
- [Configuration-to-response flow](config-to-run-execution-flow-facts.md) - retrieval anchors for the two canonical end-to-end paths
- [Runtime interface boundaries](runtime-interface-boundaries-facts.md) - runtime role split, activation/context/snapshot split, external registration boundary, executable snapshot contract, plugin seams, tool decision ladder, and simple-design checks
- [Runtime behavior](runtime-behavior-facts.md) - run phases, live state apply, durable commit, state/effects, plugins, scheduled work, eval
- [Tool and capability](tool-and-capability-facts.md) - descriptors, neutral ToolExecutor port, capability checks, permission boundaries
- [Runtime explicit boundaries](runtime-explicit-boundaries-facts.md) - protocol adapters, permissions, binding, errors, and packaging checks
- [Run ingress and message delivery](run-ingress-message-delivery-facts.md) - direct ingress, durable ingress, pending input, and message recovery
- [Product protocol and sessions](anthropic-alignment-and-sessions-facts.md) - anti-corruption adapters and public projections
- [Credentials and vaults](credentials-and-vaults-facts.md) - opaque refs, selection, availability
- [Resources, memory, files, and skills](resources-memory-files-skills-facts.md) - input identity, config pinning, lifecycle owners, activation, explicit terminal Repository publication, and reclamation

## Lessons

- [Engineering lessons](engineering-lessons.md) - durable engineering rules

## Maintenance

- [Wiki guide](README.md) - OKF-compatible wiki rules
- [Agent instructions](AGENTS.md) - contributor instructions for agents
- [Wiki maintenance notes](maintenance-notes.md) - durable maintenance policy
- [Wiki update log](log.md) - OKF update history
