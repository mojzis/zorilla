---
kind: fixed
---

ZR003 no longer flags a test that asserts through a helper function or method defined in the same file, whatever the helper is called. Helpers imported from another file still need to be listed in `extra_helpers`.
