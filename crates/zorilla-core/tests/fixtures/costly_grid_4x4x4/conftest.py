import pytest


@pytest.fixture(scope="session")
def postgres_server():
    yield "postgresql://localhost:5432"


@pytest.fixture(scope="session")
def database_url(postgres_server):
    return postgres_server + "/app"
