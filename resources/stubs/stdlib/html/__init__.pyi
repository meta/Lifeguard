import re

__all__ = ["escape", "unescape"]

def escape(s: str, quote: bool = True) -> str: no_effects()
def unescape(s: str) -> str: no_effects()
def _replace_charref(s: re.Match[str]) -> str: ...
