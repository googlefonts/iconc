//! Standalone `iconc` CLI binary.

#![forbid(unsafe_code)]

use iconc::StdFileProvider;
use iconc::cli::CliArgs;
use std::process::ExitCode;

fn main() -> ExitCode {
    CliArgs::parse_args().run(&StdFileProvider)
}
