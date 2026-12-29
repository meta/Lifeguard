/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::path::PathBuf;

    use lifeguard::commands::analyze_binary::run as run_reduce;
    use lifeguard::test_lib::analyze_binary_cli_args;
    use lifeguard::test_lib::populate_temp_dir;
    use lifeguard::test_lib::run_analyze_binary_cli;
    use lifeguard::test_lib::run_analyze_library_cli;
    use lifeguard::test_lib::write_source_db;
    use lifeguard::test_lib::write_source_db_entries;
    use serde_json::Value;

    /// `main` mutates an object it imports from another library at import time, so it is
    /// only unsafe when the reduce sees both libraries.
    const FILES: &[(&str, &str)] = &[
        ("setup.py", "def configure(x):\n    x.enabled = True\n"),
        ("config.py", "settings = 1\n"),
        (
            "main.py",
            "from setup import configure\nfrom config import settings\nconfigure(settings)\n",
        ),
    ];

    #[test]
    fn a_source_db_reduces_like_its_library_cache() {
        let tmp = populate_temp_dir(FILES);
        let dir = tmp.path();
        let setup_db = write_source_db(dir, "setup_db.json", &["setup.py"]);
        let app_db = write_source_db(dir, "app_db.json", &["config.py", "main.py"]);
        let setup_cache = analyze_library(dir, &setup_db, "setup.bin");
        let app_cache = analyze_library(dir, &app_db, "app.bin");

        let from_caches = analyze_binary(dir, &[&setup_cache, &app_cache], &[]);
        let from_source_db = analyze_binary(dir, &[&setup_cache], &[&app_db]);

        assert_eq!(from_source_db, from_caches);
        let eligible = from_caches["LAZY_ELIGIBLE"].as_object().unwrap();
        assert!(
            eligible.contains_key("config"),
            "config has no side effects"
        );
        assert!(
            !eligible.contains_key("main"),
            "main mutates the imported settings"
        );
    }

    #[test]
    fn source_dbs_analyzed_together_reduce_like_their_separate_caches() {
        let tmp = populate_temp_dir(FILES);
        let dir = tmp.path();
        let setup_db = write_source_db(dir, "setup_db.json", &["setup.py"]);
        let app_db = write_source_db(dir, "app_db.json", &["config.py", "main.py"]);
        let setup_cache = analyze_library(dir, &setup_db, "setup.bin");
        let app_cache = analyze_library(dir, &app_db, "app.bin");

        assert_eq!(
            analyze_binary(dir, &[], &[&setup_db, &app_db]),
            analyze_binary(dir, &[&setup_cache, &app_cache], &[]),
        );
    }

    /// Caches that both define `pkg` merge so that one's eager-load requirement survives;
    /// the same two libraries passed as source DBs must not collapse to one file first.
    #[test]
    fn source_dbs_naming_one_module_keep_both_definitions_like_their_caches() {
        let tmp = populate_temp_dir(&[
            ("unsafe/pkg.py", "exec('x = 1')\n"),
            ("safe/pkg/__init__.py", "x = 1\n"),
        ]);
        let dir = tmp.path();
        for second_key in ["pkg.py", "pkg/__init__.py"] {
            let unsafe_db =
                write_source_db_entries(dir, "unsafe_db.json", &[("pkg.py", "unsafe/pkg.py")]);
            let safe_db = write_source_db_entries(
                dir,
                "safe_db.json",
                &[(second_key, "safe/pkg/__init__.py")],
            );
            let unsafe_cache = analyze_library(dir, &unsafe_db, "unsafe.bin");
            let safe_cache = analyze_library(dir, &safe_db, "safe.bin");

            let from_caches = analyze_binary(dir, &[&unsafe_cache, &safe_cache], &[]);
            assert!(
                from_caches["LOAD_IMPORTS_EAGERLY"]
                    .as_array()
                    .unwrap()
                    .contains(&Value::from("pkg")),
                "{second_key}: the exec() definition makes pkg load eagerly"
            );
            assert_eq!(
                analyze_binary(dir, &[], &[&unsafe_db, &safe_db]),
                from_caches,
                "{second_key}"
            );
        }
    }

    /// A binary's reduce analyzes its companion library and reads every other dep's cache.
    /// A module both define must reduce as their two caches do, in either order.
    #[test]
    fn a_module_in_the_companion_and_a_dep_reduces_like_their_caches() {
        let tmp = populate_temp_dir(&[
            ("reg.py", "registry = []\n"),
            (
                "loud/pkg.py",
                "from reg import registry\nclass Loud(type):\n    def __init__(cls, *args):\n        registry.append(cls)\nclass Base(metaclass=Loud):\n    def __init__(self):\n        pass\n",
            ),
            (
                "quiet/pkg.py",
                "class Quiet(type):\n    def __init__(cls, *args):\n        pass\nclass Base(metaclass=Quiet):\n    def __init__(self):\n        pass\n",
            ),
            ("main.py", "from pkg import Base\nBase()\n"),
        ]);
        let dir = tmp.path();
        let reg_db = write_source_db(dir, "reg_db.json", &["reg.py"]);
        let loud_db = write_source_db_entries(dir, "loud_db.json", &[("pkg.py", "loud/pkg.py")]);
        let quiet_db = write_source_db_entries(dir, "quiet_db.json", &[("pkg.py", "quiet/pkg.py")]);
        let main_db = write_source_db(dir, "main_db.json", &["main.py"]);
        let reg = analyze_library(dir, &reg_db, "reg.bin");
        let loud = analyze_library(dir, &loud_db, "loud.bin");
        let quiet = analyze_library(dir, &quiet_db, "quiet.bin");
        let main = analyze_library(dir, &main_db, "main.bin");

        let from_caches = analyze_binary(dir, &[&reg, &loud, &quiet, &main], &[]);
        assert!(
            !from_caches["LAZY_ELIGIBLE"]
                .as_object()
                .unwrap()
                .contains_key("main"),
            "either `pkg` may be the one loaded, so `Base()` may run the registering metaclass"
        );
        for (label, caches, source_dbs) in [
            ("caches reversed", vec![&main, &quiet, &loud, &reg], vec![]),
            (
                "quiet companion",
                vec![&reg, &loud],
                vec![&main_db, &quiet_db],
            ),
            (
                "loud companion",
                vec![&quiet, &reg],
                vec![&main_db, &loud_db],
            ),
        ] {
            let caches: Vec<&Path> = caches.into_iter().map(PathBuf::as_path).collect();
            let source_dbs: Vec<&Path> = source_dbs.into_iter().map(PathBuf::as_path).collect();
            assert_eq!(
                analyze_binary(dir, &caches, &source_dbs),
                from_caches,
                "{label}"
            );
        }
    }

    /// The reduce merges a source DB after every cache; another library defining the same
    /// module differently must not make the verdict depend on that slot.
    #[test]
    fn a_source_db_redefining_a_cached_module_reduces_like_its_cache_in_any_slot() {
        let tmp = populate_temp_dir(&[
            ("config.py", "settings = object()\n"),
            (
                "other/pkg.py",
                "def configure(a, b):\n    b.enabled = True\n",
            ),
            (
                "own/pkg.py",
                "def configure(b, a=None):\n    b.enabled = True\n",
            ),
            (
                "main.py",
                "from pkg import configure\nfrom config import settings\nconfigure(settings, 0)\n",
            ),
        ]);
        let dir = tmp.path();
        let app_db = write_source_db(dir, "app_db.json", &["config.py", "main.py"]);
        let other_db = write_source_db_entries(dir, "other_db.json", &[("pkg.py", "other/pkg.py")]);
        let own_db = write_source_db_entries(dir, "own_db.json", &[("pkg.py", "own/pkg.py")]);
        let app = analyze_library(dir, &app_db, "app.bin");
        let other = analyze_library(dir, &other_db, "other.bin");
        let own = analyze_library(dir, &own_db, "own.bin");

        let from_source_db = analyze_binary(dir, &[&app, &other], &[&own_db]);
        assert!(
            !from_source_db["LAZY_ELIGIBLE"]
                .as_object()
                .unwrap()
                .contains_key("main"),
            "the own `pkg` mutates the first argument, the imported `settings`"
        );
        for caches in [
            [&own, &app, &other],
            [&app, &own, &other],
            [&app, &other, &own],
        ] {
            assert_eq!(
                analyze_binary(dir, &caches.map(PathBuf::as_path), &[]),
                from_source_db,
                "caches {caches:?}"
            );
        }
    }

    #[test]
    fn a_failing_source_db_is_named_in_the_error() {
        let tmp = populate_temp_dir(FILES);
        let dir = tmp.path();
        let missing = dir.join("missing_db.json");
        let missing = missing.to_str().unwrap();

        let err = run_reduce(analyze_binary_cli_args(dir, &[], &["--source-db", missing]))
            .expect_err("a missing source DB should fail the reduce");
        assert!(
            format!("{err:#}").contains(missing),
            "the error should name {missing}: {err:#}"
        );
    }

    fn analyze_library(dir: &Path, db: &Path, cache: &str) -> PathBuf {
        let cache = dir.join(cache);
        run_analyze_library_cli(db, &cache);
        cache
    }

    fn analyze_binary(dir: &Path, caches: &[&Path], source_dbs: &[&Path]) -> Value {
        let args: Vec<&str> = source_dbs
            .iter()
            .flat_map(|db| ["--source-db", db.to_str().unwrap()])
            .collect();
        run_analyze_binary_cli(dir, caches, &args)
    }
}
