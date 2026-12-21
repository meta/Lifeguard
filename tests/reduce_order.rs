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
