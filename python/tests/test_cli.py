# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import lifeguard
from lifeguard_lazy_imports import initialize
from lifeguard_lazy_imports.__main__ import get_lifeguard_bin, main


class CliTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.scripts = self.tmp / "scripts"
        self.user_scripts = self.tmp / "user-scripts"
        self.scripts.mkdir()
        self.user_scripts.mkdir()
        self.enterContext(mock.patch("sysconfig.get_config_var", return_value=""))
        self.enterContext(
            mock.patch("sysconfig.get_preferred_scheme", return_value="test-user")
        )
        self.enterContext(
            mock.patch(
                "sysconfig.get_path",
                side_effect=lambda name, **kwargs: str(
                    self.user_scripts if kwargs else self.scripts
                ),
            )
        )

    def test_alias_exposes_the_same_initializer(self) -> None:
        self.assertIs(lifeguard.initialize, initialize)

    def test_environment_script_takes_precedence_over_user_script(self) -> None:
        (self.scripts / "lifeguard").touch()
        (self.user_scripts / "lifeguard").touch()
        self.assertEqual(get_lifeguard_bin(), str(self.scripts / "lifeguard"))

    def test_user_script_and_path_fallback(self) -> None:
        self.assertEqual(get_lifeguard_bin(), "lifeguard")
        (self.user_scripts / "lifeguard").touch()
        self.assertEqual(get_lifeguard_bin(), str(self.user_scripts / "lifeguard"))

    def test_platform_executable_suffix_and_missing_suffix(self) -> None:
        (self.scripts / "lifeguard.exe").touch()
        with mock.patch("sysconfig.get_config_var", return_value=".exe"):
            self.assertEqual(get_lifeguard_bin(), str(self.scripts / "lifeguard.exe"))
        (self.scripts / "lifeguard").touch()
        with mock.patch("sysconfig.get_config_var", return_value=None):
            self.assertEqual(get_lifeguard_bin(), str(self.scripts / "lifeguard"))

    def test_arguments_and_exit_code_are_forwarded(self) -> None:
        argv = ["lifeguard", "a b", "snowman-☃", "*.py"]
        result = subprocess.CompletedProcess(argv, 23)
        with mock.patch.object(sys, "argv", argv):
            with mock.patch("subprocess.run", return_value=result) as run:
                with self.assertRaises(SystemExit) as raised:
                    main()
        self.assertEqual(raised.exception.code, 23)
        run.assert_called_once_with(argv)
