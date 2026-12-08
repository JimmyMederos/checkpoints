//! `checkpoint-recover` — the standalone recovery binary. All behavior lives
//! in the library; this shell only maps argv and the exit code.
#![forbid(unsafe_code)]

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(checkpoint_recover::cli::run(&argv));
}
