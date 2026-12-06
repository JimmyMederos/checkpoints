//! Private CLI adapters for file-bearing verbs.

mod load;
mod resolve;
mod take;

pub(crate) use load::cmd_load;
pub(crate) use resolve::{cmd_resolve, resolution_flag};
pub(crate) use take::cmd_take;
