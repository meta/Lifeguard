/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::fs::File;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::Result;
use clap::ValueEnum;
use serde::Serialize;
use tracing::warn;

use crate::runner::AST_WORKER_STACK_SIZE;
use crate::runner::GLOBAL_POOL_HAS_AST_STACKS;

pub mod analyze;
pub mod analyze_binary;
pub mod analyze_library;
pub mod check_cache_coverage;
pub mod compare_paths;
pub mod gen_source_db;
pub mod msgpack_to_json;
pub mod run_tree;
pub mod show_effects;

/// Serialize `value` as pretty JSON to `path` through a buffered writer.
pub fn write_json_pretty<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    serde_json::to_writer_pretty(&mut writer, value)?;
    Ok(writer.flush()?)
}

/// Serialize `value` as compact JSON to `path` through a buffered writer.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.flush()?)
}

/// Build the global rayon pool with `threads` workers and stacks deep enough for the AST
/// passes, before any parallel work.
pub(crate) fn install_rayon_pool(threads: usize) {
    let mut builder = rayon::ThreadPoolBuilder::new().stack_size(AST_WORKER_STACK_SIZE);
    // An explicit `RAYON_NUM_THREADS` wins: rayon reads it when no width is set.
    if std::env::var_os("RAYON_NUM_THREADS").is_none() {
        builder = builder.num_threads(threads);
    }
    match builder.build_global() {
        Ok(()) => GLOBAL_POOL_HAS_AST_STACKS.store(true, Ordering::Relaxed),
        Err(e) => warn!("could not size the rayon pool to {threads} threads: {e}"),
    }
}

/// The encoding an analysis output file is written in, chosen at invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    #[default]
    Json,
    /// Keyed maps, decoding to the same structure as the JSON; `msgpack-to-json` converts back.
    Msgpack,
}

/// Serialize the analysis to `path` as MessagePack, with keyed maps so it decodes to the
/// structure `LifeGuardOutput` defines.
pub fn write_msgpack<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    rmp_serde::encode::write_named(&mut writer, value)?;
    Ok(writer.flush()?)
}

/// Read an analysis `write_msgpack` wrote.
pub fn read_msgpack(path: &Path) -> Result<serde_json::Value> {
    let analysis: serde_json::Value = rmp_serde::from_slice(&fs::read(path)?)?;
    // A JSON file decodes as the integer its first byte encodes, not as an error.
    anyhow::ensure!(
        analysis.is_object(),
        "{} is not a MessagePack Lifeguard analysis",
        path.display()
    );
    Ok(analysis)
}

#[cfg(test)]
mod tests {
    use dashmap::DashMap;
    use pyrefly_python::module_name::ModuleName;
    use starlark_map::small_set::SmallSet;

    use super::*;
    use crate::output::LifeGuardOutput;

    fn output() -> LifeGuardOutput {
        let lazy_eligible = DashMap::new();
        lazy_eligible.insert(
            ModuleName::from_str("pkg.app"),
            SmallSet::from_iter([ModuleName::from_str("pkg.db")]),
        );
        lazy_eligible.insert(ModuleName::from_str("pkg.db"), SmallSet::new());
        LifeGuardOutput {
            load_imports_eagerly: SmallSet::from_iter([ModuleName::from_str("pkg.plugins")]),
            lazy_eligible,
            lazy_ineligible: SmallSet::from_iter([ModuleName::from_str("pkg.unsafe")]),
            sorted_output: true,
            implicit_imports: None,
            import_cycles: None,
        }
    }

    #[test]
    fn output_round_trips_through_msgpack() {
        let dir = tempfile::tempdir().expect("should create a temp dir");
        let path = dir.path().join("out.msgpack");
        write_msgpack(&path, &output()).expect("should write the output");

        let bytes = fs::read(&path).expect("should read the output");
        assert_ne!(bytes[0], b'{', "MessagePack, not JSON");
        let decoded = read_msgpack(&path).expect("should decode the output");
        assert_eq!(
            decoded,
            serde_json::to_value(output()).expect("should convert the output")
        );
        // Keyed like the structure, not a positional array, so a reader sees the same dict.
        assert_eq!(decoded["LAZY_ELIGIBLE"]["pkg.app"][0], "pkg.db");
        assert_eq!(decoded["LOAD_IMPORTS_EAGERLY"][0], "pkg.plugins");
        assert_eq!(decoded["LAZY_INELIGIBLE"][0], "pkg.unsafe");
    }

    #[test]
    fn reading_json_as_an_output_fails() {
        let dir = tempfile::tempdir().expect("should create a temp dir");
        let path = dir.path().join("out.json");
        fs::write(
            &path,
            serde_json::to_vec(&output()).expect("should encode JSON"),
        )
        .expect("should write JSON");
        assert!(
            read_msgpack(&path).is_err(),
            "JSON is not a MessagePack analysis"
        );
    }
}
