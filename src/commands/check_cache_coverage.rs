/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Check that the per-library caches a real incremental build deploys cover
//! every module in the same target's complete source DB.
//!
//! `compare-paths` maps the whole source DB as a single library, so both of its
//! paths see every module by construction and it cannot detect a library whose
//! cache the build never produced. That is a live failure mode: a macro that
//! skips the incremental attributes leaves its libraries without a
//! `[lazy-import-cache]`, their modules absent from the reduce, and the
//! resulting policy quietly different from whole-program.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;

use crate::cache::LibraryCache;
use crate::hasher::AHashSet;
use crate::source_map;
use crate::tracing::time;

#[derive(Parser)]
pub struct CheckCacheCoverageArgs {
    /// Path to the target's complete source DB (its `dbg-db.json`).
    pub db_path: PathBuf,

    /// Manifest listing the per-library cache paths the build's reduce reads, one per
    /// line. A binary's `[lazy-import-reduce-inputs]` sub-target lists them.
    #[arg(long = "cache-manifest")]
    pub cache_manifest: PathBuf,

    /// A source DB the reduce analyzes itself instead of reading a cache; its modules
    /// count as covered.
    #[arg(long = "source-db")]
    pub source_dbs: Vec<PathBuf>,

    /// Root the source DBs' relative paths resolve against (defaults to the current
    /// working directory). Generated thrift stubs are read to admit them.
    #[arg(long = "root-dir")]
    pub root_dir: Option<PathBuf>,

    /// Fail (exit code 1) when more than this many source-DB modules have no
    /// covering cache. Defaults to 0 (require complete coverage).
    #[arg(long = "max-uncovered", default_value_t = 0)]
    pub max_uncovered: usize,

    /// Max example module names to print.
    #[arg(long = "examples", default_value_t = 20)]
    pub examples: usize,
}

