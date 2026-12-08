# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import sys
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
from unittest import mock

from lifeguard_lazy_imports import _EagerImports


def loaded_module() -> SimpleNamespace:
    return SimpleNamespace(__spec__=SimpleNamespace(_initializing=False))


def initializing_module() -> SimpleNamespace:
    return SimpleNamespace(__spec__=SimpleNamespace(_initializing=True))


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
