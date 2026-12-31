from tests.helpers import check_expression


def test_imported_helper():
    check_expression(1 + 1, 2)
