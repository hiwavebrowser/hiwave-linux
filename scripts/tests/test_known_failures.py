"""collect_metrics.py: failing-test names and the Linux known-failure split (the job is red only on an
UNEXPECTED failure; a crash that names no failing test is not a pass)."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import collect_metrics as cm  # noqa: E402

OUT = """\
     Running unittests src/lib.rs (target/debug/deps/rustkit_layout-0123abcd)
test tests::a_fine_test ... ok
test tests::a_known_one ... FAILED
test tests::a_new_one ... FAILED
test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s
   Doc-tests hiwave_core
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0s
"""


# A test that writes to the terminal itself (a GPU driver's loader does) splits libtest's line in two when the
# tests run one at a time: the name is on one line and the verdict on a later one. The names at the end of the
# binary's run are whole whatever the test wrote.
NOISY = """\
     Running unittests src/lib.rs (target/debug/deps/rustkit_renderer-0123abcd)
test tests::a_fine_test ... ok
test tests::a_noisy_one ... MESA: warning: something the driver said
FAILED
test tests::a_plain_one ... FAILED

failures:

---- tests::a_noisy_one stdout ----
thread 'tests::a_noisy_one' panicked at src/x.rs:1:1:
    indented_text_in_a_panic

failures:
    tests::a_noisy_one
    tests::a_plain_one

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s
"""

# The same run with the list of names cut off (a binary killed while it printed): one failure has no name.
NAMELESS = NOISY.replace("failures:\n    tests::a_noisy_one\n    tests::a_plain_one\n", "")


def _known(tmp_path, *names):
    p = tmp_path / "known.json"
    p.write_text(json.dumps({"known": [{"test": n, "reason": "r"} for n in names]}))
    return p


def test_failing_tests_are_named_by_the_binary_that_ran_them():
    per_crate, totals, failed = cm.parse_tests(OUT)
    assert failed == ["rustkit_layout::tests::a_known_one", "rustkit_layout::tests::a_new_one"]
    assert totals["failed"] == 2 and per_crate["rustkit_layout"]["failed"] == 2


def test_only_an_unlisted_failure_is_unexpected(tmp_path):
    _, _, failed = cm.parse_tests(OUT)
    r = cm.classify_failures(failed, _known(tmp_path, "rustkit_layout::tests::a_known_one"))
    assert r["failed_known"] == ["rustkit_layout::tests::a_known_one"]
    assert r["failed_unexpected"] == ["rustkit_layout::tests::a_new_one"]
    assert r["known_now_passing"] == []


def test_a_listed_test_that_passes_is_reported_not_red(tmp_path):
    r = cm.classify_failures([], _known(tmp_path, "rustkit_layout::tests::a_known_one"))
    assert r["failed_unexpected"] == [] and r["known_now_passing"] == ["rustkit_layout::tests::a_known_one"]


def test_no_known_file_means_every_failure_is_unexpected(tmp_path):
    r = cm.classify_failures(["x::y"], tmp_path / "absent.json")
    assert r["failed_unexpected"] == ["x::y"]


def test_a_failure_whose_line_the_test_split_is_still_named():
    _, totals, failed = cm.parse_tests(NOISY)
    assert totals["failed"] == 2
    assert sorted(failed) == ["rustkit_renderer::tests::a_noisy_one", "rustkit_renderer::tests::a_plain_one"]


def test_a_failure_with_no_name_is_unexpected_and_no_listed_test_is_called_passing(tmp_path):
    _, totals, failed = cm.parse_tests(NAMELESS)
    assert totals["failed"] == 2 and failed == ["rustkit_renderer::tests::a_plain_one"]
    known = _known(tmp_path, "rustkit_renderer::tests::a_noisy_one", "rustkit_renderer::tests::a_plain_one")
    r = cm.classify_failures(failed, known, failed_count=totals["failed"])
    assert r["failed_known"] == ["rustkit_renderer::tests::a_plain_one"]
    assert r["failed_unexpected"] == ["1 failing test(s) with no name recorded"]
    # The one with no name may be the other listed test: it cannot be reported as passing.
    assert r["known_now_passing"] == []


def test_the_counts_agreeing_changes_nothing(tmp_path):
    _, totals, failed = cm.parse_tests(OUT)
    r = cm.classify_failures(failed, _known(tmp_path, "rustkit_layout::tests::a_known_one", "x::gone"),
                             failed_count=totals["failed"])
    assert r["failed_unexpected"] == ["rustkit_layout::tests::a_new_one"] and r["known_now_passing"] == ["x::gone"]


def test_the_repo_list_is_well_formed():
    data = json.loads(cm.KNOWN_FAILURES.read_text())
    assert data["known"] and all(e["test"].count("::") >= 1 and e["reason"] for e in data["known"])


if __name__ == "__main__":
    # CI runs each guard as `python3 <file>`: without this the file defines its tests and runs none.
    # These take pytest fixtures (capsys, tmp_path), so pytest is the runner.
    import pytest

    raise SystemExit(pytest.main([__file__, "-q", "-p", "no:cacheprovider"]))
