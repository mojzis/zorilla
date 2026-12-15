---
kind: added
---

New rule `ZR009 costly-grid`, off by default, flags a test whose `parametrize` grid sets up a costly fixture (named in `costly_fixtures`) for each of more than `max_costly_cases` cases, following fixtures through `conftest.py` files. Turn it on with `enabled = true` under `[tool.zorilla.rules.ZR009]`; the same key now switches on any rule that ships off.
