use std::io;
use std::process::ExitCode;

use clap::Parser;
use victory_mcp::{DEFAULT_INSTANCE, call, valid_instance};

mod protocol;

#[derive(Parser)]
#[command(version, about = "MCP stdio server for a local VIctory session")]
struct Args {
    /// Name of the game bridge, set by VICTORY_MCP_INSTANCE in the game process.
    #[arg(long, default_value = DEFAULT_INSTANCE)]
    instance: String,
}

fn main() -> ExitCode {
    let args = Args::parse();
    if !valid_instance(&args.instance) {
        eprintln!("victory-mcp: instance must contain 1–48 letters, digits, hyphens or underscores");
        return ExitCode::FAILURE;
    }
    match protocol::serve(io::stdin().lock(), io::stdout().lock(), |tool| call(&args.instance, tool)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("victory-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}
