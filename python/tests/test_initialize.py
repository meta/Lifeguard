# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import io
import json
import sys
import tempfile
import threading
import unittest
import weakref
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import lifeguard_lazy_imports as runtime


class InitializeFailureTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.analysis = self.tmp / "analysis.json"
        self.analysis.write_text(
            json.dumps({"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": []})
        )
        self.previous_filter = object()
        self.state = {"mode": "normal", "filter": self.previous_filter}

        def set_mode(mode: str) -> None:
            self.state["mode"] = mode

        def set_filter(filt: object) -> None:
            self.state["filter"] = filt

        self.api = SimpleNamespace(
            version_info=(3, 15),
            version="3.15",
            modules=sys.modules,
            stderr=io.StringIO(),
            get_lazy_imports=mock.Mock(side_effect=lambda: self.state["mode"]),
            get_lazy_imports_filter=mock.Mock(side_effect=lambda: self.state["filter"]),
            set_lazy_imports=mock.Mock(side_effect=set_mode),
            set_lazy_imports_filter=mock.Mock(side_effect=set_filter),
        )
        self.enterContext(mock.patch.object(runtime, "sys", self.api))
        self.enterContext(
            mock.patch.dict(runtime.os.environ, {runtime.DISABLE_ENV_VAR: "0"})
        )

    def test_malformed_analysis_never_changes_the_configuration(self) -> None:
        invalid = [
            [],
            None,
            0,
            {"LAZY_ELIGIBLE": {}},
            {"LAZY_ELIGIBLE": []},
            *(
                {"LAZY_ELIGIBLE": {"target": value}, "LOAD_IMPORTS_EAGERLY": []}
                for value in (False, 0, "", {}, None, "dep", [1], [None])
            ),
            {"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": [1]},
            {"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": [None]},
            {"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": {}},
        ]
        for analysis in invalid:
            with self.subTest(analysis=analysis):
                self.analysis.write_text(json.dumps(analysis))
                self.assertFalse(runtime.initialize(self.analysis))
                self.assertEqual(self.state["mode"], "normal")
                self.assertIs(self.state["filter"], self.previous_filter)
        self.api.set_lazy_imports.assert_not_called()
        self.api.set_lazy_imports_filter.assert_not_called()

    def test_older_interpreter_does_not_read_the_analysis_or_configuration(
        self,
    ) -> None:
        self.api.version_info = (3, 14)
        with mock.patch.object(runtime, "_load_analysis") as load:
            self.assertFalse(runtime.initialize(self.tmp / "absent.json"))
        load.assert_not_called()
        self.api.get_lazy_imports.assert_not_called()
        self.assertIn("Python 3.15", self.api.stderr.getvalue())

    def test_invalid_json_is_reported_without_changes(self) -> None:
        self.analysis.write_text("{")
        self.assertFalse(runtime.initialize(self.analysis))
        self.api.set_lazy_imports_filter.assert_not_called()
        self.assertIn("lazy imports not enabled", self.api.stderr.getvalue())

    def test_filter_is_installed_before_enabling_the_mode(self) -> None:
        calls = mock.Mock()
        calls.attach_mock(self.api.set_lazy_imports_filter, "filter")
        calls.attach_mock(self.api.set_lazy_imports, "mode")
        self.assertTrue(runtime.initialize(self.analysis))
        self.assertEqual(
            calls.mock_calls, [mock.call.filter(mock.ANY), mock.call.mode("all")]
        )

    def test_snapshot_failure_does_not_install_a_filter(self) -> None:
        self.api.get_lazy_imports_filter.side_effect = RuntimeError("snapshot failed")
        self.assertFalse(runtime.initialize(self.analysis))
        self.api.set_lazy_imports_filter.assert_not_called()
        self.api.set_lazy_imports.assert_not_called()

    def test_displaced_callback_is_released_after_unlocking(self) -> None:
        states = []

        def callback(*_: object) -> bool:
            return True

        ref = weakref.ref(
            callback, lambda _: states.append(runtime._INITIALIZE_LOCK.locked())
        )
        self.state["filter"] = callback
        del callback
        self.assertTrue(runtime.initialize(self.analysis))
        self.assertIsNone(ref())
        self.assertEqual(states, [False])

    def test_partial_filter_installation_is_rolled_back(self) -> None:
        def set_filter(filt: object) -> None:
            self.state["filter"] = filt
            if filt is not self.previous_filter:
                raise RuntimeError("partially installed")

        self.api.set_lazy_imports_filter.side_effect = set_filter
        self.assertFalse(runtime.initialize(self.analysis))
        self.assertIs(self.state["filter"], self.previous_filter)
        self.assertEqual(self.state["mode"], "normal")

    def test_mode_failure_restores_the_previous_mode_and_filter(self) -> None:
        def set_mode(mode: str) -> None:
            self.state["mode"] = mode
            if mode == "all":
                raise RuntimeError("mode failed")

        self.api.set_lazy_imports.side_effect = set_mode
        self.assertFalse(runtime.initialize(self.analysis))
        self.assertIs(self.state["filter"], self.previous_filter)
        self.assertEqual(self.state["mode"], "normal")

    def test_failed_mode_restore_still_attempts_filter_restore(self) -> None:
        self.api.set_lazy_imports.side_effect = RuntimeError("mode unavailable")
        self.assertFalse(runtime.initialize(self.analysis))
        self.assertIs(self.state["filter"], self.previous_filter)
        self.assertIn("restore", self.api.stderr.getvalue())

    def test_filter_is_restored_only_once_the_mode_is_back(self) -> None:
        for restore_takes_effect in (False, True):
            with self.subTest(restore_takes_effect=restore_takes_effect):
                self.state.update(mode="normal", filter=self.previous_filter)

                def set_mode(
                    mode: str, takes_effect: bool = restore_takes_effect
                ) -> None:
                    if mode == "all" or takes_effect:
                        self.state["mode"] = mode
                    raise RuntimeError("mode failed")

                self.api.set_lazy_imports.side_effect = set_mode
                self.assertFalse(runtime.initialize(self.analysis))
                if restore_takes_effect:
                    self.assertEqual(self.state["mode"], "normal")
                    self.assertIs(self.state["filter"], self.previous_filter)
                else:
                    self.assertEqual(self.state["mode"], "all")
                    self.assertIsInstance(
                        self.state["filter"], runtime._LifeguardFilter
                    )
                    self.assertIn("kept Lifeguard's filter", self.api.stderr.getvalue())

    def test_failed_filter_restore_is_reported(self) -> None:
        def set_mode(mode: str) -> None:
            if mode == "all":
                raise RuntimeError("mode failed")
            self.state["mode"] = mode

        self.api.set_lazy_imports.side_effect = set_mode
        self.api.set_lazy_imports_filter.side_effect = [
            None,
            RuntimeError("restore failed"),
        ]
        self.assertFalse(runtime.initialize(self.analysis))
        self.assertEqual(self.api.set_lazy_imports_filter.call_count, 2)
        self.assertIn(
            "could not restore previous lazy-import filter", self.api.stderr.getvalue()
        )

    def test_unprintable_exception_does_not_escape_initialize(self) -> None:
        class UnprintableError(Exception):
            def __str__(self) -> str:
                raise RuntimeError("broken str")

        self.api.get_lazy_imports.side_effect = UnprintableError()
        self.assertFalse(runtime.initialize(self.analysis))
        self.assertIs(self.state["filter"], self.previous_filter)

    def test_invalid_mode_is_rejected_before_installation(self) -> None:
        self.assertFalse(runtime.initialize(self.analysis, mode="?"))
        self.api.set_lazy_imports_filter.assert_not_called()
        self.api.set_lazy_imports.assert_not_called()

    def test_diagnostics_run_outside_the_configuration_lock(self) -> None:
        self.api.get_lazy_imports.side_effect = RuntimeError("snapshot failed")

        def report(message: str, exc: Exception | None = None) -> None:
            self.assertFalse(runtime._INITIALIZE_LOCK.locked())

        with mock.patch.object(runtime, "_warn", side_effect=report) as warn:
            self.assertFalse(runtime.initialize(self.analysis))
        warn.assert_called_once()

    def test_kill_switch_does_not_open_the_analysis_or_read_configuration(self) -> None:
        with mock.patch.dict(runtime.os.environ, {runtime.DISABLE_ENV_VAR: "1"}):
            self.assertFalse(runtime.initialize(self.tmp / "absent.json"))
        self.api.get_lazy_imports.assert_not_called()
        self.assertEqual(self.api.stderr.getvalue(), "")

    def test_overlapping_installations_do_not_overwrite_a_success(self) -> None:
        first_installed = threading.Event()
        release_first = threading.Event()
        second_started = threading.Event()
        second_lock_attempt = threading.Event()
        second_snapshot = threading.Event()
        transaction_lock = threading.Lock()

        class ObservedLock:
            def __enter__(self) -> None:
                if second_started.is_set():
                    second_lock_attempt.set()
                transaction_lock.acquire()

            def __exit__(self, *args: object) -> None:
                transaction_lock.release()

        self.enterContext(
            mock.patch.object(runtime, "_INITIALIZE_LOCK", ObservedLock())
        )

        def get_mode() -> object:
            if second_started.is_set():
                second_snapshot.set()
            return self.state["mode"]

        def set_filter(filt: object) -> None:
            self.state["filter"] = filt
            if not first_installed.is_set():
                first_installed.set()
                if not release_first.wait(timeout=5):
                    raise RuntimeError("first installer timed out")
                raise RuntimeError("first installer failed")

        def second_install() -> bool:
            second_started.set()
            return runtime.initialize(self.analysis)

        self.api.get_lazy_imports.side_effect = get_mode
        self.api.set_lazy_imports_filter.side_effect = set_filter
        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(runtime.initialize, self.analysis)
            try:
                self.assertTrue(first_installed.wait(timeout=5))
                second = pool.submit(second_install)
                self.assertTrue(second_started.wait(timeout=5))
                self.assertTrue(second_lock_attempt.wait(timeout=5))
                self.assertFalse(
                    second_snapshot.wait(timeout=0.2),
                    "snapshot interleaved with an unfinished installation",
                )
            finally:
                release_first.set()
            self.assertFalse(first.result(timeout=5))
            self.assertTrue(second.result(timeout=5))
        self.assertEqual(self.state["mode"], "all")
        self.assertIsInstance(self.state["filter"], runtime._LifeguardFilter)
