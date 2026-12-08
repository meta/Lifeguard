# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

from __future__ import annotations

import sys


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
            module = sys.modules.get(dep)
            if module is None or getattr(
                getattr(module, "__spec__", None), "_initializing", False
            ):
                return True
        return False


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
