//! `ckpt-holder-scan` — run through `sudo -n` by `ckpt ws reclaim --stale
//! --sudo-scan`. All behavior lives in the library; this shell only maps argv,
//! output and the exit code.
#![forbid(unsafe_code)]

use std::io::Write;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let sudo_uid = std::env::var("SUDO_UID").ok();
    let sudo_gid = std::env::var("SUDO_GID").ok();
    match checkpoint_holder_scan::run(&argv, sudo_uid.as_deref(), sudo_gid.as_deref()) {
        Ok(out) => {
            let mut stdout = std::io::stdout().lock();
            if stdout
                .write_all(&out)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                std::process::exit(1);
            }
        }
        Err(why) => {
            eprintln!("ckpt-holder-scan: {why}");
            std::process::exit(2);
        }
    }
}
