use std::process::ExitCode;

fn main() -> ExitCode {
    match nix_installed::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}
