# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stderr
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from lifeguard_lazy_imports import (
    _EagerImports,
    _LifeguardFilter,
    DISABLE_ENV_VAR,
    initialize,
)

# PEP 810 landed the hooks in 3.15 and the BUCK target pins py_version to match,
# so this only bites a standalone run on an older interpreter.
lazy_imports_supported = unittest.skipUnless(
    sys.version_info >= (3, 15), "requires Python 3.15 (PEP 810 lazy imports)"
)


def loaded_module() -> SimpleNamespace:
    return SimpleNamespace(__spec__=SimpleNamespace(_initializing=False))


def initializing_module() -> SimpleNamespace:
    return SimpleNamespace(__spec__=SimpleNamespace(_initializing=True))


class AnalysisFileTest(unittest.TestCase):
    """Base for the tests that need an analysis file on disk."""

    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def write_analysis(self, analysis: object) -> str:
        path = self.tmp / "analysis.json"
        path.write_text(json.dumps(analysis))
        return str(path)


class EagerImportsTest(unittest.TestCase):
    def test_unanalyzed_module_is_eager(self) -> None:
        self.assertIn("unknown", _EagerImports({}))

    def test_module_without_deps_is_lazy(self) -> None:
        self.assertNotIn("safe", _EagerImports({"safe": []}))

    def test_module_with_unloaded_dep_is_eager(self) -> None:
        eager = _EagerImports({"safe": ["absent_dep"]})
        self.assertNotIn("absent_dep", sys.modules)
        self.assertIn("safe", eager)

    def test_module_with_loaded_deps_is_lazy(self) -> None:
        eager = _EagerImports({"safe": ["dep_one", "dep_two"]})
        with mock.patch.dict(
            sys.modules, {"dep_one": loaded_module(), "dep_two": loaded_module()}
        ):
            self.assertNotIn("safe", eager)
        self.assertIn("safe", eager, "a removed dependency must be checked again")

    def test_partially_initialized_dep_is_eager(self) -> None:
        eager = _EagerImports({"safe": ["dep"]})
        with mock.patch.dict(sys.modules, {"dep": initializing_module()}):
            self.assertIn("safe", eager)

    def test_blocked_dependency_is_eager(self) -> None:
        eager = _EagerImports({"safe": ["dep"]})
        with mock.patch.dict(sys.modules, {"dep": None}):
            self.assertIn("safe", eager)

    def test_reinitializing_dependency_is_checked_again(self) -> None:
        dep = loaded_module()
        eager = _EagerImports({"safe": ["dep"]})
        with mock.patch.dict(sys.modules, {"dep": dep}):
            self.assertNotIn("safe", eager)
            dep.__spec__._initializing = True
            self.assertIn("safe", eager)
            dep.__spec__._initializing = False
            self.assertNotIn("safe", eager)

    def test_lookup_does_not_mutate_the_analysis(self) -> None:
        eligible = {"safe": ["dep"]}
        eager = _EagerImports(eligible)
        with mock.patch.dict(sys.modules, {"dep": loaded_module()}):
            self.assertNotIn("safe", eager)
        self.assertEqual(eligible, {"safe": ["dep"]})

    def test_lookup_owns_a_snapshot_of_the_analysis(self) -> None:
        eligible = {"safe": ["absent_dep"]}
        eager = _EagerImports(eligible)
        eligible["safe"].clear()
        eligible["unknown"] = []
        self.assertIn("safe", eager)
        self.assertIn("unknown", eager)

    def test_a_partial_settle_still_reports_eager(self) -> None:
        eager = _EagerImports({"safe": ["dep_one", "dep_two"]})
        with mock.patch.dict(sys.modules, {"dep_two": loaded_module()}):
            self.assertIn("safe", eager)
        with mock.patch.dict(sys.modules, {"dep_one": loaded_module()}):
            self.assertIn("safe", eager)

    def test_concurrent_lookups_keep_all_dependency_constraints(self) -> None:
        eligible = {"safe": ["dep", "absent_dep"]}
        eager = _EagerImports(eligible)
        barrier = threading.Barrier(4)

        def lookup() -> bool:
            barrier.wait(timeout=5)
            return "safe" in eager

        with mock.patch.dict(sys.modules, {"dep": loaded_module()}):
            with ThreadPoolExecutor(max_workers=4) as pool:
                futures = [pool.submit(lookup) for _ in range(4)]
                self.assertEqual(
                    [future.result(timeout=5) for future in futures], [True] * 4
                )
        self.assertEqual(eligible, {"safe": ["dep", "absent_dep"]})


