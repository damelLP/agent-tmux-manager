//! `atm-launcher`: reads one spec from stdin, detaches, and is the agent's parent for as long as it runs.

fn main() {
    std::process::exit(atmd::launcher::run());
}
