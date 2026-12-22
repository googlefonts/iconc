//! Command line entry point.

#![forbid(unsafe_code)]

use iconc::cli::CliArgs;
use iconc::{StdFileReader, parse_nam};
use std::process::ExitCode;

fn main() -> ExitCode {
    CliArgs::parse_args().run(&StdFileReader, &parse_nam)
}
