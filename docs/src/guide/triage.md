# Triage

A check run reported findings. Work them one at a time.

**Read the finding.** The shape is `path:line:col: CODE name: message` (1-indexed).
`zorilla explain ZR003` prints the rule's page, with examples.

**Apply the remedy ladder.** Take the first entry that matches the code you are
holding; the order is roughly cheapest fix first.

1. ZR007 empty-test: the body is `pass`, `...` or a docstring. Write the test or
   delete it. An empty test is a false green, not a placeholder.
2. ZR003 no-assertion: add the assertion the test is missing. If the call under
   test *is* the assertion because it raises on failure, say so with
   `pytest.raises`; if not raising is the whole contract, say that with
   `with does_not_raise():` (`from contextlib import nullcontext as
   does_not_raise`), never `assert True`; if it asserts through a helper imported
   from another file, add that name to `ZR003.extra_helpers`, not an assert here.
3. ZR002 sleep-in-test: wait on the condition the test is actually waiting for,
   or inject a fake clock. A sleep is flake, wasted wall-clock, or both.
4. ZR001 conditional-test-logic: a branch means the test does not know what it
   asserts. A loop over cases becomes `@pytest.mark.parametrize`; an `if` over
   environments becomes two tests or a skip marker; a `try`/`except` becomes
   `pytest.raises`.
5. ZR004 assertion-roulette: the asserts reach for several subjects. Split by
   subject, or give each assert a message.
6. ZR006 patch-stack and ZR008 context-patch-stack: too much mocking for one
   test. Extract a seam and build a fake once, or move the setup into a
   fixture.
7. ZR005 mystery-guest: replace the path or URL with `tmp_path`, a fixture, or a
   local double. If the literal is genuinely local and safe, add its prefix to
   `ZR005.allowed_prefixes`; if it only ever feeds a parser the tool does not
   know, name that parser in `ZR005.extra_pure_callees`.
8. ZR009 costly-grid: run the grid on a plain function without the costly
   fixture, plus one wiring case with it (or widen the fixture's scope); a
   fixture only fed to a constructor that must raise becomes a stub.
9. The smell is deliberate, and only then: `# zorilla: ignore[ZR001] -- <reason>`
   on the offending line. The reason is required; the code keeps it narrow.

**Around every edit.** Run the test suite before you touch anything. Refactor.
Run the test suite again. Then re-check the file you edited, by name:

```bash
zorilla check tests/test_orders.py
```

A named file is linted directly, in milliseconds. The finding must be gone and
no new finding may appear; if either fails, revert the edit.

**Do not:**

- Do not raise `ZR004.max_asserts` or `ZR006.max_patches`, and do not set
  `enabled = false`, to make a finding disappear. Those are repository-wide
  policy, decided by humans, and changing one hides every other finding it
  covers. See `zorilla guide tune`.
- Do not add `# zorilla: ignore` without a reason.
- Do not suppress a finding to pass a gate.
- Do not weaken an assertion to satisfy a rule.

next: run `zorilla check` on the file you edited
