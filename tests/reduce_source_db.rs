/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use clap::Parser;
    use lifeguard::commands::analyze_binary;
    use lifeguard::commands::analyze_binary::AnalyzeBinaryArgs;
    use lifeguard::commands::analyze_library;
    use lifeguard::commands::analyze_library::AnalyzeLibraryArgs;
    use lifeguard::test_lib::populate_temp_dir;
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
        let setup_db = write_db(dir, "setup_db.json", &["setup.py"]);
        let app_db = write_db(dir, "app_db.json", &["config.py", "main.py"]);
        let setup_cache = write_cache(dir, &setup_db, "setup.bin");
        let app_cache = write_cache(dir, &app_db, "app.bin");

        let from_caches = reduce(dir, &[&setup_cache, &app_cache], &[]);
        let from_source_db = reduce(dir, &[&setup_cache], &[&app_db]);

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
        let setup_db = write_db(dir, "setup_db.json", &["setup.py"]);
        let app_db = write_db(dir, "app_db.json", &["config.py", "main.py"]);
        let setup_cache = write_cache(dir, &setup_db, "setup.bin");
        let app_cache = write_cache(dir, &app_db, "app.bin");

        assert_eq!(
            reduce(dir, &[], &[&setup_db, &app_db]),
            reduce(dir, &[&setup_cache, &app_cache], &[]),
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
            let unsafe_db = write_db_entries(dir, "unsafe_db.json", &[("pkg.py", "unsafe/pkg.py")]);
            let safe_db =
                write_db_entries(dir, "safe_db.json", &[(second_key, "safe/pkg/__init__.py")]);
            let unsafe_cache = write_cache(dir, &unsafe_db, "unsafe.bin");
            let safe_cache = write_cache(dir, &safe_db, "safe.bin");

            let from_caches = reduce(dir, &[&unsafe_cache, &safe_cache], &[]);
            assert!(
                from_caches["LOAD_IMPORTS_EAGERLY"]
                    .as_array()
                    .unwrap()
                    .contains(&Value::from("pkg")),
                "{second_key}: the exec() definition makes pkg load eagerly"
            );
            assert_eq!(
                reduce(dir, &[], &[&unsafe_db, &safe_db]),
                from_caches,
                "{second_key}"
            );
        }
    }

    #[test]
    fn a_failing_source_db_is_named_in_the_error() {
        let tmp = populate_temp_dir(FILES);
        let dir = tmp.path();
        let missing = path(&dir.join("missing_db.json")).to_owned();

        let err = analyze_binary::run(reduce_args(dir, &[], &[&missing]))
            .expect_err("a missing source DB should fail the reduce");
        assert!(
            format!("{err:#}").contains(&missing),
            "the error should name {missing}: {err:#}"
        );
    }

    fn write_db(dir: &Path, name: &str, files: &[&str]) -> String {
        let entries: Vec<(&str, &str)> = files.iter().map(|file| (*file, *file)).collect();
        write_db_entries(dir, name, &entries)
    }

    /// A source DB mapping each module path to a file under `dir`.
    fn write_db_entries(dir: &Path, name: &str, entries: &[(&str, &str)]) -> String {
        let entries: serde_json::Map<String, Value> = entries
            .iter()
            .map(|(key, file)| ((*key).to_owned(), Value::from(path(&dir.join(file)))))
            .collect();
        let db = dir.join(name);
        fs::write(&db, Value::Object(entries).to_string()).unwrap();
        path(&db).to_owned()
    }

    fn write_cache(dir: &Path, db: &str, cache: &str) -> String {
        let cache = path(&dir.join(cache)).to_owned();
        analyze_library::run(
            AnalyzeLibraryArgs::try_parse_from(["analyze-library", db, &cache]).unwrap(),
        )
        .unwrap();
        cache
    }

    fn reduce(dir: &Path, caches: &[&str], source_dbs: &[&str]) -> Value {
        analyze_binary::run(reduce_args(dir, caches, source_dbs)).unwrap();
        serde_json::from_str(&fs::read_to_string(dir.join("output.json")).unwrap()).unwrap()
    }

    fn reduce_args(dir: &Path, caches: &[&str], source_dbs: &[&str]) -> AnalyzeBinaryArgs {
        let manifest = dir.join("manifest.txt");
        fs::write(&manifest, caches.join("\n")).unwrap();
        let output = dir.join("output.json");
        let mut args = vec![
            "analyze-binary",
            path(&output),
            "--cache-manifest",
            path(&manifest),
            "--sorted-output",
        ];
        for db in source_dbs {
            args.extend(["--source-db", db]);
        }
        AnalyzeBinaryArgs::try_parse_from(args).unwrap()
    }

    fn path(path: &Path) -> &str {
        path.to_str().unwrap()
    }
}
