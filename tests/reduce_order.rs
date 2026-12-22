/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The reduce merges library caches in manifest order; two libraries that ship
//! different files for one module must give the same verdicts in every order.

#[cfg(test)]
mod tests {
    use itertools::Itertools;
    use lifeguard::pyrefly::module_name::ModuleName;
    use lifeguard::test_lib::PathRun;
    use lifeguard::test_lib::assert_analyses_agree;
    use lifeguard::test_lib::map_libraries;
    use lifeguard::test_lib::verbose_test_options;

    type Library<'a> = Vec<(&'a str, &'a str)>;

    #[test]
    fn a_conflicting_metaclass_counts_in_every_cache_order() {
        let meta = "registry = []\nclass Registering(type):\n    def __init__(cls, name, bases, ns):\n        registry.append(cls)\nclass Quiet(type):\n    pass\n";
        let run = assert_every_order_agrees(&[
            vec![("meta", meta)],
            vec![(
                "pkg",
                "from meta import Registering\nclass Base(metaclass=Registering):\n    pass\n",
            )],
            vec![(
                "pkg",
                "from meta import Quiet\nclass Base(metaclass=Quiet):\n    pass\n",
            )],
            vec![("app", "from pkg import Base\nclass Sub(Base):\n    pass\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "either `pkg` may be the one loaded, so `Sub` may run the registering metaclass"
        );
    }

    #[test]
    fn a_conflicting_metaclass_constructor_counts_in_every_cache_order() {
        let loud = "from reg import registry\nclass Loud(type):\n    def __init__(cls, *args):\n        registry.append(cls)\nclass Base(metaclass=Loud):\n    def __init__(self):\n        pass\n";
        let quiet = "class Quiet(type):\n    def __init__(cls, *args):\n        pass\nclass Base(metaclass=Quiet):\n    def __init__(self):\n        pass\n";
        let run = assert_every_order_agrees(&[
            vec![("reg", "registry = []\n")],
            vec![("pkg", loud)],
            vec![("pkg", quiet)],
            vec![("pkg", loud)],
            vec![("app", "from pkg import Base\nBase()\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "either `pkg` may be the one loaded, so `Base()` may run the registering metaclass"
        );
    }

    #[test]
    fn a_registering_base_counts_in_every_cache_order_whatever_the_base_names() {
        for (quiet, loud) in [("Quiet", "Loud"), ("Calm", "Loud")] {
            let bases = format!(
                "registry = []\nclass {quiet}:\n    def __init_subclass__(cls):\n        pass\nclass {loud}:\n    def __init_subclass__(cls):\n        registry.append(cls)\n"
            );
            let quiet_first = format!(
                "from bases import {quiet}, {loud}\nclass Base({quiet}, {loud}):\n    pass\n"
            );
            let loud_first = format!(
                "from bases import {quiet}, {loud}\nclass Base({loud}, {quiet}):\n    pass\n"
            );
            let run = assert_every_order_agrees(&[
                vec![("bases", bases.as_str())],
                vec![("pkg", quiet_first.as_str())],
                vec![("pkg", loud_first.as_str())],
                vec![("app", "from pkg import Base\nclass Sub(Base):\n    pass\n")],
            ]);
            assert!(
                !is_lazy_eligible(&run, "app"),
                "{quiet}/{loud}: the `pkg` that lists `{loud}` first registers `Sub`"
            );
        }
    }

    #[test]
    fn a_registering_inherited_method_counts_in_every_cache_order_whatever_the_base_names() {
        for (quiet, loud) in [("Quiet", "Loud"), ("Calm", "Loud")] {
            let bases = format!(
                "registry = []\nclass {quiet}:\n    @classmethod\n    def setup(cls):\n        pass\nclass {loud}:\n    @classmethod\n    def setup(cls):\n        registry.append(cls)\n"
            );
            let quiet_first = format!(
                "from bases import {quiet}, {loud}\nclass Base({quiet}, {loud}):\n    pass\n"
            );
            let loud_first = format!(
                "from bases import {quiet}, {loud}\nclass Base({loud}, {quiet}):\n    pass\n"
            );
            let run = assert_every_order_agrees(&[
                vec![("bases", bases.as_str())],
                vec![("pkg", quiet_first.as_str())],
                vec![("pkg", loud_first.as_str())],
                vec![("app", "from pkg import Base\nBase.setup()\n")],
            ]);
            assert!(
                !is_lazy_eligible(&run, "app"),
                "{quiet}/{loud}: the `pkg` that lists `{loud}` first makes `Base.setup` register"
            );
        }
    }

    #[test]
    fn a_metaclass_one_definition_declares_does_not_hide_an_inherited_one() {
        let meta = "registry = []\nclass Registering(type):\n    def __init__(cls, name, bases, ns):\n        registry.append(cls)\nclass Quiet(type):\n    pass\nclass Parent(metaclass=Registering):\n    pass\n";
        let run = assert_every_order_agrees(&[
            vec![("meta", meta)],
            vec![(
                "pkg",
                "from meta import Quiet\nclass Base(metaclass=Quiet):\n    pass\n",
            )],
            vec![(
                "pkg",
                "from meta import Parent\nclass Base(Parent):\n    pass\n",
            )],
            vec![("app", "from pkg import Base\nclass Sub(Base):\n    pass\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "the `pkg` without a metaclass inherits the registering one, which `Sub` runs"
        );
    }

    #[test]
    fn a_method_one_definition_declares_does_not_hide_an_inherited_one() {
        let bases = "registry = []\nclass Parent:\n    @classmethod\n    def setup(cls):\n        registry.append(cls)\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases)],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    @classmethod\n    def setup(cls):\n        pass\n",
            )],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    pass\n",
            )],
            vec![
                ("app", "from pkg import Base\nBase.setup()\n"),
                (
                    "sub_app",
                    "from pkg import Base\nclass Sub(Base):\n    pass\nSub.setup()\n",
                ),
            ],
        ]);
        for module in ["app", "sub_app"] {
            assert!(
                !is_lazy_eligible(&run, module),
                "{module}: the `pkg` without `setup` inherits the registering one"
            );
        }
    }

    #[test]
    fn a_decorator_one_definition_declares_does_not_hide_an_inherited_one() {
        let bases = "registry = []\nclass Parent:\n    @classmethod\n    def register(cls, name):\n        def wrap(f):\n            registry.append(f)\n            return f\n        return wrap\n";
        let quiet = "from bases import Parent\nclass Base(Parent):\n    @classmethod\n    def register(cls, name):\n        def wrap(f):\n            return f\n        return wrap\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases)],
            vec![("pkg", quiet)],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    pass\n",
            )],
            vec![(
                "app",
                "from pkg import Base\n@Base.register(\"x\")\ndef handler():\n    pass\n",
            )],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "the `pkg` without `register` inherits the registering one"
        );
    }

