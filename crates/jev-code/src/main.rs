mod args;

use std::process::ExitCode;

fn main() -> ExitCode {
    match args::Args::parse_from(std::env::args_os()) {
        Ok(args) if args.help => {
            print!("{}", args::HELP);
            ExitCode::SUCCESS
        }
        Ok(args) if args.version => {
            println!("{}", args::VERSION);
            ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!("The interactive session is not wired yet.");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
