//! The RUNNER compilation of the g4-conf lane (see g4_conf.rs for the lane
//! itself and Cargo.toml for why it compiles twice). This thin wrapper
//! mounts the SAME source as a module so this harness=false target can
//! carry a real `main` — the out-of-process ceremony dispatch — without
//! two build targets sharing one path (which cargo cannot express without
//! a warning on every build).

#[path = "g4_conf.rs"]
mod lane;

fn main() {
    lane::main();
}