    #[test]
    fn a_metaclass_creation_method_one_definition_declares_does_not_hide_an_inherited_one() {
        let registering = "registry = []\nclass Registering(type):\n    def __init__(cls, name, bases, ns):\n        registry.append(cls)\n";
        let quiet = "from registering import Registering\nclass Meta(Registering):\n    def __init__(cls, name, bases, ns):\n        pass\n";
        let run = assert_every_order_agrees(&[
            vec![("registering", registering)],
            vec![("meta", quiet)],
            vec![(
                "meta",
                "from registering import Registering\nclass Meta(Registering):\n    pass\n",
            )],
            vec![(
                "app",
                "from meta import Meta\nclass Sub(metaclass=Meta):\n    pass\n",
            )],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "the `meta` without `__init__` inherits the registering one, which creating `Sub` runs"
        );
    }

    #[test]
    fn an_init_subclass_one_definition_declares_does_not_hide_an_inherited_one() {
        let bases = "registry = []\nclass Parent:\n    def __init_subclass__(cls):\n        registry.append(cls)\n";
        let quiet = "from bases import Parent\nclass Base(Parent):\n    def __init_subclass__(cls):\n        pass\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases)],
            vec![("pkg", quiet)],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    pass\n",
            )],
            vec![("app", "from pkg import Base\nclass Sub(Base):\n    pass\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "the `pkg` without `__init_subclass__` inherits the registering one, which `Sub` runs"
        );
    }

