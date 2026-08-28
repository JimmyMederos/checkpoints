//! Private CLI adapters for head-only store transactions.

mod delete;
mod fork;

pub(crate) use delete::cmd_delete;
pub(crate) use fork::cmd_fork;
