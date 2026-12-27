use clap::{Parser, error::ErrorKind};
use rp::{Cli, execute};
use std::io::Write;
use std::process::ExitCode;

fn parse_cli() -> Result<Cli, ExitCode> {
    match Cli::try_parse() {
        Ok(cli) => Ok(cli),
        Err(error) => {
            // Help and version output are static. Other parse errors could echo
            // arbitrary argument values, so report them without repeating input.
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let code = if error.use_stderr() {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                };
                let _ = error.print();
                Err(code)
            } else {
                let line = "rp: error [INVALID_ARGUMENTS]: Invalid command line. Run 'rp --help' for usage.\n";
                let _ = std::io::stderr().write_all(line.as_bytes());
                Err(ExitCode::from(2))
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = match parse_cli() {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    let json_output = cli.json;
    match execute(cli).await {
        Ok(output) => {
            if std::io::stdout().write_all(output.as_bytes()).is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            let line = format!("{}\n", error.render(json_output));
            let _ = std::io::stderr().write_all(line.as_bytes());
            ExitCode::FAILURE
        }
    }
}
