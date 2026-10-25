//! Explicit, engine-independent opt-in reader; ordinary CLI stays unchanged.
#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() == 11
        && args[0] == "bundle"
        && args[1] == "--store"
        && args[3] == "--worktree-checkpoint"
        && args[5] == "--common-checkpoint"
        && args[7] == "--worktree-id"
        && args[9] == "--out"
    {
        match checkpoint_recover::recover::recover_linked_bundle(
            std::path::Path::new(&args[2]),
            &args[4],
            &args[6],
            &args[8],
            std::path::Path::new(&args[10]),
            &checkpoint_fs::budget::BudgetPolicy::new(),
        ) {
            Ok(receipt) => println!(
                "{}",
                checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(receipt))
                    .expect("bounded receipt")
            ),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.len() != 6 || args[0] != "--store" || args[2] != "--ref" || args[4] != "--out" {
        eprintln!("expected --store PATH --ref ID --out PATH, or bundle --store PATH --worktree-checkpoint ID --common-checkpoint ID --worktree-id NAME --out PATH");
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
