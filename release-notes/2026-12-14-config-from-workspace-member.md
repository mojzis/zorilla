---
kind: fixed
---

Running zorilla from a uv-workspace member folder now uses the workspace root's `[tool.zorilla]` config, as running from the root does, and `include`/`exclude` patterns written from the root apply there too. The config search stops at the repository root.
