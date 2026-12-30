/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Cross-path parity: the whole-program and incremental analyses are supposed to
//! be one analysis differing only in scheduling, so any fixture should produce
//! the same output through either.
//!
//! Each test runs its modules through the whole-program path and through the
//! map/reduce path at one, two and three shards. Sharding is the part that
//! matters: at one shard the map phase still sees every module, so nothing
//! crosses a library boundary. Splitting the same modules forces the facts
//! through serialization, missing-import obligations, and the merge.

#[cfg(test)]
mod tests {
    use lifeguard::pyrefly::module_name::ModuleName;
    use lifeguard::runner::Options;
    use lifeguard::test_lib::CacheDelivery;
    use lifeguard::test_lib::ParityFixture;
    use lifeguard::test_lib::PathRun;
    use lifeguard::test_lib::Shards;
    use lifeguard::test_lib::assert_analyses_agree;
    use lifeguard::test_lib::assert_failing;
    use lifeguard::test_lib::assert_passing;
    use lifeguard::test_lib::assert_paths_agree;
    use lifeguard::test_lib::assert_paths_agree_sharded;
    use lifeguard::test_lib::assert_paths_agree_sharded_with_options;
    use lifeguard::test_lib::partition_modules;
    use lifeguard::test_lib::path_differences;
    use lifeguard::test_lib::run_incremental_analysis;
    use lifeguard::test_lib::run_incremental_analysis_on_groups;
    use lifeguard::test_lib::run_lifeguard_analysis;
    use lifeguard::test_lib::run_whole_program_path;
    use lifeguard::test_lib::verbose_test_options;
    use starlark_map::small_set::SmallSet;