    #[test]
    fn a_constructor_one_definition_declares_does_not_hide_an_inherited_one() {
        let bases = "registry = []\nclass Parent:\n    def __init__(self):\n        registry.append(self)\n";
        let quiet = "from bases import Parent\nclass Base(Parent):\n    def __init__(self):\n        pass\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases)],
            vec![("pkg", quiet)],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    pass\n",
            )],
            vec![("app", "from pkg import Base\nBase()\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "the `pkg` without `__init__` inherits the registering one, which `Base()` runs"
        );
    }

    #[test]
    fn a_constructor_one_definition_declares_over_the_builtin_one_clears() {
        let run = assert_every_order_agrees(&[
            vec![(
                "pkg",
                "class Base:\n    def __init__(self):\n        pass\n",
            )],
            vec![("pkg", "class Base:\n    pass\n")],
            vec![("app", "from pkg import Base\nBase()\n")],
        ]);
        assert!(
            is_lazy_eligible(&run, "app"),
            "the `pkg` without `__init__` runs `object.__init__`"
        );
    }

    #[test]
    fn an_inherited_constructor_one_definition_declares_does_not_hide_its_base() {
        let bases = "registry = []\nclass Parent:\n    def __init__(self):\n        registry.append(self)\n";
        let quiet = "from bases import Parent\nclass Base(Parent):\n    def __init__(self):\n        pass\nclass Child(Base):\n    pass\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases)],
            vec![("pkg", quiet)],
            vec![(
                "pkg",
                "from bases import Parent\nclass Base(Parent):\n    pass\nclass Child(Base):\n    pass\n",
            )],
            vec![("app", "from pkg import Child\nChild()\n")],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "`Child` inherits `Base.__init__`, which the other `pkg` lacks, so it runs the registering one"
        );
    }

    #[test]
    fn a_record_without_the_class_does_not_make_its_methods_partial() {
        let bases = "registry = []\nclass Parent:\n    @classmethod\n    def setup(cls):\n        registry.append(cls)\n";
        let quiet = "class Base:\n    @classmethod\n    def setup(cls):\n        pass\n";
        let overriding = "from bases import Parent\nclass Base(Parent):\n    @classmethod\n    def setup(cls):\n        pass\n";
        let run = assert_every_order_agrees(&[
            vec![("bases", bases), ("quiet", quiet)],
            vec![("pkg", overriding)],
            vec![("pkg", overriding)],
            vec![("pkg", "from quiet import Base\n")],
            vec![("app", "from pkg import Base\nBase.setup()\n")],
        ]);
        assert!(
            is_lazy_eligible(&run, "app"),
            "every `Base` that `pkg` defines overrides `setup` quietly, as does the one it re-exports"
        );
    }

    #[test]
    fn a_conflicting_mutated_param_position_matches_in_every_cache_order() {
        let run = assert_every_order_agrees(&[
            vec![("config", "settings = object()\n")],
            vec![("pkg", "def configure(a, b):\n    b.enabled = True\n")],
            vec![("pkg", "def configure(b, a=None):\n    b.enabled = True\n")],
            vec![(
                "app",
                "from pkg import configure\nfrom config import settings\nconfigure(settings, 0)\n",
            )],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "one `pkg` mutates the first argument, which is the imported `settings`"
        );
    }

    #[test]
    fn a_conflicting_forwarded_param_position_matches_in_every_cache_order() {
        let run = assert_every_order_agrees(&[
            vec![("config", "settings = object()\n")],
            vec![("mut", "def mutate(x):\n    x.enabled = True\n")],
            vec![(
                "pkg",
                "from mut import mutate\ndef configure(a, b):\n    mutate(b)\n",
            )],
            vec![(
                "pkg",
                "from mut import mutate\ndef configure(b, a=None):\n    mutate(b)\n",
            )],
            vec![(
                "app",
                "from pkg import configure\nfrom config import settings\nconfigure(settings, 0)\n",
            )],
        ]);
        assert!(
            !is_lazy_eligible(&run, "app"),
            "one `pkg` forwards the first argument, the imported `settings`, to a mutator"
        );
    }

    /// Reduce `libraries` in every order and require one outcome; returns it. Each library
    /// is mapped once, and orders differing only in which of two identical libraries comes
    /// first are reduced once.
    fn assert_every_order_agrees(libraries: &[Library<'_>]) -> PathRun {
        let options = verbose_test_options();
        let mapped = map_libraries(libraries);
        let same_as: Vec<usize> = libraries
            .iter()
            .map(|library| libraries.iter().position(|other| other == library).unwrap())
            .collect();
        let identity: Vec<usize> = (0..libraries.len()).collect();
        let expected = mapped.reduce(&identity, &options);
        // The first permutation is the identity.
        for order in (0..libraries.len())
            .permutations(libraries.len())
            .unique_by(|order| order.iter().map(|&i| same_as[i]).collect::<Vec<_>>())
            .skip(1)
        {
            assert_analyses_agree(
                &format!("order {order:?}"),
                &expected,
                &mapped.reduce(&order, &options),
            );
        }
        expected
    }

    fn is_lazy_eligible(run: &PathRun, module: &str) -> bool {
        run.analysis()
            .output
            .lazy_eligible
            .contains_key(&ModuleName::from_str(module))
    }
}
