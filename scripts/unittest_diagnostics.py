#!/usr/bin/env python3
"""Rerun unittest selections with captured subprocess failures in tracebacks."""

import subprocess
import sys
import unittest
from pathlib import Path
from types import TracebackType

ExcInfo = (
    tuple[type[BaseException], BaseException, TracebackType] | tuple[None, None, None]
)


class DiagnosticResult(unittest.TextTestResult):
    def _captured_output(self, err: ExcInfo) -> None:
        error = err[1]
        if isinstance(error, subprocess.CalledProcessError):
            for name, output in (("stdout", error.stdout), ("stderr", error.stderr)):
                if output:
                    text = (
                        output.decode("utf-8", errors="replace")
                        if isinstance(output, bytes)
                        else output
                    )
                    self.stream.write(f"\nCaptured {name}:\n{text}\n")

    def addError(
        self,
        test: unittest.TestCase,
        err: ExcInfo,
    ) -> None:
        self._captured_output(err)
        super().addError(test, err)

    def addSubTest(
        self,
        test: unittest.TestCase,
        subtest: unittest.TestCase,
        err: ExcInfo | None,
    ) -> None:
        if err is not None:
            self._captured_output(err)
        super().addSubTest(test, subtest, err)


class DiagnosticRunner(unittest.TextTestRunner):
    def _makeResult(self) -> DiagnosticResult:
        return DiagnosticResult(self.stream, self.descriptions, self.verbosity)


def main() -> None:
    sys.path[:0] = [str(Path.cwd()), str(Path.cwd() / "scripts")]
    unittest.main(
        module=None,
        testRunner=DiagnosticRunner,
    )


if __name__ == "__main__":
    main()