    /// Assert the star-import gap precisely, so that any new unknown failures
    /// still show up.
    fn assert_star_import_gap(modules: &Vec<(&str, &str)>) {
        let differences = path_differences(modules, &[1, 2, 3]);

        let diverging: Vec<usize> = differences.iter().map(|(count, _)| *count).collect();
        assert_eq!(
            diverging,
            vec![2, 3],
            "one shard can expand the star locally, so the gap needs a split to appear",
        );
        for (count, difference) in &differences {
            assert!(
                difference.starts_with("passing modules:"),
                "{count} shards: expected a passing-module difference, got: {difference}",
            );
            // Located by content and relative position rather than by matching
            // the rendered label, so reformatting the message cannot turn this
            // into an assertion that quietly checks nothing.
            let whole_program = difference.find(r#"["app", "starbase", "starmid"]"#);
            let incremental = difference.find(r#"["starbase", "starmid"]"#);
            assert!(
                matches!((whole_program, incremental), (Some(w), Some(i)) if w < i),
                "{count} shards: expected whole-program to pass `app` and incremental to fail it \
                 (conservative, not a false-safe), got: {difference}",
            );
        }
    }

    #[test]
    fn mixed_safe_and_unsafe_modules_agree() {
        let safe_module = r#"
            def greet(name):
                return name
        "#;
        let unsafe_module = r#"
            import os

            result = os.environ['HOME']

            def helper():
                return result
        "#;
        let importer = r#"
            from safe_module import greet
            from unsafe_module import helper
        "#;
        let has_finalizer = r#"
            class Leaker:
                def __del__(self):
                    pass
        "#;
        let uses_exec = r#"
            exec('x = 1')
        "#;
        let main = r#"
            from importer import greet

            def main():
                return greet('world')
        "#;
        assert_paths_agree_sharded(&[
            ("safe_module", safe_module),
            ("unsafe_module", unsafe_module),
            ("importer", importer),
            ("has_finalizer", has_finalizer),
            ("uses_exec", uses_exec),
            ("main", main),
        ]);
    }

    #[test]
    fn cross_module_call_chain_agrees() {
        // A call chain that has to be resolved across shard boundaries: `app`
        // calls into `mid`, which calls into `base`.
        let base = r#"
            def leaf():
                return 1
        "#;
        let mid = r#"
            from base import leaf

            def middle():
                return leaf()
        "#;
        let app = r#"
            from mid import middle

            value = middle()
        "#;
        assert_paths_agree_sharded(&[("base", base), ("mid", mid), ("app", app)]);
    }

    #[test]
    fn unsafe_call_chain_agrees() {
        // The same shape, but the leaf has an import-time side effect, so the
        // verdict has to propagate back up through the shards.
        let base = r#"
            import os

            def leaf():
                return os.environ['HOME']
        "#;
        let mid = r#"
            from base import leaf

            def middle():
                return leaf()
        "#;
        let app = r#"
            from mid import middle

            value = middle()
        "#;
        assert_paths_agree_sharded(&[("base", base), ("mid", mid), ("app", app)]);
    }

    #[test]
    fn import_cycle_agrees() {
        let cycle_a = r#"
            import cycle_b

            def a():
                return 1
        "#;
        let cycle_b = r#"
            import cycle_a

            def b():
                return 2
        "#;
        let cycle_user = r#"
            import cycle_a
        "#;
        assert_paths_agree_sharded(&[
            ("cycle_a", cycle_a),
            ("cycle_b", cycle_b),
            ("cycle_user", cycle_user),
        ]);
    }

    #[test]
    fn package_init_cycle_agrees() {
        // Closed only by `from mining.taxonomy import ...`, which runs `mining/__init__`.
        let judge = r#"
            from mining.taxonomy import OUTCOMES
            def classify():
                pass
        "#;
        assert_paths_agree_sharded(&[
            ("mining", "from mining.miner import classify"),
            ("mining.miner", "from judges.miner_judge import classify"),
            ("mining.taxonomy", "OUTCOMES = ()"),
            ("judges", "from judges.miner_judge import classify"),
            ("judges.miner_judge", judge),
        ]);
    }

    /// Verbose, so the comparison covers implicit imports: the packages that bind
    /// `sub` and the module reading `pkg.sub` land in different libraries.
    #[test]
    fn submodule_name_bound_by_package_agrees() {
        let fixture: &[(&str, &str)] = &[
            ("app", "import pkg, pkg2\nV = pkg.sub.X + pkg2.sub.X"),
            ("pkg", "import _impl\nsub = _impl"),
            ("pkg.sub", "X = 1"),
            ("pkg2", "import _impl as sub"),
            ("pkg2.sub", "X = 3"),
            ("_impl", "X = 2"),
        ];
        assert_paths_agree_sharded_with_options(fixture, &verbose_test_options());
    }

    #[test]
    fn module_scope_side_effects_agree() {
        let plain = r#"
            VALUE = 1
        "#;
        let reads_sys_modules = r#"
            import sys

            mod = sys.modules['plain']
        "#;
        let calls_exec = r#"
            exec('y = 2')
        "#;
        let mutates_import = r#"
            import plain

            plain.VALUE = 2
        "#;
        assert_paths_agree_sharded(&[
            ("plain", plain),
            ("reads_sys_modules", reads_sys_modules),
            ("calls_exec", calls_exec),
            ("mutates_import", mutates_import),
        ]);
    }

    #[test]
    fn two_hop_cross_library_forwarding_agrees() {
        // `app` passes an imported module to `midlib.forward`, which forwards it
        // again to `sinklib.sink`, which mutates it. Neither hop can see the
        // next one's library, so the reduce has to complete the forwarding
        // fixpoint that `compute_mutated_params` runs within a library.
        let other = r#"
            VALUE = 1
        "#;
        let sinklib = r#"
            def sink(x):
                x.attr = 1
        "#;
        let midlib = r#"
            from sinklib import sink

            def forward(y):
                sink(y)
        "#;
        let app = r#"
            import other
            from midlib import forward

            forward(other)
        "#;
        assert_paths_agree_sharded(&[
            ("other", other),
            ("sinklib", sinklib),
            ("midlib", midlib),
            ("app", app),
        ]);
    }

    /// `forward` already mutates `x` locally, which must not stop its callers'
    /// forwarding into `y` reaching the reduce, where `sinklib` is visible.
    const PARTLY_LOCAL_MUTATOR: &str = r#"
        from sinklib import sink

        def mutate(x):
            x.attr = 1

        def forward(x, y):
            mutate(x)
            sink(y)

        def outer(b):
            forward({}, b)
    "#;

    #[test]
    fn forwarding_into_a_partly_local_mutator_agrees() {
        let other = r#"
            VALUE = 1
        "#;
        let sinklib = r#"
            def sink(x):
                x.attr = 1
        "#;
        let app = r#"
            import other
            from implib import outer

            outer(other)
        "#;
        assert_paths_agree_sharded(&[
            ("other", other),
            ("sinklib", sinklib),
            ("implib", PARTLY_LOCAL_MUTATOR),
            ("app", app),
        ]);
    }

    #[test]
    fn module_scope_call_into_a_partly_local_mutator_agrees() {
        let other = r#"
            VALUE = 1
        "#;
        let sinklib = r#"
            def sink(x):
                x.attr = 1
        "#;
        let app = r#"
            import other
            from implib import forward

            forward({}, other)
        "#;
        let modules = [
            ("other", other),
            ("sinklib", sinklib),
            ("implib", PARTLY_LOCAL_MUTATOR),
            ("app", app),
        ];
        let options = verbose_test_options();
        let whole_program = run_whole_program_path(&modules[..], &options);
        // `app` shares `implib`'s library, so the call is a candidate, not a
        // forwarding record.
        let split = run_incremental_analysis_on_groups(
            &[
                vec![modules[0]],
                vec![modules[1]],
                vec![modules[2], modules[3]],
            ],
            CacheDelivery::Serialized,
            &options,
        );
        assert_analyses_agree("`app` beside `implib`", &whole_program, &split);
    }

    #[test]
    fn assigned_alias_direct_call_agrees() {
        // The alias is callable in both paths, so both must see that calling it
        // mutates the imported module.
        let other = r#"
            VALUE = 1
        "#;
        let implib = r#"
            def mutate(x):
                x.attr = 1

            alias = mutate
        "#;
        let app = r#"
            import other
            from implib import alias

            alias(other)
        "#;
        assert_paths_agree_sharded(&[("other", other), ("implib", implib), ("app", app)]);
    }

    #[test]
    fn assigned_alias_of_a_class_constructor_agrees() {
        let other = r#"
            VALUE = 1
        "#;
        let implib = r#"
            class Registry:
                def __init__(self, x):
                    x.attr = 1

            Alias = Registry
        "#;
        let app = r#"
            import other
            from implib import Alias

            Alias(other)
        "#;
        assert_paths_agree_sharded(&[("other", other), ("implib", implib), ("app", app)]);
    }

    #[test]
    fn reexported_class_constructor_agrees() {
        let other = r#"
            VALUE = 1
        "#;
        let implib = r#"
            class Registry:
                def __init__(self, x):
                    x.attr = 1
        "#;
        let facade = r#"
            from implib import Registry
        "#;
        let app = r#"
            import other
            from facade import Registry

            Registry(other)
        "#;
        assert_paths_agree_sharded(&[
            ("other", other),
            ("implib", implib),
            ("facade", facade),
            ("app", app),
        ]);
    }

    #[test]
    fn three_hop_cross_library_forwarding_agrees() {
        // Three hops, so the reduce cannot settle this in one pass: confirming
        // `relay` needs `forward` already known to mutate, which needs `sink`.
        // Each library sees exactly one hop.
        let other = r#"
            VALUE = 1
        "#;
        let sinklib = r#"
            def sink(x):
                x.attr = 1
        "#;
        let midlib = r#"
            from sinklib import sink

            def forward(y):
                sink(y)
        "#;
        let relaylib = r#"
            from midlib import forward

            def relay(z):
                forward(z)
        "#;
        let app = r#"
            import other
            from relaylib import relay

            relay(other)
        "#;
        assert_paths_agree_sharded(&[
            ("other", other),
            ("sinklib", sinklib),
            ("midlib", midlib),
            ("relaylib", relaylib),
            ("app", app),
        ]);
    }

    #[test]
    fn submodule_shadowed_by_a_package_definition_agrees() {
        let pkg = r#"
            try:
                from pkg.driver import driver
            except ImportError:
                driver = None
        "#;
        assert_paths_agree_sharded(&[
            ("pkg", pkg),
            ("pkg.driver", "driver = 1"),
            ("app", "import pkg.driver as drv"),
        ]);
    }

    #[test]
    fn parent_fallback_shadowing_agrees() {
        // `pkg.sub` is a real module, so `import pkg.sub` must resolve exactly.
        // A shard holding `pkg` but not `pkg.sub` can only resolve the import to
        // the parent, and the reduce has to refine that once the exact module
        // shows up. Committing the parent early would attach the dependency to
        // the wrong module.
        let pkg = r#"
            PARENT = 1
        "#;
        let pkg_sub = r#"
            import os

            CHILD = os.environ['HOME']
        "#;
        let app = r#"
            import pkg.sub

            value = pkg.sub.CHILD
        "#;
        assert_paths_agree_sharded(&[("pkg", pkg), ("pkg.sub", pkg_sub), ("app", app)]);
    }

    #[test]
    fn ambiguous_from_import_agrees() {
        // `from pkg import thing` is ambiguous in a shard that has `pkg` but not
        // `pkg.thing`: it could be a submodule or an attribute of `pkg`. Here it
        // is a submodule, so the reduce must resolve it to one once both are
        // present. `attr` is the other reading, kept alongside so a fix that
        // simply treats every ambiguous name as a submodule fails.
        let pkg = r#"
            attr = 1
        "#;
        let pkg_thing = r#"
            import os

            VALUE = os.environ['HOME']
        "#;
        let app = r#"
            from pkg import thing
            from pkg import attr
        "#;
        assert_paths_agree_sharded(&[("pkg", pkg), ("pkg.thing", pkg_thing), ("app", app)]);
    }

    /// KNOWN GAP (T288043164) -- star-import expansion.
    #[test]
    fn star_import_is_a_known_gap() {
        let starbase = r#"
            def helper():
                return 1

            VALUE = 2
        "#;
        let starmid = r#"
            from starbase import *
        "#;
        let app = r#"
            from starmid import helper

            value = helper()
        "#;
        assert_star_import_gap(&vec![
            ("starbase", starbase),
            ("starmid", starmid),
            ("app", app),
        ]);
    }

    /// The same gap as [`star_import_is_a_known_gap`], with the star-imported
    /// symbol unsafe rather than safe. Kept separate because the two exercise
    /// different verdicts once the reduce can discharge the obligation.
    #[test]
    fn star_import_of_unsafe_symbol_is_a_known_gap() {
        let starbase = r#"
            import os

            def helper():
                return os.environ['HOME']
        "#;
        let starmid = r#"
            from starbase import *
        "#;
        let app = r#"
            from starmid import helper

            value = helper()
        "#;
        assert_star_import_gap(&vec![
            ("starbase", starbase),
            ("starmid", starmid),
            ("app", app),
        ]);
    }

    #[test]
    fn inherited_method_agrees() {
        // Calling `Sub.method` resolves through the MRO to a base class in
        // another module, so the reduce has to complete the linearization from
        // cached class bases rather than from a local class table.
        let base = r#"
            class Base:
                def method(self):
                    return 1
        "#;
        let sub = r#"
            from base import Base

            class Sub(Base):
                pass
        "#;
        let app = r#"
            from sub import Sub

            value = Sub().method()
        "#;
        assert_paths_agree_sharded(&vec![("base", base), ("sub", sub), ("app", app)]);
    }

    #[test]
    fn inherited_unsafe_method_agrees() {
        let base = r#"
            import os

            class Base:
                def method(self):
                    return os.environ['HOME']
        "#;
        let sub = r#"
            from base import Base

            class Sub(Base):
                pass
        "#;
        let app = r#"
            from sub import Sub

            value = Sub().method()
        "#;
        assert_paths_agree_sharded(&vec![("base", base), ("sub", sub), ("app", app)]);
    }

    #[test]
    fn overriding_method_shadows_base_agrees() {
        // The override must win over the inherited method in both paths; the
        // reduce walks the MRO only when the class has no entry of its own.
        let base = r#"
            class Base:
                def method(self):
                    return 1
        "#;
        let sub = r#"
            import os
            from base import Base

            class Sub(Base):
                def method(self):
                    return os.environ['HOME']
        "#;
        let app = r#"
            from sub import Sub

            value = Sub().method()
        "#;
        assert_paths_agree_sharded(&vec![("base", base), ("sub", sub), ("app", app)]);
    }

    #[test]
    fn own_init_subclass_does_not_clear_base_init_subclass_agrees() {
        // `Leaf`'s own hook only runs for its subclasses, so it can't clear `Base`'s
        let base = r#"
            import foo

            class Base:
                def __init_subclass__(cls):
                    foo.registry = cls
        "#;
        let leaf = r#"
            from base import Base

            class Leaf(Base):
                def __init_subclass__(cls):
                    pass
        "#;
        assert_paths_agree(&[("base", base), ("leaf", leaf)], &[1]);
    }

    #[test]
    fn re_export_chain_agrees() {
        let origin = r#"
            import os

            def thing():
                return os.environ['HOME']
        "#;
        let hop_one = r#"
            from origin import thing
        "#;
        let hop_two = r#"
            from hop_one import thing
        "#;
        let app = r#"
            from hop_two import thing

            value = thing()
        "#;
        assert_paths_agree_sharded(&[
            ("origin", origin),
            ("hop_one", hop_one),
            ("hop_two", hop_two),
            ("app", app),
        ]);
    }

    #[test]
    fn helper_calling_re_exported_mutator_agrees() {
        let hooks_impl = r#"
            HOOKS = []

            def register(hook):
                HOOKS.append(hook)
        "#;
        let hooks = r#"
            from hooks_impl import register
        "#;
        let app = r#"
            import hooks

            def register_later(hook):
                hooks.register(hook)

            register_later(print)
        "#;
        assert_paths_agree_sharded(&[("hooks_impl", hooks_impl), ("hooks", hooks), ("app", app)]);
    }

    #[test]
    fn re_exported_parameterized_decorator_agrees_in_one_library() {
        // Split across libraries, the reduce still verifies the decorator through the
        // re-export's copied verdict, which lacks the nested `wrap`.
        let deco_impl = r#"
            REGISTRY = []

            def register(name):
                def wrap(f):
                    REGISTRY.append(f)
                    return f
                return wrap
        "#;
        let deco = r#"
            from deco_impl import register
        "#;
        let app = r#"
            from deco import register

            @register("f")
            def f():
                pass
        "#;
        assert_paths_agree(
            &[("deco_impl", deco_impl), ("deco", deco), ("app", app)],
            &[1],
        );
    }

    #[test]
    fn re_export_cycle_agrees() {
        // A cycle in the re-export graph: both paths resolve chains, and both
        // have to terminate rather than loop.
        let cyc_a = r#"
            from cyc_b import thing
        "#;
        let cyc_b = r#"
            from cyc_a import thing
        "#;
        let app = r#"
            from cyc_a import thing
        "#;
        assert_paths_agree_sharded(&[("cyc_a", cyc_a), ("cyc_b", cyc_b), ("app", app)]);
    }

    /// Whole-program reads a re-export whose source no module provides (a native
    /// extension, say) as safe, since there is no body to run.
    #[test]
    fn call_through_a_re_export_of_an_absent_module_agrees() {
        let hop = r#"
            from _native_ext import leaf, register
        "#;
        let app = r#"
            import hop

            def helper():
                return hop.leaf()

            hop.leaf()
            helper()

            @hop.register(1)
            def registered():
                pass
        "#;
        assert_paths_agree_sharded(&[("hop", hop), ("app", app)]);
    }

    /// A bundled stub and a source-DB `.pyi` are both in the merge, so a call
    /// re-exported from either keeps its verdict rather than reading as bodiless.
    #[test]
    fn call_through_a_re_export_of_a_stub_stays_unsafe() {
        let modules = vec![
            ("ext", "def f() -> None: ..."),
            ("hop", "from ext import f\nfrom os import chdir"),
            ("app_ext", "import hop\nhop.f()"),
            ("app_os", "import hop\nhop.chdir('/')"),
        ];
        let fixture = ParityFixture::new(&modules).with_stubs(&["ext"]);
        let options = verbose_test_options();
        assert_failing(
            run_whole_program_path(fixture, &options).analysis(),
            vec!["app_ext", "app_os"],
        );
        for count in 1..=4 {
            assert_failing(
                run_incremental_analysis(fixture, Shards::new(count), &options).analysis(),
                vec!["app_ext", "app_os"],
            );
        }
    }

    #[test]
    fn single_hop_cross_library_mutation_agrees() {
        // The one-hop version of the gap above, kept as a live assertion: `app`
        // passes an imported module straight into the mutating callee, which the
        // reduce does resolve through cached mutation candidates. Together the
        // two tests pin where the boundary sits.
        let other = r#"
            VALUE = 1
        "#;
        let sinklib = r#"
            def sink(x):
                x.attr = 1
        "#;
        let app = r#"
            import other
            from sinklib import sink

            sink(other)
        "#;
        assert_paths_agree_sharded(&[("other", other), ("sinklib", sinklib), ("app", app)]);
    }

    /// Attribute access on a class from another module.
    ///
    /// Accessing `PATTERN` is unsafe, since it triggers an unsafe getter,
    /// but we cannot know that when reading `fix_features.py` at map time.
    #[test]
    fn property_access_agrees_across_a_shard_boundary() {
        let feature_base = r#"
            class Features(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def PATTERN(self):
                    self.update_mapping()
                    return " | ".join([str(f) for f in iter(self)])
        "#;
        let fix_features = r#"
            from feature_base import Features

            class FixFeatures:
                features = Features()
                PATTERN = features.PATTERN
        "#;
        assert_paths_agree_sharded(&[
            ("feature_base", feature_base),
            ("fix_features", fix_features),
        ]);
    }

    /// The re-exporting package sits in another shard from the subclass.
    #[test]
    fn reexported_base_agrees_across_a_shard_boundary() {
        let reg = "items = []";
        let pkg = "from pkg.impl import Base  # noqa: F401";
        let impl_ = r#"
            import reg

            class Base:
                def __init_subclass__(cls):
                    reg.items.append(cls)
        "#;
        let leaf = r#"
            import pkg

            class Leaf(pkg.Base):
                pass
        "#;
        assert_paths_agree_sharded(&[
            ("reg", reg),
            ("pkg", pkg),
            ("pkg.impl", impl_),
            ("leaf", leaf),
        ]);
    }

    const UNSAFE_PROPERTY_BASE: &str = r#"
        class Base(set):
            mapping = {}

            def update_mapping(self):
                self.mapping = dict([(f.name, f) for f in iter(self)])

            @property
            def value(self):
                self.update_mapping()
                return 1
    "#;

    /// An unsafe getter on a base class, read through a subclass's instance, runs on
    /// both paths, whichever module or shard defines the base.
    #[test]
    fn an_inherited_property_getter_runs_across_a_shard_boundary() {
        let features = r#"
            from base import Base

            class Features(Base):
                pass
        "#;
        let fix_features = r#"
            from features import Features

            class FixFeatures:
                features = Features()
                VALUE = features.value
        "#;
        let modules = vec![
            ("base", UNSAFE_PROPERTY_BASE),
            ("features", features),
            ("fix_features", fix_features),
        ];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["fix_features"]);
    }

    /// The same inherited getter, with the base and the read in one module.
    #[test]
    fn an_inherited_property_getter_runs_in_its_own_module() {
        let features = format!(
            "{UNSAFE_PROPERTY_BASE}{}",
            r#"
        class Features(Base):
            pass

        features = Features()
        VALUE = features.value
    "#
        );
        let modules = vec![("features", features.as_str())];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["features"]);
    }

    /// A subclass method of the same name shadows the base's property, so no getter runs;
    /// and an inherited getter that touches nothing shared stays safe.
    #[test]
    fn a_method_shadowed_or_safe_inherited_property_stays_safe() {
        let base = r#"
            class Base(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def PATTERN(self):
                    self.update_mapping()
                    return 1

                @property
                def value(self):
                    return 1
        "#;
        let reader = r#"
            from base import Base

            class Shadow(Base):
                def PATTERN(self):
                    return 2

            class Plain(Base):
                pass

            shadow = Shadow()
            PATTERN = shadow.PATTERN
            plain = Plain()
            VALUE = plain.value
        "#;
        let modules = vec![("base", base), ("reader", reader)];
        assert_paths_agree_sharded(&modules);
        assert_passing(&run_lifeguard_analysis(&modules), vec!["base", "reader"]);
    }

    /// A helper's reads reach the reduce only through its verdict, so the getter is checked
    /// when the base is in the helper's own module.
    #[test]
    fn an_inherited_getter_read_in_a_helper_runs_when_the_helper_does() {
        let reader = format!(
            "{UNSAFE_PROPERTY_BASE}{}",
            r#"
        class Child(Base):
            pass

        def read():
            obj = Child()
            return obj.value

        VALUE = read()
    "#
        );
        let modules = vec![("other", "X = 1"), ("reader", reader.as_str())];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["reader"]);
    }

    #[test]
    fn a_safe_inherited_getter_or_plain_attribute_read_in_a_helper_stays_safe() {
        let reader = r#"
            class Base:
                limit = 3

                @property
                def value(self):
                    return 1

            class Child(Base):
                pass

            def read():
                obj = Child()
                return obj.value + obj.limit

            VALUE = read()
        "#;
        let modules = vec![("other", "X = 1"), ("reader", reader)];
        assert_paths_agree_sharded(&modules);
        assert_passing(&run_lifeguard_analysis(&modules), vec!["other", "reader"]);
    }

    #[test]
    fn an_inherited_getter_runs_through_a_re_exported_class() {
        let model = r#"
            from base import Base

            class Child(Base):
                pass
        "#;
        let reader = r#"
            from facade import Child

            obj = Child()
            VALUE = obj.value
        "#;
        let modules = vec![
            ("base", UNSAFE_PROPERTY_BASE),
            ("model", model),
            ("facade", "from model import Child"),
            ("reader", reader),
        ];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["reader"]);
    }

