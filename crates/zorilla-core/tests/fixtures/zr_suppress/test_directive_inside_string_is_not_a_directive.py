def test_directive_text_inside_a_string():
    c = """/z.css
# zorilla: ignore-file[ZR005]
"""
    assert c
