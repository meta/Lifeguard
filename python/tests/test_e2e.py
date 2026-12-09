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
import textwrap
import unittest
from pathlib import Path

import lifeguard
from lifeguard_lazy_imports import DISABLE_ENV_VAR

lazy_imports_supported = unittest.skipUnless(
    sys.version_info >= (3, 15), "requires Python 3.15 (PEP 810 lazy imports)"
)


class AnalysisFileTest(unittest.TestCase):
    """Base for the tests that need an analysis file on disk."""

    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def write_analysis(self, analysis: object) -> str:
        path = self.tmp / "analysis.json"
        path.write_text(json.dumps(analysis))
        return str(path)


DRIVER: str = """
import json, sys
sys.path[:0] = [{package_root!r}, {tree!r}]
import lifeguard

enabled = lifeguard.initialize({analysis!r})
import app

names = ("app", "lazy_mod", "eager_mod", "pkg", "pkg.dotted", "pkg.fromed",
         "noisy", "noisy_dep")
print(json.dumps({{
    "enabled": enabled,
    "mode": sys.get_lazy_imports(),
    "deferred": sorted(n for n in names if n in sys.lazy_modules),
    "executed": sorted(n for n in names if n in sys.modules),
    "resolved": app.lazy_mod.VALUE,
}}))
"""


SOURCES: dict[str, str] = {
    "lazy_mod.py": "VALUE = 1\n",
    "eager_mod.py": "VALUE = 2\n",
    "noisy_dep.py": "VALUE = 3\n",
    "pkg/__init__.py": "",
    "pkg/dotted.py": "VALUE = 4\n",
    "pkg/fromed.py": "VALUE = 5\n",
    # "noisy" is excluded, so its own import has to run eagerly.
    "noisy.py": "import noisy_dep\n",
    "app.py": textwrap.dedent(
        """
        import lazy_mod
        import eager_mod
        import pkg.dotted
        from pkg import fromed
        import noisy
        """
    ),
}


@lazy_imports_supported
class EndToEndTest(AnalysisFileTest):
    """Runs in a subprocess: the lazy imports mode is interpreter-global."""

    def setUp(self) -> None:
        super().setUp()
        self.tree = self.tmp / "tree"
        (self.tree / "pkg").mkdir(parents=True)
        for name, source in SOURCES.items():
            (self.tree / name).write_text(source)

        # "app" and "noisy" are absent from LAZY_ELIGIBLE so they run eagerly
        # and the filter gets to decide on the imports inside them.
        self.analysis = self.write_analysis(
            {
                "LAZY_ELIGIBLE": {
                    "lazy_mod": [],
                    "noisy_dep": [],
                    "pkg": [],
                    "pkg.dotted": [],
                    "pkg.fromed": [],
                },
                "LOAD_IMPORTS_EAGERLY": ["noisy"],
            }
        )

    def run_driver(self, **env_extra: str) -> dict[str, object]:
        root = str(Path(lifeguard.__file__).parent.parent)
        self.assertTrue(
            (Path(root) / "lifeguard_lazy_imports").is_dir(),
            f"the driver needs both packages importable from {root}",
        )
        env = dict(os.environ)
        env.pop(DISABLE_ENV_VAR, None)
        env.update(env_extra)
        result = subprocess.run(
            [
                sys.executable,
                "-I",
                "-c",
                DRIVER.format(
                    package_root=root, tree=str(self.tree), analysis=self.analysis
                ),
            ],
            cwd=self.tmp,
            capture_output=True,
            encoding="utf-8",
            env=env,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_each_import_shape_gets_the_analysed_verdict(self) -> None:
        report = self.run_driver()
        self.assertTrue(report["enabled"])
        self.assertEqual(report["mode"], "all")
        self.assertEqual(
            report["deferred"], ["lazy_mod", "pkg", "pkg.dotted", "pkg.fromed"]
        )
        # eager_mod is not lazy-eligible; noisy_dep is, but "noisy" imports it
        # and "noisy" is in LOAD_IMPORTS_EAGERLY.
        self.assertEqual(report["executed"], ["app", "eager_mod", "noisy", "noisy_dep"])
        self.assertEqual(report["resolved"], 1)

    def test_the_kill_switch_leaves_the_interpreter_alone(self) -> None:
        report = self.run_driver(**{DISABLE_ENV_VAR: "1"})
        self.assertFalse(report["enabled"])
        self.assertEqual(report["mode"], "normal")
        self.assertEqual(report["deferred"], [])
