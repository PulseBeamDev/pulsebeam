"""Compose the repository's complete QA gate and its formal suite."""

def qa_test_gate(formal_tests, tiers):
    """Register the formal tier and require it as a direct child of //:test."""
    if ":formal" not in tiers:
        fail("//:test must directly include :formal")
    native.test_suite(name = "formal", tests = formal_tests)
    native.test_suite(name = "test", tests = tiers)
