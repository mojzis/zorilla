---
kind: added
---

New rule `ZR009 costly-grid`, off by default, flags a test whose `parametrize` grid sets up a fixture named in `costly_fixtures` again for each of more than `max_costly_cases` cases, following fixtures through `conftest.py`; `zorilla stats` and `overview` note grids it cannot count. `enabled = true` now switches on any rule that ships off.
