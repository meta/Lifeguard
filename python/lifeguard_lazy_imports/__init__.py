# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""Install a PEP 810 import filter from Lifeguard's analysis.

Call ``initialize(path)`` before importing the application and starting threads.
Only subsequent imports can be deferred. Regenerate the analysis when the program
or its dependencies change; see ``docs/runtime_integration.md`` for filter rules.
"""

from __future__ import annotations

import os
import sys
import threading
from collections.abc import Callable
from typing import Literal, TypeGuard

__all__ = ["initialize"]

MIN_PYTHON: tuple[int, int] = (3, 15)
DISABLE_ENV_VAR: str = "LIFEGUARD_DISABLE_LAZY_IMPORTS"
_INITIALIZE_LOCK = threading.Lock()


def _is_initialized(name: str) -> bool:
    module = sys.modules.get(name)
    return module is not None and not getattr(
        getattr(module, "__spec__", None), "_initializing", False
    )


class _EagerImports:
    """``name in self`` means it is unknown or has an unmet dependency."""

    def __init__(self, eligible: dict[str, list[str]]) -> None:
        self._eligible = {name: tuple(deps) for name, deps in eligible.items()}

    def __contains__(self, name: str) -> bool:
        deps = self._eligible.get(name)
        if deps is None:
            return True
        # Do not cache loaded dependencies: sys.modules entries can be removed,
        # blocked with None, or replaced by a new initializing module.
        for dep in deps:
            if not _is_initialized(dep):
                return True
        return False


class _LifeguardFilter:
    """PEP 810 callback: True permits deferral, False requires eager loading.

    One interpreter retains this instance until its filter is replaced. Imports
    in different threads share it; each installation reports at most one failure.
    """

    def __init__(
        self,
        eager: _EagerImports,
        load_imports_eagerly: frozenset[str],
        analyzed: frozenset[str] | None = None,
    ) -> None:
        self._eager = eager
        self._load_imports_eagerly = load_imports_eagerly
        # Without it, every name in a from-import is checked as a submodule.
        self._analyzed = analyzed
        self._reported_failure = False
        self._reported_failure_lock = threading.Lock()

    def __call__(
        self,
        importing_module: str | None,
        imported_module: str,
        fromlist: tuple[str, ...] | None,
    ) -> bool:
        try:
            if (
                importing_module is None
                or importing_module in self._load_imports_eagerly
            ):
                return False
            if fromlist:
                if (
                    not _is_initialized(imported_module)
                    and imported_module in self._eager
                ):
                    return False
                for name in fromlist:
                    if name == "*" or self._is_ineligible_submodule(
                        imported_module, f"{imported_module}.{name}"
                    ):
                        return False
            elif imported_module in self._eager:
                return False
            # Match Cinder's immediate-parent guard for dotted imports.
            parent = imported_module.rpartition(".")[0]
            if parent and parent in self._load_imports_eagerly:
                return False
            # Deferring a child can also defer executing its package initializers.
            while parent:
                if not _is_initialized(parent) and parent in self._eager:
                    return False
                parent = parent.rpartition(".")[0]
            return True
        except Exception as exc:
            self._report_failure_once(exc)
            return False

    def _is_ineligible_submodule(self, package: str, name: str) -> bool:
        # An analyzed package's submodules were analyzed with it; other names are attributes.
        if (
            self._analyzed is not None
            and package in self._analyzed
            and name not in self._analyzed
        ):
            return False
        return name in self._eager

    def _report_failure_once(self, exc: Exception) -> None:
        with self._reported_failure_lock:
            if self._reported_failure:
                return
            self._reported_failure = True
        # Reporting can re-enter the filter; do not hold the lock while writing.
        _warn("filter failed, importing eagerly", exc)


def _is_module_list(value: object) -> TypeGuard[list[str]]:
    return isinstance(value, list) and all(isinstance(name, str) for name in value)


def _load_analysis(
    path: str | os.PathLike[str],
) -> tuple[_EagerImports, frozenset[str], frozenset[str] | None]:
    with open(path, "rb") as handle:
        data = handle.read()
    # Analyzers before MessagePack output wrote JSON.
    if data.lstrip()[:1] == b"{":
        import json

        analysis = json.loads(data)
    else:
        import ormsgpack

        analysis = ormsgpack.unpackb(data)
    if not isinstance(analysis, dict):
        raise ValueError("analysis must be a MessagePack map or JSON object")
    eligible = analysis.get("LAZY_ELIGIBLE")
    if not isinstance(eligible, dict):
        raise ValueError("analysis has no LAZY_ELIGIBLE object")
    for name, deps in eligible.items():
        if (
            not isinstance(name, str)
            or not isinstance(deps, list)
            or any(not isinstance(dep, str) for dep in deps)
        ):
            raise ValueError(
                "LAZY_ELIGIBLE must map module names to lists of module names"
            )
    eager_modules = analysis.get("LOAD_IMPORTS_EAGERLY")
    if not _is_module_list(eager_modules):
        raise ValueError("LOAD_IMPORTS_EAGERLY must be a list of module names")
    # Absent from analyses written before the analyzer emitted it.
    ineligible = analysis.get("LAZY_INELIGIBLE")
    if ineligible is not None and not _is_module_list(ineligible):
        raise ValueError("LAZY_INELIGIBLE must be a list of module names")
    analyzed = None if ineligible is None else frozenset(eligible).union(ineligible)
    return _EagerImports(eligible), frozenset(eager_modules), analyzed


def _warn(message: str, exc: Exception | None = None) -> None:
    """Best-effort diagnostics; formatting or writing must not break an import."""
    try:
        detail = f": {exc}" if exc is not None else ""
        print(f"lifeguard: {message}{detail}", file=sys.stderr)
    except Exception:
        pass


def _parse_mode(mode: str) -> Literal["all", "normal"]:
    if mode == "all":
        return "all"
    if mode == "normal":
        return "normal"
    raise ValueError("mode must be 'all' or 'normal'")


def _install_filter(
    filt: _LifeguardFilter,
    mode: Literal["all", "normal"],
    previous_filter: Callable[..., bool] | None,
) -> list[tuple[str, Exception | None]]:
    """Install under the configuration lock; return diagnostics for later reporting."""
    previous_mode = sys.get_lazy_imports()
    try:
        # The filter must precede the mode switch so no import is unchecked.
        sys.set_lazy_imports_filter(filt)
        sys.set_lazy_imports(mode)
    except Exception as exc:
        failures: list[tuple[str, Exception | None]] = [
            ("lazy imports not enabled", exc)
        ]
        try:
            sys.set_lazy_imports(previous_mode)
        except Exception as restore_error:
            failures.append(
                ("could not restore previous lazy-import mode", restore_error)
            )
        try:
            mode_restored = sys.get_lazy_imports() == previous_mode
        except Exception as read_error:
            failures.append(("could not read lazy-import mode", read_error))
            mode_restored = False
        if not mode_restored:
            # Without this filter, the changed mode would defer imports unchecked.
            failures.append(
                ("kept Lifeguard's filter because the mode was not restored", None)
            )
            return failures
        try:
            sys.set_lazy_imports_filter(previous_filter)
        except Exception as restore_error:
            failures.append(
                ("could not restore previous lazy-import filter", restore_error)
            )
        return failures
    return []


def initialize(path: str | os.PathLike[str], *, mode: str = "all") -> bool:
    """Install Lifeguard's filter and the requested lazy-import mode.

    ``"all"`` permits implicit lazy imports; ``"normal"`` respects explicit lazy
    syntax and ``__lazy_modules__`` opt-ins without globally enabling deferral.
    Returns True on installation, False on unsupported Python or any failure.

    Failures are reported to stderr on a best-effort basis. A failed installation
    restores the previous mode, and the previous filter only once the mode is back;
    otherwise Lifeguard's filter stays installed. Restoration failures are reported.
    ``LIFEGUARD_DISABLE_LAZY_IMPORTS=1`` silently leaves configuration untouched.

    Configure at startup, before application imports and threads. Calls here are
    serialized, but direct calls to the sys configuration APIs are not coordinated.
    """
    if os.environ.get(DISABLE_ENV_VAR) == "1":
        return False
    if sys.version_info < MIN_PYTHON:
        _warn("lazy imports not enabled: need Python 3.15 or newer")
        return False
    try:
        requested_mode = _parse_mode(mode)
        eager, load_imports_eagerly, analyzed = _load_analysis(path)
        filt = _LifeguardFilter(eager, load_imports_eagerly, analyzed)
        with _INITIALIZE_LOCK:
            # Keep the displaced callback alive in this frame until after unlocking.
            previous_filter = sys.get_lazy_imports_filter()
            failures = _install_filter(filt, requested_mode, previous_filter)
    except Exception as exc:
        _warn("lazy imports not enabled", exc)
        return False

    # stderr can be user code that re-enters initialize(); release the lock first.
    for message, exc in failures:
        _warn(message, exc)
    return not failures


def __getattr__(name: str) -> str:
    # Source checkouts have no distribution metadata; importing the runtime
    # must not require an installed wheel.
    if name == "__version__":
        import importlib.metadata

        try:
            version = importlib.metadata.version("lifeguard-lazy-imports")
        except importlib.metadata.PackageNotFoundError:
            raise AttributeError(name) from None
        globals()["__version__"] = version
        return version
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
