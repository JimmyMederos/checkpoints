//! Private CLI adapters for file-bearing verbs.

mod load;
mod take;

pub(crate) use load::cmd_load;
pub(crate) use take::cmd_take;
