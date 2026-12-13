mod action;
mod capture;
mod cli;
mod config;
mod ctl;
mod index;
mod manage;
mod motion;
mod picker;
mod preview;
mod search;
mod tmux;
mod types;
mod util;

fn main() {
    if let Err(err) = cli::run() {
        if let Some(exit) = err.downcast_ref::<cli::ExitError>() {
            if let Some(message) = exit.message.as_deref() {
                eprintln!("tmux-nexus: {message}");
            }
            std::process::exit(exit.code);
        }
        eprintln!("tmux-nexus: {err:#}");
        std::process::exit(1);
    }
}
