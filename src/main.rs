use std::io::{self, Write};
use std::process::ExitCode;

use fastdu::app::{self, AppError};
use fastdu::build_info;
use fastdu::cli::{self, Command, PROGRAM, VERSION};
use fastdu::errors::strerror;
use fastdu::ui::term;

fn print_stdout(text: &str) -> ExitCode {
    match io::stdout()
        .write_all(text.as_bytes())
        .and_then(|()| io::stdout().flush())
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "{PROGRAM}: error writing to standard output: {}",
                strerror(&e)
            );
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        term::emergency_restore();
        default_hook(info);
    }));

    let mut arguments = std::env::args_os().skip(1);
    if let (Some(first), None) = (arguments.next(), arguments.next())
        && first == build_info::ARGUMENT
    {
        return print_stdout(&format!("{}\n", build_info::json()));
    }

    let command = match cli::parse(std::env::args_os().skip(1)) {
        Ok(c) => c,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match command {
        Command::Help => print_stdout(&cli::help_text()),
        Command::Version => print_stdout(&format!("{PROGRAM} {VERSION}\n")),
        Command::Run(config) => match app::run(*config) {
            Ok(()) | Err(AppError::Quit) => ExitCode::SUCCESS,
            Err(AppError::Reported) => ExitCode::FAILURE,
            Err(AppError::Message(message)) => {
                eprintln!("{message}");
                ExitCode::FAILURE
            }
            Err(AppError::Io(e)) => {
                eprintln!("{PROGRAM}: terminal error: {}", strerror(&e));
                ExitCode::FAILURE
            }
        },
    }
}
