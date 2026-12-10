//! Linux per-directory casefold capability.

use rustix::io::retry_on_intr;

use super::StdDir;
use crate::backend::NameSemantics;

pub(super) fn linux_supports_per_dir_casefold(dir: &StdDir) -> bool {
    let Ok(stat) = retry_on_intr(|| rustix::fs::fstatfs(&dir.file)) else {
        return false;
    };
    NameSemantics::linux_type_supports_per_dir_casefold(stat.f_type as u32)
}
