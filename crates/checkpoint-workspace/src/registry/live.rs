//! Is the tree of a record there, and is it the one that is meant?

use super::*;

/// The cheap check `ws list` makes for one record.
pub fn liveness(record: &Record) -> Liveness {
    let path = Path::new(&record.path);
    let path_state = match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => PathState::Ok,
        Ok(_) => PathState::NotDirectory,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PathState::Missing,
        Err(e) => PathState::Unreadable(e.to_string()),
    };
    if path_state != PathState::Ok {
        return Liveness {
            path: path_state,
            marker: MarkerState::NotChecked,
        };
    }
    let marker = match PlatformRootedDir::open(path).and_then(|dir| read_marker(&dir)) {
        Ok(MarkerRead::Absent) => match worktree::linked(path) {
            Ok(Some(git)) if git.is_known_as(record) => MarkerState::ById,
            Err(err) => MarkerState::Unreadable(err.message),
            _ => MarkerState::Missing,
        },
        Ok(MarkerRead::Foreign) => MarkerState::Mismatch,
        Ok(MarkerRead::Valid(m)) => {
            if m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce {
                MarkerState::Ok
            } else {
                MarkerState::Mismatch
            }
        }
        Err(err) => MarkerState::Unreadable(err.message),
    };
    Liveness {
        path: path_state,
        marker,
    }
}
