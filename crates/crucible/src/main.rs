use anyhow::Result;
use clap::{Parser, Subcommand};
use crucible_core::{HostCapabilities, StorageLayout};
use serde::Serialize;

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

#[derive(Debug, Serialize)]
struct DoctorReport {
    app: &'static str,
    ready: bool,
    storage: StorageLayout,
    capabilities: HostCapabilities,
    warnings: Vec<String>,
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
        Some(Command::Doctor) => run_doctor(cli.json)?,
    }

    Ok(())
}

fn run_doctor(as_json: bool) -> Result<()> {
    let storage = StorageLayout::from_env()?;
    let capabilities = HostCapabilities::probe();
    let warnings = capabilities.warnings();
    let report = DoctorReport {
        app: crucible_core::APP_ID,
        ready: capabilities.is_ready_to_boot(),
        storage,
        capabilities,
        warnings,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "crucible {} — host check ({})",
        env!("CARGO_PKG_VERSION"),
        if report.ready { "ready" } else { "not ready" }
    );
    println!("  data dir:   {}", report.storage.data_dir.display());
    println!("  state dir:  {}", report.storage.state_dir.display());
    println!(
        "  kvm:        {} ({})",
        report.capabilities.kvm.path.display(),
        if report.capabilities.kvm.accessible {
            "rw"
        } else if report.capabilities.kvm.exists {
            "no access"
        } else {
            "missing"
        }
    );
    print_binary("qemu", report.capabilities.qemu.as_ref());
    print_binary("qemu-img", report.capabilities.qemu_img.as_ref());
    print_binary("virtiofsd", report.capabilities.virtiofsd.as_ref());
    print_binary("passt", report.capabilities.passt.as_ref());
    match &report.capabilities.ovmf {
        Some(ovmf) => println!("  ovmf:       {}", ovmf.code.display()),
        None => println!("  ovmf:       missing"),
    }
    println!(
        "  graphics:   recommended={:?} (venus={}, virgl={}, displays=[{}])",
        report.capabilities.graphics.recommended,
        report.capabilities.graphics.venus,
        report.capabilities.graphics.virgl,
        report.capabilities.graphics.display_backends.join(", ")
    );
    if !report.warnings.is_empty() {
        println!("warnings:");
        for w in &report.warnings {
            println!("  - {w}");
        }
    }

    Ok(())
}

fn print_binary(label: &str, info: Option<&crucible_core::BinaryInfo>) {
    let tag = format!("{label}:");
    match info {
        Some(b) => match &b.version {
            Some(v) => println!("  {tag:<11} {} ({v})", b.path.display()),
            None => println!("  {tag:<11} {}", b.path.display()),
        },
        None => println!("  {tag:<11} missing"),
    }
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
