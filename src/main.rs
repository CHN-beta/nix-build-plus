//! Binary entry point for `nix-build-plus`.

use clap::Parser as _;

/// Parses CLI flags and runs the `nix-build-plus` runtime.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = nix_build_plus::config::CliArgs::parse();
    nix_build_plus::run(cli).await
}