class FilterTest(unittest.TestCase):
    def make_filter(
        self,
        eligible: dict[str, list[str]] | None = None,
        load_imports_eagerly: frozenset[str] = frozenset(),
        analyzed: frozenset[str] | None = None,
    ) -> _LifeguardFilter:
        return _LifeguardFilter(
            _EagerImports(eligible or {}), load_imports_eagerly, analyzed
        )

    def test_eligible_module_is_lazy(self) -> None:
        filt = self.make_filter({"target": []})
        self.assertTrue(filt("importer", "target", None))

    def test_ineligible_module_is_eager(self) -> None:
        filt = self.make_filter({})
        self.assertFalse(filt("importer", "target", None))

    def test_fromlist_is_keyed_on_the_qualified_name(self) -> None:
        filt = self.make_filter({"pkg": [], "pkg.sub": []})
        self.assertTrue(filt("importer", "pkg", ("sub",)))
        # "pkg" alone being eligible does not make "pkg.other" eligible.
        self.assertFalse(filt("importer", "pkg", ("other",)))

    def test_attribute_of_an_analyzed_module_is_lazy(self) -> None:
        filt = self.make_filter({"pkg": []}, analyzed=frozenset({"pkg", "pkg.unsafe"}))
        self.assertTrue(filt("importer", "pkg", ("function",)))
        self.assertFalse(filt("importer", "pkg", ("function", "unsafe")))

    def test_names_from_an_unanalyzed_module_are_checked_as_modules(self) -> None:
        filt = self.make_filter({"pkg.sub": []}, analyzed=frozenset({"pkg.sub"}))
        with mock.patch.dict(sys.modules, {"pkg": loaded_module()}):
            self.assertTrue(filt("importer", "pkg", ("sub",)))
            self.assertFalse(filt("importer", "pkg", ("function",)))

    def test_one_ineligible_fromlist_entry_forces_eager(self) -> None:
        filt = self.make_filter({"pkg": [], "pkg.safe": []})
        self.assertFalse(filt("importer", "pkg", ("safe", "unsafe")))

    def test_excluded_importer_is_always_eager(self) -> None:
        filt = self.make_filter({"target": []}, frozenset({"importer"}))
        self.assertFalse(filt("importer", "target", None))
        self.assertTrue(filt("other", "target", None))

    def test_an_excluded_parent_package_is_always_eager(self) -> None:
        filt = self.make_filter(
            {"a": [], "a.b": [], "a.b.c": [], "a.x": []}, frozenset({"a.b"})
        )
        self.assertFalse(filt("importer", "a.b.c", None))
        # Only the immediate parent counts, so a sibling subpackage is fine.
        self.assertTrue(filt("importer", "a.x", None))

    def test_an_empty_exclusion_entry_does_not_catch_undotted_imports(self) -> None:
        # "".rpartition(".")[0] is "", which must not match a stray "" entry.
        filt = self.make_filter({"target": []}, frozenset({""}))
        self.assertTrue(filt("importer", "target", None))

    def test_anonymous_importer_is_eager(self) -> None:
        filt = self.make_filter({"target": []})
        self.assertFalse(filt(None, "target", None))

    def test_a_raising_lookup_falls_back_to_eager(self) -> None:
        class Exploding(_EagerImports):
            def __contains__(self, name: str) -> bool:
                raise RuntimeError("boom")

        filt = _LifeguardFilter(Exploding({}), frozenset())
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            self.assertFalse(filt("importer", "target", None))
            self.assertFalse(filt("importer", "other", None))
        # Reported once, not once per import.
        self.assertEqual(stderr.getvalue().count("lifeguard: filter failed"), 1)

    def test_a_closed_stderr_still_falls_back_to_eager(self) -> None:
        class Exploding(_EagerImports):
            def __contains__(self, name: str) -> bool:
                raise RuntimeError("boom")

        filt = _LifeguardFilter(Exploding({}), frozenset())
        closed = io.StringIO()
        closed.close()
        with redirect_stderr(closed):
            self.assertFalse(filt("importer", "target", None))

    def test_exception_formatting_cannot_escape_the_filter(self) -> None:
        class UnprintableError(Exception):
            def __str__(self) -> str:
                raise RuntimeError("broken str")

            def __repr__(self) -> str:
                raise RuntimeError("broken repr")

        class Exploding(_EagerImports):
            def __contains__(self, name: str) -> bool:
                raise UnprintableError()

        filt = _LifeguardFilter(Exploding({}), frozenset())
        with redirect_stderr(io.StringIO()):
            self.assertFalse(filt("importer", "target", None))

    def test_warning_is_once_per_filter_installation(self) -> None:
        class Exploding(_EagerImports):
            def __contains__(self, name: str) -> bool:
                raise RuntimeError("boom")

        filters = [_LifeguardFilter(Exploding({}), frozenset()) for _ in range(2)]
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            for filt in filters:
                self.assertFalse(filt("importer", "target", None))
                self.assertFalse(filt("importer", "target", None))
        self.assertEqual(stderr.getvalue().count("lifeguard: filter failed"), 2)

    def test_concurrent_failures_report_once(self) -> None:
        barrier = threading.Barrier(4)
        arrivals = []

        class Exploding(_EagerImports):
            def __contains__(self, name: str) -> bool:
                barrier.wait(timeout=5)
                arrivals.append(True)
                raise RuntimeError("boom")

        filt = _LifeguardFilter(Exploding({}), frozenset())
        stderr = io.StringIO()
        with redirect_stderr(stderr), ThreadPoolExecutor(max_workers=4) as pool:
            futures = [pool.submit(filt, "importer", "target", None) for _ in range(4)]
            self.assertEqual(
                [future.result(timeout=5) for future in futures], [False] * 4
            )
        self.assertEqual(len(arrivals), 4, "all workers must cross the barrier")
        self.assertEqual(stderr.getvalue().count("lifeguard: filter failed"), 1)

    def test_from_import_waits_for_each_dependency(self) -> None:
        filt = self.make_filter({"pkg": [], "pkg.safe": ["dep"]})
        self.assertFalse(filt("importer", "pkg", ("safe",)))
        with mock.patch.dict(sys.modules, {"dep": loaded_module()}):
            self.assertTrue(filt("importer", "pkg", ("safe",)))
        self.assertFalse(filt("importer", "pkg", ("safe",)))

    def test_child_does_not_defer_an_ineligible_package(self) -> None:
        filt = self.make_filter({"pkg.nested": [], "pkg.nested.child": []})
        for module, fromlist in [
            ("pkg.nested.child", None),
            ("pkg.nested", ("child",)),
        ]:
            with self.subTest(module=module):
                self.assertFalse(filt("importer", module, fromlist))
                with mock.patch.dict(sys.modules, {"pkg": initializing_module()}):
                    self.assertFalse(filt("importer", module, fromlist))
                with mock.patch.dict(sys.modules, {"pkg": loaded_module()}):
                    self.assertTrue(filt("importer", module, fromlist))

    def test_wildcard_import_is_eager(self) -> None:
        filt = self.make_filter({"pkg": [], "pkg.*": []})
        self.assertFalse(filt("importer", "pkg", ("*",)))


