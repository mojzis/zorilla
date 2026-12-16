---
kind: fixed
---

ZR005 no longer flags string literals that start with `/` but name no file, such as `"/>"`, a bare `"/"` or `"//"`, and no longer flags the route in `TestClient(app).get("/items")`, where the client is constructed in place.
