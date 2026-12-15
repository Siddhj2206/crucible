mod cli;
mod gui;

use std::env;
use std::io;
use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    match cli::Cli::try_parse() {
        Ok(parsed) => cli::dispatch(parsed),
        Err(err) => {
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::from(cli::exit_code::OK);
            }
            let wants_json = env::args().any(|a| a == "--json");
            if wants_json {
                cli::emit_json_error(&err.to_string(), cli::exit_code::INVALID)
            } else {
                let _ = err.print();
                ExitCode::from(cli::exit_code::INVALID)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn cli_parses_all_agent_subcommands() {
        let default_cli = Cli::try_parse_from(["crucible"]).unwrap();
        assert!(default_cli.command.is_none());

        let doctor = Cli::try_parse_from(["crucible", "doctor", "--json"]).unwrap();
        assert!(matches!(doctor.command, Some(Command::Doctor)));
        assert!(doctor.json);

        let run = Cli::try_parse_from([
            "crucible",
            "run",
            "mercury",
            "--ephemeral",
            "--headless",
            "--safe-2d",
            "--detach",
        ])
        .unwrap();
        assert!(matches!(
            run.command,
            Some(Command::Run {
                ephemeral: true,
                headless: true,
                safe_2d: true,
                detach: true,
                detached_supervisor: false,
                ..
            })
        ));

        let exec =
            Cli::try_parse_from(["crucible", "exec", "mercury", "--", "uname", "-a"]).unwrap();
        assert!(matches!(exec.command, Some(Command::Exec { .. })));

        let console =
            Cli::try_parse_from(["crucible", "console", "mercury", "--tail", "50"]).unwrap();
        assert!(matches!(
            console.command,
            Some(Command::Console {
                tail: Some(50),
                follow: false,
                ..
            })
        ));
    }

    #[test]
    fn triton_stack_is_linked() {
        let _scheme = triton_design::Scheme::reference(triton_design::Variant::Dark);
        let theme = triton_kit::Theme::dark();
        let _divider: triton_engine::ui::Element<()> =
            triton_kit::divider(triton_kit::Orientation::Horizontal, &theme);
    }
}
