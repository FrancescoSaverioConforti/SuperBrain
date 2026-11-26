---
schema: 1
id: x4hc
type: rejected_alternative
title: >-
  Materializing/copying a verified executable (e.g. python.exe) into a private
  trusted-root artifact store, as a way to satisfy mcp-sandbox's
  hard-link/reparse invariant without weakening it
status: rejected
confidence: confirmed
provenance:
  origin: auto
  created: '2026-11-26T18:19:21.099Z'
supersedes: []
superseded_by: null
depends_on: []
tags: []
reason: >-
  Proven unsafe for interpreters with sidecar DLLs and install-relative stdlib
  trees (M6.4-S1, commit 9b12551): copying breaks or silently changes
  DLL/Lib-dir resolution regardless of destination ACL trust. mcp-client-cli
  adopted Option C instead (pin the real install location, verify via read-only
  ACL inspection to the filesystem root) rather than Option A (staging/copying)
  or Option B (materialize interpreter only). Applies to mcp-sandbox M8.4's
  TrustedExecutionArtifactStore design, which proposed the same staging approach
  M6.4-S1 already rejected for the same target binaries.
---


