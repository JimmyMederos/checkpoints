//! Private CLI facade for `diff`.

mod command;
mod render;

pub(crate) use command::cmd_diff;
#[cfg(target_os = "linux")]
pub(crate) use render::{escape_content, push_hunks};
