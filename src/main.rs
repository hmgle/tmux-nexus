mod action;
mod capture;
mod cli;
mod config;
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
        eprintln!("tmux-nexus: {err:#}");
        std::process::exit(1);
    }
}
