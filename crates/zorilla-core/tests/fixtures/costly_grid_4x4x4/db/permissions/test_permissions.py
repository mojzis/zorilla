"""Shared 4 x 4 x 4 example from mojzis/zorilla#71.

Both tests expand to 64 cases (three stacked parametrize decorators of
four values each). Only the first reaches the costly fixture
`postgres_server`, through seeded_db -> session -> database_url, and the
chain is function-scoped at seeded_db and session, so every case seeds a
database. ZR009 flags it; the second test is plain logic and is not.
"""

import pytest

KINDS = ["document", "folder", "project", "workspace"]
PERMISSIONS = ("none", "read", "write", "admin")


@pytest.fixture
def seeded_db(session):
    session["seeded"] = True
    return session


def covers(kind, held, wanted):
    return PERMISSIONS.index(held) >= PERMISSIONS.index(wanted)


@pytest.mark.parametrize("kind", KINDS)  # 4
@pytest.mark.parametrize("held", PERMISSIONS)  # 4
@pytest.mark.parametrize("wanted", PERMISSIONS)  # 4
async def test_each_kind_covers_what_the_rule_says(seeded_db, kind, held, wanted):
    assert covers(kind, held, wanted) == (PERMISSIONS.index(held) >= PERMISSIONS.index(wanted))


@pytest.mark.parametrize("kind", KINDS)  # 4
@pytest.mark.parametrize("held", PERMISSIONS)  # 4
@pytest.mark.parametrize("wanted", PERMISSIONS)  # 4
def test_rule_as_plain_function(kind, held, wanted):
    assert covers(kind, held, wanted) == (PERMISSIONS.index(held) >= PERMISSIONS.index(wanted))
