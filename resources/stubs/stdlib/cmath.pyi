"""
This module provides access to mathematical functions for complex
numbers.
"""

from typing import Final, SupportsComplex, SupportsFloat, SupportsIndex, TypeAlias

e: Final[float]
pi: Final[float]
inf: Final[float]
infj: Final[complex]
nan: Final[float]
nanj: Final[complex]
tau: Final[float]

_F: TypeAlias = SupportsFloat | SupportsIndex
_C: TypeAlias = SupportsComplex | SupportsFloat | SupportsIndex | complex | float | int

def acos(z: _C, /) -> complex:
    """Return the arc cosine of z."""
    no_effects()
def acosh(z: _C, /) -> complex:
    """Return the inverse hyperbolic cosine of z."""
    no_effects()
def asin(z: _C, /) -> complex:
    """Return the arc sine of z."""
    no_effects()
def asinh(z: _C, /) -> complex:
    """Return the inverse hyperbolic sine of z."""
    no_effects()
def atan(z: _C, /) -> complex:
    """Return the arc tangent of z."""
    no_effects()
def atanh(z: _C, /) -> complex:
    """Return the inverse hyperbolic tangent of z."""
    no_effects()
def cos(z: _C, /) -> complex:
    """Return the cosine of z."""
    no_effects()
def cosh(z: _C, /) -> complex:
    """Return the hyperbolic cosine of z."""
    no_effects()
def exp(z: _C, /) -> complex:
    """Return the exponential value e**z."""
    no_effects()
def isclose(a: _C, b: _C, *, rel_tol: SupportsFloat = 1e-09, abs_tol: SupportsFloat = 0.0) -> bool:
    """
    Determine whether two complex numbers are close in value.

      rel_tol
        maximum difference for being considered "close", relative to the
        magnitude of the input values
      abs_tol
        maximum difference for being considered "close", regardless of the
        magnitude of the input values

    Return True if a is close in value to b, and False otherwise.

    For the values to be considered close, the difference between them must be
    smaller than at least one of the tolerances.

    -inf, inf and NaN behave similarly to the IEEE 754 Standard. That is, NaN is
    not close to anything, even itself. inf and -inf are only close to themselves.
    """
    no_effects()
def isinf(z: _C, /) -> bool:
    """Checks if the real or imaginary part of z is infinite."""
    no_effects()
def isnan(z: _C, /) -> bool:
    """Checks if the real or imaginary part of z not a number (NaN)."""
    no_effects()
def log(z: _C, base: _C = ..., /) -> complex:
    """
    log(z[, base]) -> the logarithm of z to the given base.

    If the base is not specified, returns the natural logarithm (base e) of z.
    """
    no_effects()
def log10(z: _C, /) -> complex:
    """Return the base-10 logarithm of z."""
    no_effects()
def phase(z: _C, /) -> float:
    """Return argument, also known as the phase angle, of a complex."""
    no_effects()
def polar(z: _C, /) -> tuple[float, float]:
    """
    Convert a complex from rectangular coordinates to polar coordinates.

    r is the distance from 0 and phi the phase angle.
    """
    no_effects()
def rect(r: _F, phi: _F, /) -> complex:
    """Convert from polar coordinates to rectangular coordinates."""
    no_effects()
def sin(z: _C, /) -> complex:
    """Return the sine of z."""
    no_effects()
def sinh(z: _C, /) -> complex:
    """Return the hyperbolic sine of z."""
    no_effects()
def sqrt(z: _C, /) -> complex:
    """Return the square root of z."""
    no_effects()
def tan(z: _C, /) -> complex:
    """Return the tangent of z."""
    no_effects()
def tanh(z: _C, /) -> complex:
    """Return the hyperbolic tangent of z."""
    no_effects()
def isfinite(z: _C, /) -> bool:
    """Return True if both the real and imaginary parts of z are finite, else False."""
    no_effects()
