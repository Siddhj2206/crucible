use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "crucible",
    version,
    about = "Fast, lightweight, Wayland-native Linux VM manager"
)]
struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show Crucible environment and host virtualization capabilities.
    Doctor,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        None => {
            tracing::info!(app = crucible_core::APP_ID, "GUI not implemented yet");
            println!(
                "crucible {} (triton-engine/triton-kit wired; GUI coming in Phase 2)",
                env!("CARGO_PKG_VERSION")
            );
        }
        Some(Command::Doctor) => {
            if cli.json {
                println!(
                    "{{\"app\":\"{}\",\"status\":\"bootstrap\"}}",
                    crucible_core::APP_ID
                );
            } else {
                println!("crucible: workspace bootstrap ready");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_default_and_doctor() {
        let default_cli = Cli::try_parse_from(["crucible"]).unwrap();
        assert!(default_cli.command.is_none());
        assert!(!default_cli.json);

        let doctor_cli = Cli::try_parse_from(["crucible", "doctor", "--json"]).unwrap();
        assert!(matches!(doctor_cli.command, Some(Command::Doctor)));
        assert!(doctor_cli.json);
    }

    #[test]
    fn triton_stack_is_linked() {
        let _scheme = triton_design::Scheme::reference(triton_design::Variant::Dark);
        let theme = triton_kit::Theme::dark();
        let _divider: triton_engine::ui::Element<()> =
            triton_kit::divider(triton_kit::Orientation::Horizontal, &theme);
    }
}
