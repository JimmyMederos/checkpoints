//! End-to-end destructive restore proofs, separated by safety responsibility.

mod common;
#[path = "execute_resume/consent_matrix.rs"]
mod consent_matrix;
#[path = "execute_resume/execution.rs"]
mod execution;
#[path = "execute_resume/rendering.rs"]
mod rendering;
#[path = "execute_resume/staleness.rs"]
mod staleness;
#[path = "execute_resume/supersede.rs"]
mod supersede;
#[path = "execute_resume/support.rs"]
mod support;