    /// A bare annotation adds to `__annotations__` but binds nothing, so the base's getter runs.
    #[test]
    fn an_annotation_does_not_shadow_an_inherited_getter() {
        let reader = r#"
            from base import Base

            class Child(Base):
                value: int

            obj = Child()
            VALUE = obj.value
        "#;
        let modules = vec![("base", UNSAFE_PROPERTY_BASE), ("reader", reader)];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["reader"]);
    }

    #[test]
    fn an_annotation_before_a_getter_does_not_hide_it() {
        let reader = r#"
            class Holder(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                value: int

                @property
                def value(self):
                    self.update_mapping()
                    return 1

            obj = Holder()
            VALUE = obj.value
        "#;
        let modules = vec![("other", "X = 1"), ("reader", reader)];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["reader"]);
    }

    #[test]
    fn a_method_shadows_an_inherited_getter_across_libraries() {
        let child = r#"
            from base import Base

            class Child(Base):
                def value(self):
                    return 2
        "#;
        let reader = r#"
            from child import Child

            obj = Child()
            VALUE = obj.value
        "#;
        let modules = vec![
            ("base", UNSAFE_PROPERTY_BASE),
            ("child", child),
            ("reader", reader),
        ];
        assert_paths_agree_sharded(&modules);
        assert_passing(
            &run_lifeguard_analysis(&modules),
            vec!["base", "child", "reader"],
        );
    }

    /// A rare false unsafe on both paths: a class attribute does not hide a base's getter, since
    /// the reduce seeing one would need every class's assignments in the cache.
    #[test]
    fn a_class_attribute_does_not_shadow_an_inherited_getter() {
        let child = r#"
            from base import Base

            class Child(Base):
                value = 1
        "#;
        let reader = r#"
            from child import Child

            obj = Child()
            VALUE = obj.value
        "#;
        let modules = vec![
            ("base", UNSAFE_PROPERTY_BASE),
            ("child", child),
            ("reader", reader),
        ];
        assert_paths_agree_sharded(&modules);
        assert_failing(&run_lifeguard_analysis(&modules), vec!["reader"]);
    }

    #[test]
    fn inherited_property_is_checked_in_each_library_class_variant() {
        let bases = r#"
            class Safe:
                def value(self):
                    return 1

            class Unsafe(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def value(self):
                    self.update_mapping()
                    return 1
        "#;
        let shadowed = "from bases import Safe, Unsafe\nclass Child(Safe, Unsafe): pass";
        let unshadowed = "from bases import Unsafe\nclass Child(Unsafe): pass";
        let reader = "from model import Child\nobj = Child()\nVALUE = obj.value";
        let run = run_incremental_analysis_on_groups(
            &[
                vec![("bases", bases)],
                vec![("model", shadowed)],
                vec![("model", unshadowed)],
                vec![("reader", reader)],
            ],
            CacheDelivery::Serialized,
            &verbose_test_options(),
        );
        assert_failing(run.analysis(), vec!["reader"]);
    }

    /// The other half of the property case: a getter that touches nothing shared
    /// is safe, and reading it must stay safe on both paths. Without this, a
    /// discharge that emitted an error for every recorded access -- rather than
    /// only for a property whose getter has an unsafe verdict -- would still pass
    /// the test above.
    #[test]
    fn safe_property_access_agrees_across_a_shard_boundary() {
        let holder_base = r#"
            class Holder:
                @property
                def value(self):
                    return 1
        "#;
        let reader = r#"
            from holder_base import Holder

            holder = Holder()
            VALUE = holder.value
        "#;
        let modules = vec![("holder_base", holder_base), ("reader", reader)];
        assert_paths_agree_sharded(&modules);
        assert_passing(
            &run_lifeguard_analysis(&modules),
            vec!["holder_base", "reader"],
        );
    }

    /// The reduce uses the stub-only `make() -> C` annotation to recover the
    /// unsafe property across shards. The paths now disagree only on whether
    /// `factory.make` is an unsafe or unknown call.
    #[test]
    fn stub_declared_factory_return_differs_only_in_the_call_kind() {
        let impl_mod = r#"
            class C(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def p(self):
                    self.update_mapping()
                    return 1
        "#;
        let factory = r#"
            from impl_mod import C

            def make() -> C: ...
        "#;
        let app = r#"
            from factory import make

            obj = make()
            value = obj.p
        "#;
        let modules = vec![("impl_mod", impl_mod), ("factory", factory), ("app", app)];
        let differences = path_differences(
            ParityFixture::new(&modules).with_stubs(&["factory"]),
            &[1, 2, 3],
        );

        let diverging: Vec<usize> = differences.iter().map(|(count, _)| *count).collect();
        assert_eq!(
            diverging,
            vec![2, 3],
            "one shard keeps the stub and its caller in one library, so the gap needs a split",
        );
        for (count, difference) in &differences {
            assert!(
                difference.starts_with("aggregated errors:"),
                "{count} shards: expected an error-set difference, got: {difference}",
            );
            // The property error must appear on both sides: its absence was the
            // false-safe this fixture was written for.
            assert_eq!(
                difference.matches("UnsafeMethodCall impl_mod.C.p").count(),
                2,
                "{count} shards: both paths must report the property, got: {difference}",
            );
            assert!(
                difference.contains("UnsafeFunctionCall factory.make")
                    && difference.contains("UnknownFunctionCall factory.make"),
                "{count} shards: expected the call kind to be the only difference, \
                 got: {difference}",
            );
        }
    }

    /// The same recovery has to survive a re-export between the caller and the
    /// factory. The map records the return type against `factory.make`, but the
    /// candidate's receiver names the alias `facade.make`.
    #[test]
    fn a_reexported_factory_still_recovers_the_property() {
        let impl_mod = r#"
            class C(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def p(self):
                    self.update_mapping()
                    return 1
        "#;
        let factory = r#"
            from impl_mod import C

            def make() -> C: ...
        "#;
        let facade = r#"
            from factory import make
        "#;
        let app = r#"
            from facade import make

            obj = make()
            value = obj.p
        "#;
        let modules = vec![
            ("impl_mod", impl_mod),
            ("factory", factory),
            ("facade", facade),
            ("app", app),
        ];
        let differences = path_differences(
            ParityFixture::new(&modules).with_stubs(&["factory"]),
            &[1, 2, 3],
        );

        for (count, difference) in &differences {
            assert_eq!(
                difference.matches("UnsafeMethodCall impl_mod.C.p").count(),
                2,
                "{count} shards: both paths must report the property through the \
                 re-export, got: {difference}",
            );
        }
    }

    /// A `__main__` guard only runs in the module the binary starts from, and
    /// only the reduce knows which that is. So the map analyzes the guard body
    /// and marks what it produces, and the reduce drops the marked facts
    /// everywhere except the entry module.
    ///
    /// `mixed` is the precision half: a filter that dropped a non-entry
    /// module's facts wholesale would still give `library` the right verdict,
    /// and only an unguarded error in the same module says otherwise.
    #[test]
    fn main_guard_facts_apply_only_to_the_entry_module() {
        let unsafe_guard = r#"
            def _run():
                raise RuntimeError("boom")

            if __name__ == "__main__":
                _run()
        "#;
        let mixed = r#"
            def _run():
                raise RuntimeError("boom")

            _run()

            if __name__ == "__main__":
                _run()
        "#;
        let modules = vec![
            ("entry", unsafe_guard),
            ("library", unsafe_guard),
            ("mixed", mixed),
        ];

        let (passing, failing) = verdicts_with_entry_as_main(&modules, Shards::new(1));

        assert_eq!(
            failing,
            vec!["entry".to_owned(), "mixed".to_owned()],
            "the entry module runs its guard, and `mixed` fails on its unguarded call",
        );
        assert!(
            passing.contains(&"library".to_owned()),
            "the same code in a non-entry module never runs: {passing:?}",
        );
    }

    /// `ExecCall` is a `force_imports_eager_overrides` record rather than an
    /// error, and it lands in a different output field, so the filter has to
    /// reach it separately.
    #[test]
    fn main_guard_eager_overrides_apply_only_to_the_entry_module() {
        let exec_in_guard = r#"
            if __name__ == "__main__":
                exec("x = 1")
        "#;
        let modules = vec![("entry", exec_in_guard), ("library", exec_in_guard)];

        let options = entry_as_main_options();
        assert_paths_agree_sharded_with_options(&modules, &options);
        let run = run_serialized(&modules, Shards::new(1), &options);

        let eager: Vec<String> = sorted_names(&run.analysis().output.load_imports_eagerly);
        assert_eq!(
            eager,
            vec!["entry".to_owned()],
            "only the entry module actually reaches its `exec`",
        );
    }

    /// An import written only inside a `__main__` guard is not a dependency of
    /// any module but the entry one -- the body never runs there, so nothing has
    /// to be loaded eagerly for it. Unlike a `def`-local import, this needs no
    /// call analysis to establish: a function defined inside the guard is never
    /// even defined.
    ///
    /// An edge is a set member, not an occurrence, so its provenance is a set
    /// the module carries rather than a flag on the edge itself.
    #[test]
    fn main_guard_import_edges_apply_only_to_the_entry_module() {
        let unsafe_mod = r#"
            def _run():
                raise RuntimeError("boom")

            _run()
        "#;
        let importer = r#"
            if __name__ == "__main__":
                import unsafe_mod
        "#;
        let modules = vec![
            ("unsafe_mod", unsafe_mod),
            ("entry", importer),
            ("library", importer),
        ];

        let options = entry_as_main_options();
        assert_paths_agree_sharded_with_options(&modules, &options);
        let run = run_serialized(&modules, Shards::new(1), &options);
        let deps = |module: &str| {
            run.analysis()
                .output
                .lazy_eligible
                .get(&ModuleName::from_str(module))
                .map(|set| set.iter().map(|n| n.as_str().to_owned()).collect())
                .unwrap_or_else(Vec::new)
        };

        // The control: without the edge reaching the reduce at all, neither
        // module would name it and the assertion below would pass vacuously.
        assert!(
            deps("entry").contains(&"unsafe_mod".to_owned()),
            "the entry module runs its guard, so the import is a real dependency: {:?}",
            deps("entry"),
        );
        assert!(
            !deps("library").contains(&"unsafe_mod".to_owned()),
            "the same import in a non-entry module never runs: {:?}",
            deps("library"),
        );
    }

    /// An import read only inside a `__main__` guard is unused where the guard does not run, so
    /// there it is a side-effect import. `mixed` reads it outside the guard; `guarded` imports it
    /// there.
    #[test]
    fn main_guard_reads_apply_only_to_the_entry_module() {
        let cli = r#"
            import not_in_db

            def main():
                return 0
        "#;
        let launcher = r#"
            from cli import main

            if __name__ == "__main__":
                def run():
                    return main()

                main()
        "#;
        let mixed = r#"
            from cli import main

            run = main
            if __name__ == "__main__":
                main()
        "#;
        let guarded = r#"
            if __name__ == "__main__":
                from cli import main
                main()
        "#;
        let modules = vec![
            ("cli", cli),
            ("entry", launcher),
            ("library", launcher),
            ("mixed", mixed),
            ("guarded", guarded),
        ];

        let options = entry_as_main_options();
        assert_paths_agree_sharded_with_options(&modules, &options);
        let run = run_serialized(&modules, Shards::new(1), &options);
        let has_dep = |module: &str| {
            run.analysis()
                .output
                .lazy_eligible
                .get(&ModuleName::from_str(module))
                .is_some_and(|deps| deps.contains(&ModuleName::from_str("cli")))
        };
        assert!(!has_dep("entry"), "the entry module reads `main`");
        assert!(has_dep("library"), "`library` never reads `main`");
    }

    /// A mutation candidate is not an error when the guard filter runs: the
    /// reduce confirms it later and *then* emits `ImportedVarArgument`.
    /// Filtering only the errors the map recorded would let a guarded call back
    /// in through that discharge.
    #[test]
    fn main_guard_mutation_candidates_apply_only_to_the_entry_module() {
        let setup = r#"
            def configure(x):
                x.enabled = True
        "#;
        let caller = r#"
            from setup import configure
            from config import settings

            if __name__ == "__main__":
                configure(settings)
        "#;
        let modules = vec![("setup", setup), ("entry", caller), ("library", caller)];

        // Three shards put `setup` in neither caller's library, so the mutation
        // has to travel as a candidate rather than as a local effect.
        let (passing, failing) = verdicts_with_entry_as_main(&modules, Shards::new(3));

        assert!(
            failing.contains(&"entry".to_owned()),
            "the entry module runs the call, so the confirmed candidate stands: {failing:?}",
        );
        assert!(
            passing.contains(&"library".to_owned()),
            "the same call in a non-entry module never runs: {passing:?}",
        );
    }

    /// The same for a property candidate, which the reduce resolves even later
    /// -- after error clearing has finished.
    #[test]
    fn main_guard_property_candidates_apply_only_to_the_entry_module() {
        let feature_base = r#"
            class Features(set):
                mapping = {}

                def update_mapping(self):
                    self.mapping = dict([(f.name, f) for f in iter(self)])

                @property
                def PATTERN(self):
                    self.update_mapping()
                    return " | ".join([str(f) for f in iter(self)])
        "#;
        let reader = r#"
            from feature_base import Features

            if __name__ == "__main__":
                features = Features()
                PATTERN = features.PATTERN
        "#;
        let modules = vec![
            ("feature_base", feature_base),
            ("entry", reader),
            ("library", reader),
        ];

        // Neither reader may share a library with `feature_base`: a reader that
        // can see the class records the effect directly and never reaches the
        // obligation path this test is about.
        let (passing, failing) = verdicts_with_entry_as_main(&modules, Shards::new(3));

        assert!(
            failing.contains(&"entry".to_owned()),
            "the entry module reads the property, so the obligation stands: {failing:?}",
        );
        assert!(
            passing.contains(&"library".to_owned()),
            "the same read in a non-entry module never happens: {passing:?}",
        );
    }

    /// Verbose, so that the path comparison covers implicit imports and cycles
    /// too -- the guard body is analyzed either way, so what it contributes to
    /// those has to match as well.
    /// A guarded `main()` whose only callees are thrift-py3 struct constructors and
    /// `thrift.py3.serialize`, as in a generated-config CLI module.
    #[test]
    fn guarded_main_over_thrift_py3_structs_agrees() {
        let thrift_types = concat!(
            "#\n# Autogenerated by Thrift for configerator/structs/foo/cfg.thrift\n#\n",
            "# DO NOT EDIT UNLESS YOU ARE SURE THAT YOU KNOW WHAT YOU ARE DOING\n#  @",
            "generated\n#\n\n",
            "import thrift.py3.types\n\n",
            "class Config(thrift.py3.types.Struct):\n",
            "    def __init__(self, *, name: str | None = None) -> None: ...\n",
        );
        let app = r#"
import json

from foo.py3.cfg.types import Config
from thrift.py3 import Protocol, serialize


def build(name):
    return Config(name=name)


def main():
    config = build("x")
    print(json.loads(serialize(config, protocol=Protocol.JSON)))


if __name__ == "__main__":
    main()
"#;
        let user = r#"
from app import build
"#;
        let modules = vec![
            ("foo.py3.cfg.types", thrift_types),
            ("app", app),
            ("user", user),
        ];
        assert_paths_agree_sharded(ParityFixture::new(&modules).with_stubs(&["foo.py3.cfg.types"]));
    }

    #[test]
    fn thrift_generated_empty_gate_agrees() {
        let modules = [
            ("unsafe_mod", "def f():\n    raise ValueError()\nf()\n"),
            ("consumer", "import unsafe_mod\n"),
            (
                "gen.ttypes",
                "# Autogenerated by Thrift\nimport unsafe_mod\nimport consumer\n",
            ),
        ];
        assert_paths_agree_sharded(&modules[..]);
    }

    /// A method decorated, in a class body, by a parameterized decorator that a
    /// package re-exports from a submodule, as `libcst.matchers.visit` is.
    #[test]
    fn reexported_decorator_factory_in_a_class_body_agrees() {
        let decorators = r#"
MATCHERS_ATTR = "_matchers"


def visit(matcher):
    def inner(original):
        setattr(original, MATCHERS_ATTR, [*getattr(original, MATCHERS_ATTR, []), matcher])
        return original

    return inner
"#;
        let package = r#"
from lib.matchers._decorators import visit
"#;
        let app = r#"
import lib.matchers as matchers


class Visitor:
    @matchers.visit("Assign")
    def on_assign(self, node):
        return node
"#;
        let modules = vec![
            ("lib.matchers._decorators", decorators),
            ("lib.matchers", package),
            ("app", app),
        ];
        // Verdicts only: the incremental error names the alias the call wrote,
        // the whole-program one the definition it resolved to.
        let whole_program = sorted_names(&run_lifeguard_analysis(&modules).summary.passing_modules);
        assert_eq!(
            whole_program,
            vec!["lib.matchers", "lib.matchers._decorators"]
        );
        for count in [1, 2, 3] {
            let run = run_serialized(&modules, Shards::new(count), &verbose_test_options());
            assert_eq!(
                sorted_names(&run.analysis().summary.passing_modules),
                whole_program,
                "{count} shard(s): the decorator's nested function must be checked where it is defined",
            );
        }
    }

    /// Subclassing, in another library, a base whose metaclass registers each
    /// class it creates.
    #[test]
    fn subclass_of_a_registering_metaclass_base_agrees() {
        let base = r#"
REGISTRY = {}


class Meta(type):
    def __new__(mcs, name, bases, namespace):
        cls = super().__new__(mcs, name, bases, namespace)
        REGISTRY[name] = cls
        return cls


class Base(metaclass=Meta):
    pass
"#;
        let user = r#"
from base import Base


class Child(Base):
    pass
"#;
        let modules = vec![("base", base), ("user", user)];
        assert_paths_agree_sharded(&modules);
    }

    /// Subclassing, in another library, a base whose `__init_subclass__` registers
    /// each subclass.
    #[test]
    fn subclass_of_a_registering_init_subclass_base_agrees() {
        let base = r#"
REGISTRY = []


class Base:
    def __init_subclass__(cls, **kwargs):
        super().__init_subclass__(**kwargs)
        REGISTRY.append(cls)
"#;
        let user = r#"
from base import Base


class Child(Base):
    pass
"#;
        let modules = vec![("base", base), ("user", user)];
        assert_paths_agree_sharded(&modules);
    }

    /// The same registering base, subclassed through a subscripted generic.
    #[test]
    fn subclass_of_a_subscripted_registering_base_agrees() {
        let base = r#"
from typing import Generic, TypeVar

T = TypeVar("T")
REGISTRY = []


class Base(Generic[T]):
    def __init_subclass__(cls, **kwargs):
        super().__init_subclass__(**kwargs)
        REGISTRY.append(cls)
"#;
        let user = r#"
from base import Base


class Child(Base[int]):
    pass
"#;
        let modules = vec![("base", base), ("user", user)];
        assert_paths_agree_sharded(&modules);
    }

    #[test]
    fn decorator_reexported_from_another_library_through_an_own_module_agrees() {
        // `sm.compat.pandas` re-exports `Appender` from another library; at 2 shards
        // it shares a library with `sm.consumer`, and `pandas.util._decorators` does not.
        let compat = r#"
            from pandas.util._decorators import Appender
        "#;
        let decorators = r#"
            from textwrap import dedent

            class Appender:
                addendum: str | None

                def __init__(self, addendum: str | None, join: str = "", indents: int = 0) -> None:
                    if indents > 0:
                        self.addendum = indent(addendum, indents=indents)
                    else:
                        self.addendum = addendum
                    self.join = join

                def __call__(self, func):
                    func.__doc__ = func.__doc__ if func.__doc__ else ""
                    self.addendum = self.addendum if self.addendum else ""
                    docitems = [func.__doc__, self.addendum]
                    func.__doc__ = dedent(self.join.join(docitems))
                    return func

            def indent(text: str | None, indents: int = 1) -> str:
                if not text or not isinstance(text, str):
                    return ""
                jointext = "".join(["\n"] + ["    "] * indents)
                return jointext.join(text.split("\n"))
        "#;
        let consumer = r#"
            from sm.compat.pandas import Appender

            class Independence:
                @Appender("doc")
                def update(self, params):
                    return None
        "#;
        let modules = vec![
            ("sm.compat.pandas", compat),
            ("pandas.util._decorators", decorators),
            ("sm.consumer", consumer),
        ];
        // Verdicts only: the incremental error names the alias the call wrote,
        // and keeps the `Unknown` kind the map gave it.
        let whole_program = sorted_names(&run_lifeguard_analysis(&modules).summary.passing_modules);
        assert_eq!(
            whole_program,
            vec!["pandas.util._decorators", "sm.compat.pandas"]
        );
        for count in [1, 2, 3] {
            let run = run_serialized(&modules, Shards::new(count), &verbose_test_options());
            assert_eq!(
                sorted_names(&run.analysis().summary.passing_modules),
                whole_program,
                "{count} shard(s): the re-exported decorator must be checked where it is defined",
            );
        }
    }

    #[test]
    fn call_through_a_reexport_of_a_non_definition_agrees() {
        // `b` is a lambda, not a function or class, so whole-program runs no body for it.
        let compat = r#"
            from util import b
        "#;
        let util = r#"
            b = lambda s: s.encode("latin-1")
        "#;
        let consumer = r#"
            from compat import b

            KEY = b("key")
        "#;
        assert_paths_agree_sharded(&[("compat", compat), ("util", util), ("consumer", consumer)]);
    }

    #[test]
    fn call_through_an_own_reexport_of_a_missing_module_agrees() {
        // `_ext` is in no library, as a compiled extension would be.
        let numeric = r#"
            from _ext import dtype
        "#;
        let consumer = r#"
            from numeric import dtype

            FLOAT = dtype("float")
        "#;
        assert_paths_agree_sharded(&[("numeric", numeric), ("consumer", consumer)]);
    }

    #[test]
    fn call_in_a_constructor_through_a_reexport_of_a_missing_module_agrees() {
        // `pyarrow.lib` is a compiled extension, so no library has `string`.
        let pa = r#"
            from pyarrow_lib import string
        "#;
        let app = r#"
            import pa

            class JSONType:
                def __init__(self):
                    pa.string()

            TYPE = JSONType()
        "#;
        // Split, `app`'s map cannot see `pa` at all, and promotion keeps the
        // constructor unsafe on master too: conservative, not a false-safe.
        assert_paths_agree(&[("pa", pa), ("app", app)], &[1]);
    }

    #[test]
    fn call_into_a_fallback_for_a_missing_module_agrees() {
        let markup = r#"
            import os

            try:
                from _speedups import escape
            except ImportError:
                def escape(s):
                    os.environ["LAST"] = s
                    return s
        "#;
        let consumer = r#"
            from markup import escape

            SAFE = escape("<b>")
        "#;
        let modules = vec![("markup", markup), ("consumer", consumer)];
        let whole_program = sorted_names(&run_lifeguard_analysis(&modules).summary.passing_modules);
        assert_eq!(whole_program, vec!["markup"]);
        assert_paths_agree(&modules, &[1]);
        // Verdicts only across a boundary, where the reduce reports `Unknown*`.
        let run = run_serialized(&modules, Shards::new(2), &verbose_test_options());
        assert_eq!(
            sorted_names(&run.analysis().summary.passing_modules),
            whole_program
        );
    }

    #[test]
    fn call_through_a_star_reexport_of_a_missing_module_agrees() {
        // `_umath` is in no library; `numeric` picks `dtype` up through a star import.
        let multiarray = r#"
            from _umath import dtype
        "#;
        let numeric = r#"
            from multiarray import *
        "#;
        let iotools = r#"
            import numeric as nx

            FLOAT = nx.dtype("float")
        "#;
        // One library, as in numpy: across a boundary the star import cannot be
        // expanded at all, which is a separate gap.
        assert_paths_agree(
            &[
                ("multiarray", multiarray),
                ("numeric", numeric),
                ("iotools", iotools),
            ],
            &[1],
        );
    }

    /// `app`'s verdict on the whole-program path and on every split of the three
    /// modules into libraries, read back from serialized caches.
    fn assert_app_verdict_in_every_partition(modules: [(&str, &str); 3], app_passes: bool) {
        let options = verbose_test_options();
        let app = ModuleName::from_str("app");
        let passes = |run: &PathRun| run.analysis().summary.passing_modules.contains(&app);
        assert_eq!(
            passes(&run_whole_program_path(&modules, &options)),
            app_passes,
            "whole-program"
        );
        let [a, b, c] = modules;
        for groups in [
            vec![vec![a, b, c]],
            vec![vec![a, b], vec![c]],
            vec![vec![a, c], vec![b]],
            vec![vec![a], vec![b, c]],
            vec![vec![a], vec![b], vec![c]],
        ] {
            let run =
                run_incremental_analysis_on_groups(&groups, CacheDelivery::Serialized, &options);
            let libraries: Vec<Vec<&str>> = groups
                .iter()
                .map(|group| group.iter().map(|(name, _)| *name).collect())
                .collect();
            assert_eq!(passes(&run), app_passes, "libraries {libraries:?}");
        }
    }

    const FROZEN_FACADE: &str = r#"
        from deco_impl import frozen
    "#;

    const FROZEN_APP: &str = r#"
        from deco import frozen

        @frozen
        class C:
            pass
    "#;

    fn assert_frozen_verdict(deco_impl: &str, app_passes: bool) {
        assert_app_verdict_in_every_partition(
            [
                ("deco_impl", deco_impl),
                ("deco", FROZEN_FACADE),
                ("app", FROZEN_APP),
            ],
            app_passes,
        );
    }

    #[test]
    fn assigned_alias_of_a_registering_decorator_fails_in_every_partition() {
        let deco_impl = r#"
            REGISTRY = []

            def decorate(cls):
                REGISTRY.append(cls)
                return cls

            frozen = decorate
        "#;
        assert_frozen_verdict(deco_impl, false);
    }

    #[test]
    fn assigned_alias_of_a_raising_decorator_fails_in_every_partition() {
        let deco_impl = r#"
            def decorate(cls):
                raise RuntimeError("no")

            frozen = decorate
        "#;
        assert_frozen_verdict(deco_impl, false);
    }

    #[test]
    fn assigned_alias_of_a_pure_decorator_passes_in_every_partition() {
        let deco_impl = r#"
            def decorate(cls):
                return cls

            frozen = decorate
        "#;
        assert_frozen_verdict(deco_impl, true);
    }

    #[test]
    fn keyword_partial_of_a_registering_decorator_fails_in_every_partition() {
        let deco_impl = r#"
            from functools import partial

            REGISTRY = []

            def define(cls, frozen=False):
                REGISTRY.append(cls)
                return cls

            frozen = partial(define, frozen=True)
        "#;
        assert_frozen_verdict(deco_impl, false);
    }

    #[test]
    fn keyword_partial_of_a_pure_decorator_passes_in_every_partition() {
        let deco_impl = r#"
            import functools

            def define(cls, frozen=False, on_setattr=None):
                return cls

            frozen = functools.partial(define, frozen=True, on_setattr=None)
        "#;
        assert_frozen_verdict(deco_impl, true);
    }

    #[test]
    fn defined_registering_decorator_fails_in_every_partition() {
        let deco_impl = r#"
            REGISTRY = []

            def frozen(cls):
                REGISTRY.append(cls)
                return cls
        "#;
        assert_frozen_verdict(deco_impl, false);
    }

    #[test]
    fn import_renamed_registering_decorator_fails_in_every_partition() {
        let deco_impl = r#"
            REGISTRY = []

            def decorate(cls):
                REGISTRY.append(cls)
                return cls
        "#;
        let facade = r#"
            from deco_impl import decorate as frozen
        "#;
        assert_app_verdict_in_every_partition(
            [
                ("deco_impl", deco_impl),
                ("deco", facade),
                ("app", FROZEN_APP),
            ],
            false,
        );
    }

    const METHOD_ALIAS_FACADE: &str = r#"
        import reg

        frozen = reg.SubRegistry.register
    "#;

    fn assert_method_alias_verdict(reg: &str, app_passes: bool) {
        assert_app_verdict_in_every_partition(
            [
                ("reg", reg),
                ("deco", METHOD_ALIAS_FACADE),
                ("app", FROZEN_APP),
            ],
            app_passes,
        );
    }

    #[test]
    fn assigned_alias_of_an_inherited_registering_method_fails_in_every_partition() {
        let reg = r#"
            REGISTRY = []

            class BaseRegistry:
                def register(cls):
                    REGISTRY.append(cls)
                    return cls

            class SubRegistry(BaseRegistry):
                pass
        "#;
        assert_method_alias_verdict(reg, false);
    }

    #[test]
    fn assigned_alias_of_an_own_registering_method_fails_in_every_partition() {
        let reg = r#"
            REGISTRY = []

            class SubRegistry:
                def register(cls):
                    REGISTRY.append(cls)
                    return cls
        "#;
        assert_method_alias_verdict(reg, false);
    }

    #[test]
    fn a_package_grouped_apart_from_its_submodule_is_still_a_package() {
        // `a`'s class shadows the submodule only when `a` parses as `a/__init__.py`.
        let modules = [("a", "class b:\n    pass"), ("a.b", "X = 1")];
        let options = verbose_test_options();
        let whole_program = run_whole_program_path(&modules[..], &options);
        let split = run_incremental_analysis_on_groups(
            &[vec![modules[0]], vec![modules[1]]],
            CacheDelivery::Serialized,
            &options,
        );
        assert_analyses_agree("`a` apart from `a.b`", &whole_program, &split);
    }

    #[test]
    fn a_module_level_global_does_not_turn_a_definition_into_an_alias() {
        let impl_ = r#"
            import os

            def y():
                os.environ["A"] = "1"
        "#;
        // `global` is a no-op at module scope, so the harmless `def` is what runs.
        let facade = r#"
            from impl_ import y

            global x
            x = y

            def x():
                pass
        "#;
        let app = r#"
            from facade import x

            x()
        "#;
        let modules = vec![("impl_", impl_), ("facade", facade), ("app", app)];
        assert_passing(
            &run_lifeguard_analysis(&modules),
            vec!["app", "facade", "impl_"],
        );
        assert_paths_agree_sharded(&modules);
    }

    #[test]
    fn assigned_alias_imported_directly_resolves_to_its_definition() {
        let deco_impl = r#"
            def decorate(cls):
                return cls

            frozen = decorate
        "#;
        let app = r#"
            from deco_impl import frozen

            @frozen
            class C:
                pass
        "#;
        let modules = vec![("deco_impl", deco_impl), ("app", app)];
        assert_passing(&run_lifeguard_analysis(&modules), vec!["app", "deco_impl"]);
        assert_paths_agree_sharded(&modules);
    }

    #[test]
    fn attrs_frozen_through_its_package_boundary_agrees() {
        // attrs 23.2.0: `attrs.frozen` -> `attr.frozen` -> `attr._next_gen.frozen`,
        // a `partial` of `define`, and `referencing` is a separate library.
        let next_gen = r#"
            from functools import partial

            def define(maybe_cls=None, *, frozen=False, on_setattr=None):
                def wrap(cls):
                    return cls
                if maybe_cls is None:
                    return wrap
                return wrap(maybe_cls)

            frozen = partial(define, frozen=True, on_setattr=None)
        "#;
        let attr = r#"
            from attr._next_gen import define, frozen
        "#;
        let attrs = r#"
            from attr import define, frozen
        "#;
        let exceptions = r#"
            import attrs

            @attrs.frozen
            class Unresolvable(Exception):
                ref: str
        "#;
        let library = [
            ("attr._next_gen", next_gen),
            ("attr", attr),
            ("attrs", attrs),
        ];
        let mut modules = library.to_vec();
        modules.push(("referencing.exceptions", exceptions));
        let options = verbose_test_options();
        let whole_program = run_whole_program_path(&modules, &options);
        let passing = &whole_program.analysis().summary.passing_modules;
        assert!(
            passing.contains(&ModuleName::from_str("referencing.exceptions")),
            "a pure `partial` alias is checked through to `define`, got {passing:?}"
        );
        // Both deployment fields, `lazy_eligible` with its eager prerequisites and
        // `load_imports_eagerly`, split where the packages split.
        let split = run_incremental_analysis_on_groups(
            &[
                library.to_vec(),
                vec![("referencing.exceptions", exceptions)],
            ],
            CacheDelivery::Serialized,
            &options,
        );
        assert_analyses_agree(
            "attrs and referencing as separate libraries",
            &whole_program,
            &split,
        );
    }

    fn entry_as_main_options() -> Options {
        Options {
            main_module: Some(ModuleName::from_str("entry")),
            ..verbose_test_options()
        }
    }

    /// Through the wire format, the way Buck delivers caches, so the provenance
    /// the reduce filters on has to survive encoding and not just exist in
    /// memory.
    fn run_serialized(modules: &Vec<(&str, &str)>, shards: Shards, options: &Options) -> PathRun {
        let groups = partition_modules(modules, shards);
        run_incremental_analysis_on_groups(&groups, CacheDelivery::Serialized, options)
    }

    fn sorted_names(names: &SmallSet<ModuleName>) -> Vec<String> {
        let mut out: Vec<String> = names.iter().map(|n| n.as_str().to_owned()).collect();
        out.sort();
        out
    }

    /// Which modules pass and which fail on the incremental path, with `entry`
    /// named as the module the binary runs as `__main__`.
    ///
    /// Also asserts the whole-program path agrees: it reaches the same verdicts
    /// by pruning the guard out of the AST, which is the reading the reduce-time
    /// filter is supposed to reproduce.
    fn verdicts_with_entry_as_main(
        modules: &Vec<(&str, &str)>,
        shards: Shards,
    ) -> (Vec<String>, Vec<String>) {
        let options = entry_as_main_options();
        assert_paths_agree_sharded_with_options(modules, &options);
        let run = run_serialized(modules, shards, &options);
        (
            sorted_names(&run.analysis().summary.passing_modules),
            sorted_names(&run.analysis().summary.failing_modules),
        )
    }

    #[test]
    fn patch_window_import_agrees() {
        assert_paths_agree_sharded(&[
            (
                "test_cli",
                "from unittest import mock\nfrom pkg import cli\n\ndef test_help():\n    with mock.patch(\"sys.stdout\"):\n        cli.main()\n",
            ),
            ("pkg.__init__", ""),
            ("pkg.cli", "def main():\n    pass\n"),
        ]);
    }

    #[test]
    fn re_export_of_submodule_from_failing_package_agrees() {
        let pkg = r#"
            import os

            os.environ['X'] = '1'
        "#;
        let app = r#"
            import mid

            def use():
                return mid
        "#;
        assert_paths_agree_sharded(&[
            ("pkg", pkg),
            ("pkg.sub", "VALUE = 1"),
            ("mid", "from pkg import sub"),
            ("app", app),
        ]);
    }

    #[test]
    fn package_re_export_of_cross_library_submodule_does_not_shadow_it() {
        assert_paths_agree_sharded(&[("pkg", "from . import sub"), ("pkg.sub", "VALUE = 1")]);
    }
}
