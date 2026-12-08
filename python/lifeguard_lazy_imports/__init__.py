# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import sys
import threading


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


def _warn(message: str, exc: Exception | None = None) -> None:
    """Best-effort diagnostics; formatting or writing must not break an import."""
    try:
        detail = f": {exc}" if exc is not None else ""
        print(f"lifeguard: {message}{detail}", file=sys.stderr)
    except Exception:
        pass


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