@lazy_imports_supported
class InitializeTest(AnalysisFileTest):
    def setUp(self) -> None:
        super().setUp()
        self.addCleanup(sys.set_lazy_imports_filter, sys.get_lazy_imports_filter())
        self.addCleanup(sys.set_lazy_imports, sys.get_lazy_imports())
        sys.set_lazy_imports("normal")
        sys.set_lazy_imports_filter(None)
        self.enterContext(mock.patch.dict(os.environ))
        os.environ.pop(DISABLE_ENV_VAR, None)

    def initialize_capturing_stderr(self, path: str) -> tuple[bool, str]:
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            enabled = initialize(path)
        return enabled, stderr.getvalue()

    def test_missing_file_reports_and_stays_disabled(self) -> None:
        enabled, stderr = self.initialize_capturing_stderr(
            str(self.tmp / "absent.json")
        )
        self.assertFalse(enabled)
        self.assertIn("lifeguard: lazy imports not enabled", stderr)
        self.assertEqual(sys.get_lazy_imports(), "normal")

    def test_a_failure_keeps_a_filter_someone_else_installed(self) -> None:
        def prior_filter(
            importing_module: str | None,
            imported_module: str,
            fromlist: tuple[str, ...] | None,
        ) -> bool:
            return True

        mode = sys.get_lazy_imports()
        self.addCleanup(sys.set_lazy_imports_filter, sys.get_lazy_imports_filter())
        sys.set_lazy_imports_filter(prior_filter)

        enabled, _ = self.initialize_capturing_stderr(str(self.tmp / "absent.json"))
        self.assertFalse(enabled)
        self.assertIs(sys.get_lazy_imports_filter(), prior_filter)
        self.assertEqual(sys.get_lazy_imports(), mode)

    def test_analysis_without_lazy_eligible_reports(self) -> None:
        enabled, stderr = self.initialize_capturing_stderr(
            self.write_analysis({"LOAD_IMPORTS_EAGERLY": []})
        )
        self.assertFalse(enabled)
        self.assertIn("LAZY_ELIGIBLE", stderr)

    def test_disable_env_var_skips_silently(self) -> None:
        path = self.write_analysis({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []})
        with mock.patch.dict(os.environ, {DISABLE_ENV_VAR: "1"}):
            enabled, stderr = self.initialize_capturing_stderr(path)
        self.assertFalse(enabled)
        self.assertEqual(stderr, "")

    def test_only_the_exact_disable_value_counts(self) -> None:
        path = self.write_analysis({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []})
        with mock.patch.dict(os.environ, {DISABLE_ENV_VAR: "0"}):
            enabled, _ = self.initialize_capturing_stderr(path)
        self.assertTrue(enabled, "only '1' disables; '0' must still enable")

    def test_an_invalid_mode_keeps_the_previous_mode_and_filter(self) -> None:
        def prior_filter(
            importing_module: str | None,
            imported_module: str,
            fromlist: tuple[str, ...] | None,
        ) -> bool:
            return True

        self.addCleanup(sys.set_lazy_imports_filter, sys.get_lazy_imports_filter())
        sys.set_lazy_imports_filter(prior_filter)
        mode = sys.get_lazy_imports()

        stderr = io.StringIO()
        with redirect_stderr(stderr):
            enabled = initialize(
                self.write_analysis({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []}),
                mode="?",
            )
        self.assertFalse(enabled)
        self.assertIn("lifeguard: lazy imports not enabled", stderr.getvalue())
        self.assertIs(sys.get_lazy_imports_filter(), prior_filter)
        self.assertEqual(sys.get_lazy_imports(), mode)

    def test_a_closed_stderr_does_not_escape_initialize(self) -> None:
        # A frozen or daemonised app can hand us a stderr that is gone.
        closed = io.StringIO()
        closed.close()
        with redirect_stderr(closed):
            self.assertFalse(initialize(str(self.tmp / "absent.json")))

    def test_the_mode_argument_reaches_the_interpreter(self) -> None:
        self.assertTrue(
            initialize(
                self.write_analysis({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []}),
                mode="normal",
            )
        )
        self.assertEqual(sys.get_lazy_imports(), "normal")

    def test_reports_the_floor_on_an_older_interpreter(self) -> None:
        path = self.write_analysis({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []})
        with mock.patch.object(sys, "version_info", (3, 14, 0)):
            enabled, stderr = self.initialize_capturing_stderr(path)
        self.assertFalse(enabled)
        self.assertIn("Python 3.15 or newer", stderr)
