# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import lifeguard_lazy_imports as runtime


@unittest.skipUnless(sys.version_info >= (3, 15), "requires PEP 810")
class RuntimeImportShapesTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.tree = self.tmp / "tree"
        self.tree.mkdir()
        self.analysis = self.tmp / "analysis.json"

    def run_program(
        self,
        sources: dict[str, str],
        eligible: dict[str, list[str]],
        body: str,
        *,
        eager_importers: tuple[str, ...] = (),
        ineligible: list[str] | None = None,
        mode: str = "all",
    ) -> dict[str, object]:
        for name, source in sources.items():
            path = self.tree / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(source)
        analysis: dict[str, object] = {
            "LAZY_ELIGIBLE": eligible,
            "LOAD_IMPORTS_EAGERLY": eager_importers,
        }
        if ineligible is not None:
            analysis["LAZY_INELIGIBLE"] = ineligible
        self.analysis.write_text(json.dumps(analysis))
        root = str(Path(runtime.__file__).parent.parent)
        driver = (
            "import json, sys\n"
            f"sys.path[:0] = [{root!r}, {str(self.tree)!r}]\n"
            "from lifeguard_lazy_imports import initialize\n"
            f"if not initialize({str(self.analysis)!r}, mode={mode!r}):\n"
            "    raise SystemExit('Lifeguard initialization failed')\n" + body
        )
        env = dict(os.environ)
        env.pop(runtime.DISABLE_ENV_VAR, None)
        result = subprocess.run(
            [sys.executable, "-I", "-c", driver],
            cwd=self.tmp,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def test_explicit_imports_are_filtered_in_normal_mode(self) -> None:
        report = self.run_program(
            {"safe.py": "VALUE = 7\n", "eager.py": "VALUE = 8\n"},
            {"safe": []},
            "lazy import safe\nlazy import eager\n"
            "before = 'safe' not in sys.modules and 'eager' in sys.modules\n"
            "value = safe.VALUE\n"
            "print(json.dumps({'before': before, 'value': value, 'loaded': 'safe' in sys.modules}))\n",
            mode="normal",
        )
        self.assertEqual(report, {"before": True, "value": 7, "loaded": True})

    def test_compatibility_opt_ins_are_filtered_in_normal_mode(self) -> None:
        report = self.run_program(
            {
                "safe.py": "VALUE = 7\n",
                "opted.py": "__lazy_modules__ = ('safe',)\nimport safe\n",
            },
            {"safe": []},
            "import opted\n"
            "before = 'safe' not in sys.modules\n"
            "value = opted.safe.VALUE\n"
            "print(json.dumps({'before': before, 'value': value}))\n",
            mode="normal",
        )
        self.assertEqual(report, {"before": True, "value": 7})

    def test_relative_and_multi_name_imports_defer_modules(self) -> None:
        report = self.run_program(
            {
                "pkg/__init__.py": "",
                "pkg/app.py": "from . import one, two\n",
                "pkg/one.py": "VALUE = 1\n",
                "pkg/two.py": "VALUE = 2\n",
            },
            {"pkg.one": [], "pkg.two": []},
            "import pkg.app\n"
            "before = sorted(n for n in ('pkg.one', 'pkg.two') if n in sys.modules)\n"
            "value = pkg.app.one.VALUE + pkg.app.two.VALUE\n"
            "print(json.dumps({'before': before, 'value': value}))\n",
        )
        self.assertEqual(report, {"before": [], "value": 3})

    def test_one_unsafe_from_import_makes_the_whole_statement_eager(self) -> None:
        report = self.run_program(
            {
                "pkg/__init__.py": "",
                "pkg/one.py": "VALUE = 1\n",
                "pkg/two.py": "VALUE = 2\n",
            },
            {"pkg": [], "pkg.one": []},
            "from pkg import one, two\n"
            "print(json.dumps({'loaded': sorted(n for n in ('pkg.one', 'pkg.two') if n in sys.modules)}))\n",
        )
        self.assertEqual(report, {"loaded": ["pkg.one", "pkg.two"]})

    def test_eligible_child_does_not_defer_an_unsafe_package(self) -> None:
        for statement in ("import pkg.child", "from pkg import child"):
            with self.subTest(statement=statement):
                report = self.run_program(
                    {"pkg/__init__.py": "VALUE = 3\n", "pkg/child.py": "VALUE = 4\n"},
                    {"pkg.child": []},
                    statement
                    + "\nprint(json.dumps({'loaded': 'pkg' in sys.modules}))\n",
                )
                self.assertEqual(report, {"loaded": True})

    def test_attribute_imports_defer_when_ineligible_modules_are_listed(
        self,
    ) -> None:
        report = self.run_program(
            {
                "pkg/__init__.py": "VALUE = 9\ndef function():\n    return VALUE\n",
                "pkg/unsafe.py": "VALUE = 1\n",
            },
            {"pkg": []},
            "from pkg import function\n"
            "before = 'pkg' in sys.modules\n"
            "value = function()\n"
            "from pkg import unsafe\n"
            "print(json.dumps({'before': before, 'value': value, 'unsafe': 'pkg.unsafe' in sys.modules}))\n",
            ineligible=["pkg.unsafe"],
        )
        self.assertEqual(report, {"before": False, "value": 9, "unsafe": True})

    def test_attribute_and_wildcard_imports_stay_eager_without_ineligible(
        self,
    ) -> None:
        report = self.run_program(
            {"attrs.py": "VALUE = 9\ndef function():\n    return VALUE\n"},
            {"attrs": []},
            "from attrs import function\n"
            "loaded = 'attrs' in sys.modules\n"
            "from attrs import *\n"
            "print(json.dumps({'loaded': loaded, 'value': function()}))\n",
        )
        self.assertEqual(report, {"loaded": True, "value": 9})

    def test_dependency_readiness_changes_the_runtime_verdict(self) -> None:
        report = self.run_program(
            {
                "guard.py": "VALUE = 0\n",
                "before.py": "VALUE = 1\n",
                "after.py": "VALUE = 2\n",
            },
            {"before": ["guard"], "after": ["guard"]},
            "import before\nimport guard\nimport after\n"
            "deferred = 'before' in sys.modules and 'after' not in sys.modules\n"
            "value = after.VALUE\n"
            "print(json.dumps({'deferred': deferred, 'value': value, 'loaded': 'after' in sys.modules}))\n",
        )
        self.assertEqual(report, {"deferred": True, "value": 2, "loaded": True})

    def test_an_excluded_dotted_parent_forces_eager_loading(self) -> None:
        report = self.run_program(
            {"pkg/__init__.py": "", "pkg/child.py": "VALUE = 4\n"},
            {"pkg": [], "pkg.child": []},
            "import pkg.child\nprint(json.dumps({'loaded': 'pkg.child' in sys.modules}))\n",
            eager_importers=("pkg",),
        )
        self.assertEqual(report, {"loaded": True})
