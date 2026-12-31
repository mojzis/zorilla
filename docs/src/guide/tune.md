# Tune

Reference for suppression and policy. Every knob here is repository-wide:
changing one changes what zorilla reports everywhere, so change it deliberately.

**Suppression.** Directives are `# zorilla:` comments. Text after the directive
is your reason and is ignored by the parser, so always write one.

- `# zorilla: ignore -- <reason>` drops every finding **on that same line**,
  not the next. Inside a bracketed multi-line statement it covers every line of
  that statement, so a directive `ruff format` moves to a `)` line still holds.
- `# zorilla: ignore[ZR001, ZR003] -- <reason>` drops only the listed codes on
  that line. Prefer it; a bare `ignore` also hides the next rule to fire there.
- `# zorilla: ignore-file -- <reason>` drops everything in the file, from
  anywhere in it. `# zorilla: ignore-file[ZR005]` narrows it to the listed codes.
- Codes are case-insensitive; check them against `zorilla list-rules`. Only real
  comments count, not `# zorilla: ignore` inside a string or docstring.

**Scope.** `include` and `exclude` decide which files are read at all. Both
*replace* the defaults rather than extending them, so list every pattern you
want. Explicit paths -- positional arguments, `--files`, `--files-from` --
bypass `include`, but `exclude` still applies: a hook lints every file it was
handed that is not excluded, and silently skips the rest. Globs match paths
relative to the path you name and to the config file's directory.

```toml
[tool.zorilla]
include = ["tests/**/*.py", "**/test_*.py", "**/*_test.py", "**/conftest.py"]
exclude = ["**/fixtures/**"]
```

**Per-rule knobs.** Every rule takes `enabled`; six take more. ZR009 ships off.

| Key | Default | Change it when |
|---|---|---|
| `ZR003.extra_helpers` | `[]` | an assertion helper imported from another file reads as no assertion |
| `ZR004.max_asserts` | `4` | multi-subject asserts are the convention here and drown the rest |
| `ZR005.allowed_prefixes` | `[]` | a literal path or URL is genuinely local and safe |
| `ZR005.extra_pure_callees` | `[]` | a project-local parser never opens the literal it gets |
| `ZR005.extra_client_receivers` | `[]` | a test-client fixture named `viewer` has its routes flagged |
| `ZR006.max_patches` | `3` | stacked `@patch` decorators are irreducible in this suite |
| `ZR008.max_patches` | `3` | the same, for `with patch(...)` context managers |
| `ZR009.costly_fixtures` | `[]` | you turn ZR009 on: name fixtures whose setup is costly per case (`seeded_db`) |
| `ZR009.max_costly_cases` | `8` | a grid over a costly fixture is irreducible in this suite |

```toml
[tool.zorilla.rules.ZR004]
max_asserts = 6
```

Rule table keys are case-sensitive and uppercase: `[rules.zr004]` is silently
ignored, `[rules.ZR004]` is not.

**Precedence.** `zorilla.toml` > `pyproject.toml [tool.zorilla]` > defaults.
Discovery walks upward from the first path you name, stopping at the `.git`
root; the first directory holding either file wins and is never merged with
another. A `pyproject.toml` with no `[tool.zorilla]` (a workspace member's) is
skipped. `zorilla check -v` names the config used.

next: run `zorilla list-rules`
