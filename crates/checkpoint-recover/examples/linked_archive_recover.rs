//! Explicit, engine-independent opt-in reader; ordinary CLI stays unchanged.
#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 6 || args[0] != "--store" || args[2] != "--ref" || args[4] != "--out" {
        eprintln!("expected --store PATH --ref ID --out PATH");
        std::process::exit(2);
    }
    match checkpoint_recover::recover::recover_linked_archive(
        std::path::Path::new(&args[1]),
        &args[3],
        std::path::Path::new(&args[5]),
        &checkpoint_fs::budget::BudgetPolicy::new(),
    ) {
        Ok(outcome) => {
            println!("{}", outcome.receipt_json);
            std::process::exit(outcome.exit_code);
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linked archive prototype is Linux-only");
    std::process::exit(2);
}
