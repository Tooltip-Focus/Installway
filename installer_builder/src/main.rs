// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

mod banner;
mod cli;
mod config;
mod embed;
mod features;
mod icon;
mod keygen;
mod keys;
mod license;
mod pack;
mod payload;
mod toolchain;
mod version;

use anyhow::Result;
use clap::Parser;

fn main() -> Result<()> {
    let cli = cli::Cli::parse();
    match cli.command {
        cli::Command::Keygen(a) => keygen::run(&a),
        cli::Command::Pack(cli) => {
            let cfg = config::PackArgs::resolve(*cli)?;
            pack::run(&cfg)
        }
    }
}