pub fn run(args: CheckCacheCoverageArgs) -> Result<()> {
    let root_dir = match args.root_dir {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let modules = time("Loading source db", || {
        source_map::load_source_map(&args.db_path)
    })?
    .into_provided_modules(&root_dir);

    let mut cache_paths: Vec<PathBuf> = std::fs::read_to_string(&args.cache_manifest)?
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    let mut seen = AHashSet::default();
    cache_paths.retain(|path| seen.insert(path.clone()));
    anyhow::ensure!(
        !cache_paths.is_empty() || !args.source_dbs.is_empty(),
        "no cache paths or source DBs provided"
    );

    let mut covered: AHashSet<ModuleName> = time("Loading caches", || {
        cache_paths
            .par_iter()
            .map(|p| LibraryCache::read_from_file(p))
            .collect::<Result<Vec<_>>>()
    })?
    .iter()
    .flat_map(|cache| cache.modules.iter().map(|m| m.name))
    .collect();
    for db_path in &args.source_dbs {
        covered.extend(source_map::load_source_map(db_path)?.into_provided_modules(&root_dir));
    }

    let mut uncovered: Vec<ModuleName> = modules
        .iter()
        .filter(|name| !covered.contains(name))
        .copied()
        .collect();
    uncovered.sort_by(|a, b| a.as_str().cmp(b.as_str()));

    println!("=== Lifeguard per-library cache coverage ===");
    println!("DB: {}", args.db_path.display());
    println!(
        "caches: {}, source DBs: {}, modules covered: {}, modules in source DB: {}",
        cache_paths.len(),
        args.source_dbs.len(),
        covered.len(),
        modules.len(),
    );
    println!("--- uncovered modules ---");
    for name in uncovered.iter().take(args.examples) {
        println!("  {}", name.as_str());
    }
    if uncovered.len() > args.examples {
        println!("  ... and {} more", uncovered.len() - args.examples);
    }
    println!("--- summary ---");
    println!("total uncovered modules: {}", uncovered.len());
    println!("budget (max-uncovered): {}", args.max_uncovered);

    if uncovered.len() > args.max_uncovered {
        anyhow::bail!(
            "{} source-DB modules have no covering library cache, over the budget of {}",
            uncovered.len(),
            args.max_uncovered,
        );
    }
    println!("OK: coverage within budget.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use clap::Parser;

    use super::*;
    use crate::commands::analyze_library;
    use crate::commands::analyze_library::AnalyzeLibraryArgs;
    use crate::test_lib::populate_temp_dir;

    #[test]
    fn a_module_the_reduce_analyzes_from_a_source_db_is_covered() {
        let tmp = populate_temp_dir(&[("lib.py", "x = 1\n"), ("app.py", "import lib\n")]);
        let dir = tmp.path();
        let full_db = write_db(dir, "full.json", &["lib.py", "app.py"]);
        let lib_cache = write_cache(dir, "lib", &["lib.py"]);
        let app_db = write_db(dir, "app.json", &["app.py"]);

        assert!(
            check(&full_db, &[&lib_cache], &[]).is_err(),
            "app has neither a cache nor a source DB"
        );
        assert!(check(&full_db, &[&lib_cache], &[&app_db]).is_ok());
    }

    #[test]
    fn a_generated_thrift_stub_needs_covering_like_a_module() {
        let header = concat!("#\n# Autogenerated by Thrift\n#\n#  @", "generated\n#\n");
        let tmp = populate_temp_dir(&[
            ("lib.py", "x = 1\n"),
            ("svc/types.pyi", &format!("{header}class S: ...\n")),
            ("other/types.pyi", "class S: ...\n"),
        ]);
        let dir = tmp.path();
        let full_db = write_db(
            dir,
            "full.json",
            &["lib.py", "svc/types.pyi", "other/types.pyi"],
        );
        let lib_cache = write_cache(dir, "lib", &["lib.py"]);
        let svc_cache = write_cache(dir, "svc", &["svc/types.pyi"]);
        let svc_db = write_db(dir, "svc.json", &["svc/types.pyi"]);

        assert!(
            check(&full_db, &[&lib_cache], &[]).is_err(),
            "svc.types has neither a cache nor a source DB"
        );
        assert!(
            check(&full_db, &[&lib_cache, &svc_cache], &[]).is_ok(),
            "svc's cache covers svc.types, and other.types lacks the header so is not a module"
        );
        assert!(check(&full_db, &[&lib_cache], &[&svc_db]).is_ok());
    }

    fn check(full_db: &Path, caches: &[&Path], source_dbs: &[&Path]) -> Result<()> {
        let manifest = full_db.with_file_name("manifest.txt");
        let lines: Vec<&str> = caches.iter().map(|cache| path(cache)).collect();
        fs::write(&manifest, lines.join("\n")).unwrap();
        let args = [
            "check-cache-coverage",
            path(full_db),
            "--cache-manifest",
            path(&manifest),
        ]
        .into_iter()
        .chain(source_dbs.iter().flat_map(|db| ["--source-db", path(db)]));
        run(CheckCacheCoverageArgs::try_parse_from(args).unwrap())
    }

    fn write_cache(dir: &Path, name: &str, files: &[&str]) -> PathBuf {
        let db = write_db(dir, &format!("{name}.json"), files);
        let cache = dir.join(format!("{name}.bin"));
        let args = ["analyze-library", path(&db), path(&cache)];
        analyze_library::run(AnalyzeLibraryArgs::try_parse_from(args).unwrap()).unwrap();
        cache
    }

    fn write_db(dir: &Path, name: &str, files: &[&str]) -> PathBuf {
        let entries: serde_json::Map<String, serde_json::Value> = files
            .iter()
            .map(|file| ((*file).to_owned(), path(&dir.join(file)).into()))
            .collect();
        let db = dir.join(name);
        fs::write(&db, serde_json::Value::Object(entries).to_string()).unwrap();
        db
    }

    fn path(path: &Path) -> &str {
        path.to_str().unwrap()
    }
}
