// SPDX-License-Identifier: GPL-3.0-only
// A Rust port of ld-icons 0.5.2 by Thomas Funk.
mod app;
mod clipboard;
mod config;
mod desktop;
mod drag;
mod drives;
mod i18n;
mod menu;
mod paint;
mod rename;
mod surface;
mod transfers;
mod wayland;

use std::path::PathBuf;

use clap::Parser;
use config::Config;

#[derive(Parser)]
#[command(
    version,
    long_version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_HASH"), ")"),
    about
)]
struct Args {
    /// Directory to display instead of the XDG Desktop directory
    #[arg(long)]
    desktop: Option<PathBuf>,

    /// TOML configuration file
    #[arg(short, long, value_name = "FILE")]
    conf: Option<PathBuf>,

    /// Icon positions JSON file
    #[arg(short, long, value_name = "FILE")]
    pos: Option<PathBuf>,

    /// Log pointer button events to stderr
    #[arg(long)]
    verbose: bool,
}

impl Args {
    fn config(&self) -> Config {
        Config::load(self.conf.clone(), self.desktop.clone(), self.pos.clone())
    }
}

fn main() -> std::process::ExitCode {
    match wayland::run(Args::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ldirs: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
