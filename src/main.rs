/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Result;
use clap::Parser;
use clap::Subcommand;
use lifeguard::commands::analyze::AnalyzeArgs;
use lifeguard::commands::analyze_binary::AnalyzeBinaryArgs;
use lifeguard::commands::analyze_library::AnalyzeLibraryArgs;
use lifeguard::commands::check_cache_coverage::CheckCacheCoverageArgs;
use lifeguard::commands::compare_paths::ComparePathsArgs;
use lifeguard::commands::gen_source_db::GenSourceDbArgs;
use lifeguard::commands::msgpack_to_json::MsgpackToJsonArgs;
use lifeguard::commands::run_tree::RunTreeArgs;
use lifeguard::commands::show_effects::ShowEffectsArgs;

#[derive(Parser)]
#[command(args_conflicts_with_subcommands = true, version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[command(flatten)]
    analyze: AnalyzeArgs,
}

#[derive(Subcommand)]
enum Commands {
    /// [Default Behavior] Analyze a source DB to determine which modules can be safely lazily imported
    Analyze(AnalyzeArgs),
    /// Assemble cached library outputs into the final Lifeguard output for a binary
    AnalyzeBinary(AnalyzeBinaryArgs),
    /// Analyze a Python library and output a cache file for map-reduce analysis
    AnalyzeLibrary(AnalyzeLibraryArgs),
    /// Analyze all Python files in a directory tree
    RunTree(RunTreeArgs),
    /// Dump effects for a single Python file (.py or .pyi)
    ShowEffects(ShowEffectsArgs),
    /// Print a MessagePack analysis output file as JSON
    MsgpackToJson(MsgpackToJsonArgs),
    /// Generate a source DB JSON file from a directory tree
    GenSourceDb(GenSourceDbArgs),
    /// Compare single-pass and incremental outputs for the same source DB (CI check)
    ComparePaths(ComparePathsArgs),
    /// Check the deployed per-library caches cover the target's whole source DB (CI check)
    CheckCacheCoverage(CheckCacheCoverageArgs),
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args = Cli::parse();

    match args.command {
        Some(Commands::Analyze(args)) => lifeguard::commands::analyze::run(args),
        Some(Commands::AnalyzeBinary(args)) => lifeguard::commands::analyze_binary::run(args),
        Some(Commands::AnalyzeLibrary(args)) => lifeguard::commands::analyze_library::run(args),
        Some(Commands::RunTree(args)) => lifeguard::commands::run_tree::run(args),
        Some(Commands::ShowEffects(args)) => lifeguard::commands::show_effects::run(args),
        Some(Commands::MsgpackToJson(args)) => lifeguard::commands::msgpack_to_json::run(args),
        Some(Commands::GenSourceDb(args)) => lifeguard::commands::gen_source_db::run(args),
        Some(Commands::ComparePaths(args)) => lifeguard::commands::compare_paths::run(args),
        Some(Commands::CheckCacheCoverage(args)) => {
            lifeguard::commands::check_cache_coverage::run(args)
        }
        None => lifeguard::commands::analyze::run(args.analyze),
    }
}
