/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use clap::Parser;
    use lifeguard::commands::gen_source_db::GenSourceDbArgs;
    use lifeguard::commands::gen_source_db::run;
    use lifeguard::test_lib::populate_temp_dir;
    use serde_json::Value;

    #[test]
    fn test_gen_source_db_site_packages_precedence() {
        let tmp = populate_temp_dir(&[
            (
                "proj/pyproject.toml",
                "[lifeguard]\nsite_packages = \"../configured\"\n",
            ),
            ("proj/m.py", "import configured_dep\nimport explicit_dep\n"),
            ("configured/configured_dep/__init__.py", ""),
            ("explicit/explicit_dep/__init__.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let output = tmp.path().join("db.json");
        let explicit = tmp.path().join("explicit");

        for (site_packages, dependency) in [
            (None, "configured_dep/__init__.py"),
            (Some(explicit.as_path()), "explicit_dep/__init__.py"),
        ] {
            let mut argv = vec![
                "gen-source-db",
                proj.to_str().unwrap(),
                output.to_str().unwrap(),
            ];
            if let Some(path) = site_packages {
                argv.extend(["--site-packages", path.to_str().unwrap()]);
            }
            run(GenSourceDbArgs::try_parse_from(argv).unwrap()).unwrap();

            let content = fs::read_to_string(&output).unwrap();
            let value: Value = serde_json::from_str(&content).unwrap();
            let build_map = value["build_map"]
                .as_object()
                .expect("build_map object in output JSON");
            let keys: BTreeSet<&str> = build_map.keys().map(|s| s.as_str()).collect();
            assert_eq!(
                keys,
                BTreeSet::from(["m.py", dependency]),
                "{site_packages:?}"
            );
        }
    }
}
