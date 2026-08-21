//! `checkpoint-recover` — the standalone recovery binary (the Rust answer to
//! `node packages/checkpoint-engine/recover.mjs`). All behavior lives in the
//! library; this shell only maps argv and the exit code.

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(checkpoint_recover::cli::run(&argv));
}
