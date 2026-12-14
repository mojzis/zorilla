---
kind: added
---

ZR005 no longer flags the route in `viewer.get("/")` when `viewer` is listed in the new `[tool.zorilla.rules.ZR005] extra_client_receivers` setting, or when the test annotates the parameter as a test client (`viewer: TestClient`, `httpx.AsyncClient`, `FlaskClient`).
