use std::io;

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};

#[derive(Debug, Parser)]
struct Args {
    shell: Shell,
}

fn main() {
    let args = Args::parse();
    let mut command = nix_installed::Cli::command();
    let bin_name = command.get_name().to_owned();

    generate(args.shell, &mut command, bin_name, &mut io::stdout());
}
