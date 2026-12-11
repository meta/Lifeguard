/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

use crate::commands::read_msgpack;

/// Print a MessagePack analysis output file as JSON, for reading it or piping it to `jq`.
#[derive(Parser)]
pub struct MsgpackToJsonArgs {
    /// Path to an output file written with `--output-format msgpack`
    pub path: PathBuf,
}

pub fn run(args: MsgpackToJsonArgs) -> Result<()> {
    let analysis = read_msgpack(&args.path)?;
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &analysis)?;
    writeln!(stdout)?;
    Ok(())
}
