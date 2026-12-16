from _typeshed import MaybeNone, SupportsItems, SupportsKeysAndGetItem
from collections.abc import Container, Iterable
from types import GenericAlias
from typing import Any, Generic, TypeVar, overload
from typing_extensions import deprecated

__all__ = ["CookieError", "BaseCookie", "SimpleCookie"]

_T = TypeVar("_T")

@overload
def _quote(str: None) -> None: no_effects()
@overload
def _quote(str: str) -> str: ...

@overload
def _unquote(str: None) -> None: no_effects()
@overload
def _unquote(str: str) -> str: ...

class CookieError(Exception): ...

class Morsel(dict[str, Any], Generic[_T]):
    @property
    def value(self) -> str | MaybeNone: no_effects()
    @property
    def coded_value(self) -> _T | MaybeNone: no_effects()
    @property
    def key(self) -> str | MaybeNone: no_effects()
    def __init__(self) -> None: no_effects()
    def copy(self) -> Morsel[_T]: ...
    def set(self, key: str, val: str, coded_val: _T) -> None: mutation()
    def setdefault(self, key: str, val: str | None = None) -> str: mutation()
    # The dict update can also get a keywords argument so this is incompatible
    def update(self, values: Iterable[tuple[str, str]] | SupportsKeysAndGetItem[str, str]) -> None: mutation()  # type: ignore[override]
    def isReservedKey(self, K: str) -> bool: no_effects()
    def output(self, attrs: Container[str] | None = None, header: str = "Set-Cookie:") -> str: no_effects()
    __str__ = output
    @deprecated("Deprecated; will be removed in Python 3.19. Use `output()` instead.")
    def js_output(self, attrs: Container[str] | None = None) -> str: no_effects()
    def OutputString(self, attrs: Container[str] | None = None) -> str: no_effects()
    def __eq__(self, morsel: object) -> bool: ...
    def __setitem__(self, K: str, V: Any) -> None: ...
    def __class_getitem__(cls, item: Any, /) -> GenericAlias:
        """
        Represent a PEP 585 generic type

        E.g. for t = list[int], t.__origin__ is list and t.__args__ is (int,).
        """
        ...

class BaseCookie(dict[str, Morsel[_T]], Generic[_T]):
    def __init__(self, input: str | SupportsItems[str, str | Morsel[Any]] | None = None) -> None: no_effects()
    def value_decode(self, val: str) -> tuple[_T, str]: no_effects()
    def value_encode(self, val: _T) -> tuple[str, str]: no_effects()
    def output(self, attrs: Container[str] | None = None, header: str = "Set-Cookie:", sep: str = "\r\n") -> str: no_effects()
    __str__ = output
    @deprecated("Deprecated; will be removed in Python 3.19. Use `output()` instead.")
    def js_output(self, attrs: Container[str] | None = None) -> str: no_effects()
    def load(self, rawdata: str | SupportsItems[str, str | Morsel[Any]]) -> None: mutation()
    def __setitem__(self, key: str, value: str | Morsel[_T]) -> None: ...

class SimpleCookie(BaseCookie[str]): ...
