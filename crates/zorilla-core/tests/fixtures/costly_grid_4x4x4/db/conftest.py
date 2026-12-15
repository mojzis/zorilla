import pytest


@pytest.fixture
def session(database_url):
    yield {"url": database_url}
