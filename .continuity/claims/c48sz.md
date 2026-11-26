---
schema: 1
id: c48sz
type: constraint
title: >-
  M8.1 (Scope Enforcement/Sandbox Hardening recon) is DESIGN ONLY: no code
  changes, no commits/push/tag/merge until the design report is reviewed
status: accepted
confidence: confirmed
provenance:
  origin: auto
  created: '2026-11-26T07:54:13.356Z'
supersedes: []
superseded_by: null
depends_on: []
tags: []
---

Frozen invariants that must not break (transport->BrainAPI->core, MCP writes->proposal only, no remote approval, trusted CallOrigin from trusted boundary, propose_and_commit for canonical writes, resource-confined public storage APIs, mcp-client isolated from Brain API/storage, M7 durable audit/segmentation/retention, no autonomous execution) — if M8 design requires breaking any of these, STOP and surface it rather than proceeding. Core rule: "sandbox unavailable != run unsandboxed" — no silent unsandboxed fallback ever. Unsupported platform must fail-closed (refuse execution), never fall back to unsandboxed. M8 explicitly excludes: agent loops, multi-agent orchestration, recursive agents, autonomous memory writes, long-lived grant revocation (F8), full session identity (F12), retention-ledger/pin-store compaction.
