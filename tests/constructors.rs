/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use lifeguard::test_lib::*;

    #[test]
    fn test_unsafe_init_called() {
        let code = r#"
import foo

class A:
    def __init__(self):
        foo.x = 42

a = A()  # E: unsafe-function-call
"#;
        check(code);
    }

    /// A class's own `__new__` runs on instantiation just as its `__init__`
    /// does. The cache-backed path covers this in `tests/cache.rs`; this pins
    /// the direct path, whose candidate set used to omit the own `__new__`.
    #[test]
    fn test_unsafe_new_called() {
        let code = r#"
import foo

class A:
    def __new__(cls):
        foo.x = 42
        return super().__new__(cls)

a = A()  # E: unsafe-function-call
"#;
        check(code);
    }

    /// A subclass without its own `__init__` runs the one it inherits.
    #[test]
    fn test_inherited_init_called() {
        let code = r#"
import foo

class Base:
    def __init__(self):
        foo.x = 42

class Sub(Base):
    pass

s = Sub()  # E: unsafe-function-call
"#;
        check(code);
    }

    #[test]
    fn test_inherited_init_from_an_imported_base_called() {
        let base = r#"
import foo

class Base:
    def __init__(self):
        foo.x = 42
"#;
        let leaf = r#"
from base import Base

class Leaf(Base):
    pass

Leaf()  # E: unsafe-function-call
"#;
        check_all(vec![("base", base), ("leaf", leaf)]);
    }

    /// An override that never calls `super().__init__()` hides the base's.
    #[test]
    fn test_overriding_init_hides_inherited_init() {
        let code = r#"
import foo

class Base:
    def __init__(self):
        foo.x = 42

class Sub(Base):
    def __init__(self):
        pass

s = Sub()
"#;
        check(code);
    }

    /// `NullHandler` inherits `Handler.__init__`, which only registers the
    /// handler for shutdown flushing.
    #[test]
    fn test_logging_null_handler_stays_safe() {
        let code = r#"
import logging

handler = logging.NullHandler()
"#;
        check(code);
    }

    #[test]
    fn test_unsafe_new_not_called() {
        let code = r#"
import foo

class A:
    def __new__(cls):
        foo.x = 42
        return super().__new__(cls)
"#;
        check(code);
    }

    #[test]
    fn test_unsafe_init_not_called() {
        let code = r#"
import foo

class A:
    def __init__(self):
        foo.x = 42
"#;
        check(code);
    }

    #[test]
    fn test_safe_init_unsafe_body() {
        let code = r#"
import foo

class A:
    foo.x = 42  # E: imported-module-assignment

    def __init__(self):
        pass

a = A() # no error
"#;
        check(code);
    }

    #[test]
    fn test_metaclass_called() {
        let code = r#"
REGISTRY = {}

class Meta:
    def __new__(cls, name, bases, attrs):
        REGISTRY[name] = cls

class A(metaclass=Meta):
    pass

a = A()
"#;
        check(code);
    }

    #[test]
    fn test_metaclass_not_called() {
        let code = r#"
REGISTRY = {}

class Meta:
    def __new__(cls, name, bases, attrs):
        REGISTRY[name] = cls

class A(metaclass=Meta):
    pass
"#;
        check(code);
    }

    #[test]
    fn test_unsafe_post_init_called() {
        // __post_init__ is called by dataclass-generated __init__
        let code = r#"
import foo

class A:
    def __post_init__(self):
        foo.x = 42

a = A()  # E: unsafe-function-call
"#;
        check(code);
    }

    #[test]
    fn test_unsafe_post_init_not_called() {
        let code = r#"
import foo

class A:
    def __post_init__(self):
        foo.x = 42
"#;
        check(code);
    }

    #[test]
    fn test_metaclass_init() {
        // Mark a class unsafe if its metaclass.__init__ has unsafe behaviour
        let code = r#"
from foo import REGISTRY

class Meta:
    def __init__(cls, name, bases, attrs):
        REGISTRY[name] = cls

class A(metaclass=Meta):  # E: unsafe-function-call
    pass

a = A()  # E: unsafe-function-call
"#;
        check(code);
    }

    /// The metaclass also runs for a class that only inherits it from a base.
    #[test]
    fn test_inherited_metaclass_runs_at_class_creation() {
        let code = r#"
from foo import REGISTRY

class Meta(type):
    def __new__(mcs, name, bases, attrs):
        cls = super().__new__(mcs, name, bases, attrs)
        REGISTRY[name] = cls
        return cls

class Base(metaclass=Meta):  # E: unsafe-function-call
    pass

class Robot(Base):  # E: unsafe-function-call
    pass
"#;
        check(code);
    }

    /// `type.__new__(mcs, ...)` runs nothing more than `super().__new__(...)` does.
    #[test]
    fn test_metaclass_calling_type_new_directly_stays_safe() {
        let code = r#"
class Meta(type):
    def __new__(mcs, name, bases, attrs):
        return type.__new__(mcs, name, bases, attrs)

    def __init__(cls, name, bases, attrs):
        type.__init__(cls, name, bases, attrs)

class Base(metaclass=Meta):
    pass
"#;
        check(code);
    }

    #[test]
    fn test_metaclass_writing_its_own_module_stays_safe() {
        let code = r#"
REGISTRY = {}

class Meta(type):
    def __new__(mcs, name, bases, attrs):
        cls = super().__new__(mcs, name, bases, attrs)
        REGISTRY[name] = cls
        return cls

class Base(metaclass=Meta):
    pass

class Robot(Base):
    pass
"#;
        check(code);
    }

    /// `Base.__init_subclass__` runs at the `class A(Base)` statement itself,
    /// before anything instantiates `A`. This is the registry pattern: defining
    /// the subclass is what registers it.
    #[test]
    fn test_init_subclass_runs_at_class_creation() {
        let code = r#"
import foo

class Base:
    def __init_subclass__(cls):
        foo.x = 42

class A(Base):  # E: unsafe-function-call
    pass
"#;
        check(code);
    }

    /// The registry pattern as it appears in practice: the base is imported,
    /// and defining the subclass is the whole point of the import.
    #[test]
    fn test_init_subclass_from_an_imported_base() {
        let base = r#"
import foo

class Base:
    def __init_subclass__(cls):
        foo.registry = cls
"#;
        let leaf = r#"
from base import Base

class Leaf(Base):  # E: unsafe-function-call
    pass
"#;
        check_all(vec![("base", base), ("leaf", leaf)]);
    }

    /// A class's own `__init_subclass__` runs for its subclasses, never at its
    /// own class statement, because `type.__new__` calls
    /// `super().__init_subclass__`.
    #[test]
    fn test_own_init_subclass_does_not_run_for_itself() {
        let code = r#"
import foo

class Base:
    pass

class A(Base):
    def __init_subclass__(cls):
        foo.x = 42

class B(A):  # E: unsafe-function-call
    pass
"#;
        check(code);
    }

    /// `Base[int]` evaluates to an alias whose `__mro_entries__` puts `Base` in
    /// the MRO, so its `__init_subclass__` runs as for a plain `Base`.
    #[test]
    fn test_init_subclass_through_a_subscripted_generic_base() {
        let base = r#"
from typing import Generic, TypeVar

T = TypeVar("T")
REG = []

class Base(Generic[T]):
    def __init_subclass__(cls, **kw):
        super().__init_subclass__(**kw)
        REG.append(cls)
"#;
        let plugin = r#"
from base import Base

class Plugin(Base[int]):  # E: unsafe-function-call
    pass
"#;
        check_all(vec![("base", base), ("plugin", plugin)]);
    }

    #[test]
    fn test_inherited_metaclass_through_a_subscripted_generic_base() {
        let base = r#"
from typing import Generic, TypeVar

T = TypeVar("T")
REG = []

class Meta(type):
    def __init__(cls, name, bases, attrs):
        super().__init__(name, bases, attrs)
        REG.append(cls)

class Base(Generic[T], metaclass=Meta):
    pass
"#;
        let plugin = r#"
from base import Base

class Plugin(Base[int]):  # E: unsafe-function-call
    pass
"#;
        check_all(vec![("base", base), ("plugin", plugin)]);
    }

    #[test]
    fn test_safe_init_subclass_is_not_an_error() {
        let code = r#"
class Base:
    def __init_subclass__(cls):
        pass

class A(Base):
    pass
"#;
        check(code);
    }

    /// A base or metaclass named through a package re-export is the class it
    /// re-exports.
    #[test]
    fn test_class_creation_through_a_reexported_base() {
        let pkg = r#"
from pkg.impl import Base, Meta  # noqa: F401
"#;
        let impl_ = r#"
import foo

class Base:
    def __init_subclass__(cls):
        foo.registry = cls

class Meta(type):
    def __init__(cls, name, bases, attrs):
        foo.registry = cls
"#;
        let leaf = r#"
import pkg
from pkg import Base, Meta

class ByAttribute(pkg.Base):  # E: unsafe-function-call
    pass

class ByName(Base):  # E: unsafe-function-call
    pass

class ByMetaclass(metaclass=Meta):  # E: unsafe-function-call
    pass
"#;
        check_all(vec![("pkg", pkg), ("pkg.impl", impl_), ("leaf", leaf)]);
    }

    /// `unittest` re-exports `TestCase` from `unittest.case`, so its hook is reached too.
    #[test]
    fn test_unittest_test_case_subclass_stays_safe() {
        let code = r#"
import unittest

class MyTest(unittest.TestCase):
    pass
"#;
        check(code);
    }

    /// `TestCase.__init_subclass__` only resets two class attributes.
    #[test]
    fn test_test_case_subclass_stays_safe() {
        let code = r#"
from unittest.case import TestCase

class MyTest(TestCase):
    pass
"#;
        check(code);
    }

    /// `logging.Handler.__init__` only sets up the handler's own state.
    #[test]
    fn test_logging_handler_stays_safe() {
        let code = r#"
import logging

handler = logging.Handler()
"#;
        check(code);
    }
}
