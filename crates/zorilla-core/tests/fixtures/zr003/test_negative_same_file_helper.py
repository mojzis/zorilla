def _check_total(result, expected):
    assert result == expected


def test_same_file_helper():
    _check_total(1 + 1, 2)
