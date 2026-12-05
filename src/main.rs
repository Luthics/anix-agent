use std::process::ExitCode;

use clap::Parser;

use anix_tui::cli::{Cli, SubCommand};

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(SubCommand::ApproveWrap {
            ipc,
            worker_id,
            wrapped,
        }) => return anix_tui::approve::run_approve_wrap(&ipc, &worker_id, &wrapped),
        Some(SubCommand::Update {
            check,
            version,
            anix_version,
            tui_only,
            anix_only,
            prefix,
            force,
        }) => {
            return anix_tui::update::run_update(&anix_tui::update::UpdateOptions {
                check,
                version,
                anix_version,
                tui_only,
                anix_only,
                prefix,
                force,
            });
        }
        None => {}
    }

    match anix_tui::app::run_interactive(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("anix-tui: {err}");
            ExitCode::FAILURE
        }
    }
}
