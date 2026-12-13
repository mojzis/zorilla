---
kind: fixed
---

A `# zorilla: ignore` comment now works on a line whose string literal contains `#`, such as `"/x.css#y"`, and `# zorilla:` text inside a string or docstring is no longer read as a directive.
