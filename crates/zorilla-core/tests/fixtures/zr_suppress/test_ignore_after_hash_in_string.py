def test_hash_in_string_before_directive():
    a = "/x.css#y"  # zorilla: ignore[ZR005] -- URL path
    b = "/x.css"  # zorilla: ignore[ZR005] -- URL path
    assert a != b
