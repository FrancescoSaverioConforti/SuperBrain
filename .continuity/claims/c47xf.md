---
schema: 1
id: c47xf
type: constraint
title: >-
  Data Governance/Security/Trust audit checkpoint is RECON+REVIEW ONLY: no code
  changes, no commits/push/tag/merge, no M8 task creation until the report is
  delivered and reviewed
status: accepted
confidence: confirmed
provenance:
  origin: auto
  created: '2026-11-26T07:23:36.935Z'
supersedes: []
superseded_by: null
depends_on: []
tags: []
---

User-mandated gate between M7 close and M8 start. Audit must re-ground architecture from code (not docs/milestones) and produce: trust-boundary map, data classification, authority map, findings table with severity (BLOCKER/M8 BLOCKER/HIGH/MEDIUM/LOW), M8 input list, agent-phase blockers, frozen-invariants check, and executive verdict (PASS/CONDITIONAL PASS/FAIL). Stop after report.
