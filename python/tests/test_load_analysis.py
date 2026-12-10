# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

import ormsgpack
from lifeguard_lazy_imports import _load_analysis


class AnalysisFileTest(unittest.TestCase):
    """Base for the tests that need an analysis file on disk."""

    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def write_analysis(self, analysis: object) -> str:
        path = self.tmp / "analysis.json"
        path.write_text(json.dumps(analysis))
        return str(path)


class LoadAnalysisTest(AnalysisFileTest):
    def test_both_sections_are_read(self) -> None:
        eager, load_imports_eagerly, analyzed = _load_analysis(
            self.write_analysis(
                {
                    "LAZY_ELIGIBLE": {"safe": [], "gated": ["absent_dep"]},
                    "LOAD_IMPORTS_EAGERLY": ["noisy"],
                }
            )
        )
        self.assertEqual(load_imports_eagerly, frozenset({"noisy"}))
        self.assertNotIn("safe", eager)
        self.assertIn("gated", eager)
        self.assertIn("unknown", eager)
        self.assertIsNone(analyzed)

    def test_analyzed_modules_include_eligible_and_ineligible(self) -> None:
        _, _, analyzed = _load_analysis(
            self.write_analysis(
                {
                    "LAZY_ELIGIBLE": {"safe": []},
                    "LAZY_INELIGIBLE": ["unsafe"],
                    "LOAD_IMPORTS_EAGERLY": [],
                }
            )
        )
        self.assertEqual(analyzed, frozenset({"safe", "unsafe"}))

    def test_a_malformed_lazy_ineligible_is_rejected(self) -> None:
        for ineligible in ("unsafe", [1], {}):
            with self.subTest(ineligible=ineligible):
                path = self.write_analysis(
                    {
                        "LAZY_ELIGIBLE": {},
                        "LAZY_INELIGIBLE": ineligible,
                        "LOAD_IMPORTS_EAGERLY": [],
                    }
                )
                with self.assertRaisesRegex(ValueError, "LAZY_INELIGIBLE"):
                    _load_analysis(path)

    def test_a_malformed_load_imports_eagerly_is_rejected(self) -> None:
        path = self.write_analysis(
            {"LAZY_ELIGIBLE": {}, "LOAD_IMPORTS_EAGERLY": "mymod"}
        )
        with self.assertRaisesRegex(ValueError, "LOAD_IMPORTS_EAGERLY"):
            _load_analysis(path)

    def test_a_missing_exclusions_section_is_rejected(self) -> None:
        with self.assertRaisesRegex(ValueError, "LOAD_IMPORTS_EAGERLY"):
            _load_analysis(self.write_analysis({"LAZY_ELIGIBLE": {}}))

    def test_msgpack_is_read(self) -> None:
        path = self.tmp / "analysis.msgpack"
        path.write_bytes(
            ormsgpack.packb(
                {
                    "LAZY_ELIGIBLE": {"safe": [], "needs": ["unsafe"]},
                    "LAZY_INELIGIBLE": ["unsafe"],
                    "LOAD_IMPORTS_EAGERLY": ["x"],
                }
            )
        )
        eager, load_imports_eagerly, analyzed = _load_analysis(str(path))
        self.assertNotIn("safe", eager)
        self.assertIn("needs", eager)
        self.assertEqual(load_imports_eagerly, frozenset({"x"}))
        self.assertEqual(analyzed, frozenset({"safe", "needs", "unsafe"}))

    def test_a_non_map_msgpack_is_rejected(self) -> None:
        path = self.tmp / "analysis.msgpack"
        path.write_bytes(ormsgpack.packb(["LAZY_ELIGIBLE"]))
        with self.assertRaisesRegex(ValueError, "MessagePack map or JSON object"):
            _load_analysis(str(path))

    def test_a_missing_lazy_eligible_section_is_rejected(self) -> None:
        path = self.write_analysis({"LOAD_IMPORTS_EAGERLY": []})
        with self.assertRaisesRegex(ValueError, "LAZY_ELIGIBLE"):
            _load_analysis(path)
