use std::process::ExitCode;

use clap::Parser;

use anix_agent::cli::{Cli, SubCommand};

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(SubCommand::Daemon(args)) => return anix_web::run_daemon(*args),
        Some(SubCommand::Web(args)) => return anix_web::run(*args),
        Some(SubCommand::Session(args)) => return anix_web::run_session(*args),
        Some(SubCommand::Hive { command }) => return anix_hive::cli::run(*command),
        Some(SubCommand::Wf(args)) => return anix_workflow::cli::run(*args),
        Some(SubCommand::Acp { command }) => return anix_acp::cli::run(*command),
        Some(SubCommand::Store(args)) => return anix_web::run_store(*args),
        Some(SubCommand::Plugin(args)) => return anix_web::run_plugin(*args),
        Some(SubCommand::Bot(args)) => return anix_web::run_bot(*args),
        Some(SubCommand::Trigger(args)) => return anix_web::run_trigger(*args),
        Some(SubCommand::ApproveWrap {
            ipc,
            worker_id,
            wrapped,
        }) => return anix_agent::approve::run_approve_wrap(&ipc, &worker_id, &wrapped),
        Some(SubCommand::Update {
            check,
            version,
            anix_version,
            agent_only,
            anix_only,
            prefix,
            force,
        }) => {
            return anix_agent::update::run_update(&anix_agent::update::UpdateOptions {
                check,
                version,
                anix_version,
                agent_only,
                anix_only,
                prefix,
                force,
            });
        }
        None => {}
    }

    match anix_agent::app::run_interactive(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("anix-agent: {err}");
            ExitCode::FAILURE
        }
    }
}
