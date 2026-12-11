/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use anyhow::Result;
use clap::ArgAction;
use clap::Parser;
use pyrefly_python::module_name::ModuleName;
use tracing::info;

use crate::commands::OutputFormat;
use crate::commands::install_rayon_pool;
use crate::commands::write_json_pretty;
use crate::commands::write_msgpack;
use crate::runner::DEFAULT_PYTHON_VERSION;
use crate::runner::Options;
use crate::runner::parse_python_version;
use crate::runner::process_source_map;
use crate::runner::warn_unknown_main_module;
use crate::source_map;
use crate::tracing::ProcessTimer;
use crate::tracing::time;

#[derive(Parser)]
pub struct AnalyzeArgs {
    /// Path to input source db JSON file
    pub db_path: Option<PathBuf>,

    /// Path to output file
    pub output_path: Option<PathBuf>,

    /// Encoding of the output file
    #[arg(long, value_enum, default_value_t)]
    pub output_format: OutputFormat,

    /// Path to verbose output file.
    #[arg(long = "verbose-output")]
    pub verbose_output_path: Option<PathBuf>,

    /// Name of the analyzed buck target.  Optional, used only for printing.
    #[arg(long = "target")]
    pub buck_target: Option<String>,

    #[arg(long, default_value_t = false, action = ArgAction::SetTrue)]
    pub print_diagnostics: bool,

    /// Deprecated: accepted for backwards compatibility but ignored
    #[arg(long = "buck_mode")]
    pub buck_mode: Option<String>,

    /// Root directory of the source tree (defaults to current working directory)
    #[arg(long = "root-dir")]
    pub root_dir: Option<PathBuf>,

    /// Sort output keys and values for deterministic results
    #[arg(long, default_value_t = false, action = ArgAction::SetTrue)]
    pub sorted_output: bool,

    /// Name of the main module (the module run as __main__)
    #[arg(long = "main-module")]
    pub main_module: Option<String>,

    /// Python version to use for parsing
    #[arg(long = "python-version", default_value = DEFAULT_PYTHON_VERSION)]
    pub python_version: String,
}

/// Modules per worker thread. Past this width, more threads add CPU but not speed.
const MODULES_PER_THREAD: usize = 512;

/// Pool bounds: small programs still parse in parallel; past the cap, wall time stops improving.
const MIN_THREADS: usize = 8;
const MAX_THREADS: usize = 64;

/// Threads for a whole-program analysis of `modules` on a host with `available` cores.
///
/// Rayon's default pool is one thread per core, and thousands of analyses share a
/// build machine, so threads past the program's useful width are pure contention.
fn pool_size(modules: usize, available: usize) -> usize {
    (modules / MODULES_PER_THREAD)
        .clamp(MIN_THREADS, MAX_THREADS)
        .min(available)
}

pub fn run(args: AnalyzeArgs) -> Result<()> {
    let timer = ProcessTimer::new();

    let db_path = args
        .db_path
        .ok_or_else(|| anyhow::anyhow!("missing required argument: <DB_PATH>"))?;
    let output_path = args
        .output_path
        .ok_or_else(|| anyhow::anyhow!("missing required argument: <OUTPUT_PATH>"))?;

    info!("Loading source db from {}", db_path.display());

    let src_map = time("Loading source db", || -> Result<_> {
        // Sized before the first parallel iterator, so parsing stays serial here.
        let raw = source_map::load_raw_source_map(&db_path)?;
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        install_rayon_pool(pool_size(raw.len(), available));
        Ok(time("  Resolving source map", || {
            source_map::resolve_source_map(raw)
        }))
    })?;

    let root_dir = match args.root_dir {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };

    let python_version = parse_python_version(&args.python_version)?;

    let options = Options {
        verbose_output_path: args.verbose_output_path,
        sorted_output: args.sorted_output,
        main_module: args.main_module.map(|s| ModuleName::from_str(&s)),
        python_version,
    };

    warn_unknown_main_module(options.main_module, |name| {
        src_map.modules.contains_key(&name)
    });

    let lifeguard_output = process_source_map(src_map, &root_dir, &options)?;

    if let Some(buck_target) = args.buck_target {
        println!("--- Lifeguard Analysis for {} ---", buck_target);
    }
    println!(
        "{}",
        time("Generating report", || lifeguard_output.get_report())
    );

    if args.print_diagnostics {
        lifeguard_output.print_diagnostics();
    }

    match args.output_format {
        OutputFormat::Json => write_json_pretty(&output_path, &lifeguard_output.output)?,
        OutputFormat::Msgpack => write_msgpack(&output_path, &lifeguard_output.output)?,
    }

    println!("Output written to {}", output_path.display());
    timer.report_finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_tracks_program_size() {
        assert_eq!(
            pool_size(16 * 1024, 192),
            32,
            "16Ki modules / 512 per thread"
        );
    }

    #[test]
    fn small_program_gets_the_floor() {
        assert_eq!(pool_size(1_500, 192), MIN_THREADS);
    }

    #[test]
    fn large_program_is_capped() {
        assert_eq!(pool_size(500_000, 192), MAX_THREADS);
    }

    #[test]
    fn host_width_wins_over_the_floor() {
        assert_eq!(pool_size(1_500, 4), 4);
        assert_eq!(pool_size(500_000, 4), 4);
    }
}
