"""Interpreter side of cpython_suite.py: run one CPython test module under ``unittest`` and stream
every event to a file as one JSON object per line, flushed at once, so a run that hangs or dies
still leaves everything before it.

Usage (run by the interpreter under test, from a scratch working directory, with the ``test``
package on ``PYTHONPATH``): ``cpython_suite_child.py MODULE EVENTS SKIP USE``

- ``MODULE``: the module's name below ``test`` (``test_re``, ``test_io``).
- ``EVENTS``: the file the events are appended to.
- ``SKIP``: a file of test IDs to leave out (the tests a previous attempt started), or ``-``.
- ``USE``: ``test.support.use_resources``, comma separated (empty: none, regrtest's default).

Events: ``{"start": ID}`` and ``{"stop": ID}`` around each test; ``{"id": ID, "outcome": O,
"brief": TEXT}`` for each result (``pass``, ``fail``, ``error``, ``skip``, ``xfail`` or
``xpass``; a subtest by its own ID, a class or module fixture's error by unittest's ID for it);
``{"module_skip": REASON}`` when importing the module raises ``unittest.SkipTest``; and
``{"done": true}`` once the suite has run. ``test.support.verbose`` is 0, as under
``python -m test`` without ``-v``.
"""

import json
import sys
import unittest

OUTCOME_BRIEF = 300


def brief(err) -> str:
    """The exception of an ``exc_info`` triple as one line: its type and the first line of its
    message, cut to ``OUTCOME_BRIEF`` characters."""
    kind, value, _ = err
    lines = str(value).splitlines()
    text = f"{kind.__name__}: {lines[0]}" if lines else kind.__name__
    return text[:OUTCOME_BRIEF]


class Stream(unittest.TestResult):
    """A ``TestResult`` that writes each event through ``emit`` as it happens."""

    def __init__(self, emit) -> None:
        super().__init__()
        self.emit = emit

    def startTest(self, test) -> None:
        super().startTest(test)
        self.emit({"start": test.id()})

    def stopTest(self, test) -> None:
        super().stopTest(test)
        self.emit({"stop": test.id()})

    def outcome(self, test, outcome: str, text: str = "") -> None:
        self.emit({"id": test.id(), "outcome": outcome, "brief": text})

    def addSuccess(self, test) -> None:
        super().addSuccess(test)
        self.outcome(test, "pass")

    def addError(self, test, err) -> None:
        super().addError(test, err)
        self.outcome(test, "error", brief(err))

    def addFailure(self, test, err) -> None:
        super().addFailure(test, err)
        self.outcome(test, "fail", brief(err))

    def addSkip(self, test, reason) -> None:
        super().addSkip(test, reason)
        self.outcome(test, "skip", str(reason)[:OUTCOME_BRIEF])

    def addExpectedFailure(self, test, err) -> None:
        super().addExpectedFailure(test, err)
        self.outcome(test, "xfail", brief(err))

    def addUnexpectedSuccess(self, test) -> None:
        super().addUnexpectedSuccess(test)
        self.outcome(test, "xpass")

    def addSubTest(self, test, subtest, err) -> None:
        super().addSubTest(test, subtest, err)
        if err is None:
            self.outcome(subtest, "pass")
        elif issubclass(err[0], test.failureException):
            self.outcome(subtest, "fail", brief(err))
        else:
            self.outcome(subtest, "error", brief(err))


def without(suite: unittest.TestSuite, skip: set[str]) -> unittest.TestSuite:
    """``suite`` with the tests whose IDs are in ``skip`` left out, nested suites kept."""
    kept = unittest.TestSuite()
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            kept.addTest(without(test, skip))
        elif test.id() not in skip:
            kept.addTest(test)
    return kept


def main() -> None:
    module, events, skip_path, use = sys.argv[1:]
    skip = set()
    if skip_path != "-":
        with open(skip_path, encoding="utf-8") as listed:
            skip = set(listed.read().splitlines())
    with open(events, "a", encoding="utf-8") as out:
        def emit(event: dict) -> None:
            out.write(json.dumps(event) + "\n")
            out.flush()

        from test import support
        support.verbose = 0
        support.use_resources = [name for name in use.split(",") if name]
        try:
            suite = unittest.defaultTestLoader.loadTestsFromName(f"test.{module}")
        except unittest.SkipTest as reason:
            emit({"module_skip": str(reason)[:OUTCOME_BRIEF]})
            return
        if skip:
            suite = without(suite, skip)
        suite.run(Stream(emit))
        emit({"done": True})


if __name__ == "__main__":
    main()
