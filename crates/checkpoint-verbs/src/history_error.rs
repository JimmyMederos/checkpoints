use checkpoint_format::CheckpointError;

pub(crate) fn flatten(error: checkpoint_history::error::Error) -> CheckpointError {
    error.into_checkpoint("store read")
}
