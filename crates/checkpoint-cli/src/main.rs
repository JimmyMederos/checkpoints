#![forbid(unsafe_code)]
fn main() {
    // An armed crash point dies by SIGKILL, not abort(): no core dump, so no
    // crash reporter runs as root where the next holder scan would find it.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(checkpoint_cli::run_os(args));
}
