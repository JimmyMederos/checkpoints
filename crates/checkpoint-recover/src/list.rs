//! The file list of a checkpoint, from either codec that a files lane has
//! (docs/STORE-FORMAT.md §7 and §13). In codec 2 it is stored in parts, and
//! a part that is lost costs the files it names and no others.

use checkpoint_format::files_list::{Covers, KnownParts, List, ListVisit, ListWalk, PartRef};
use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::budget::{override_hint, BudgetPolicy};
use checkpoint_fs::ByteBudget;

use crate::receipt::BadEntry;
use crate::store::StoreRoot;
use crate::RecoverError;

/// The newest codec whose list this program can read.
const NEWEST_CODEC: i64 = 2;

pub(crate) struct FileList {
    pub(crate) rows: Vec<JsonValue>,
    /// One entry for each stretch of the list that could not be read.
    pub(crate) lost: Vec<BadEntry>,
}

/// The rows of the list in `payload`, which was written by `codec`. `size` is
/// what the manifest itself took of the `files-manifest` budget.
pub(crate) fn read(
    store: &StoreRoot,
    policy: &BudgetPolicy,
    codec: i64,
    payload: &JsonObject,
    size: usize,
) -> Result<FileList, RecoverError> {
    if codec > NEWEST_CODEC {
        return Err(RecoverError::new(format!(
            "recover/codec-too-new: the file list was written by codec v{codec}, and this \
             version of checkpoint-recover reads up to v{NEWEST_CODEC}: the checkpoint is not \
             damaged, use a newer version"
        )));
    }
    if codec < 2 {
        // ECMAScript `for (const entry of undefined)`: uncaught TypeError, mirrored.
        return match payload.get("entries") {
            None => Err(RecoverError::new("undefined is not iterable")),
            Some(JsonValue::Array(rows)) => Ok(FileList {
                rows: rows.clone(),
                lost: Vec::new(),
            }),
            // Format-locked away (entries is always an array); typed, same exit path.
            Some(_) => Err(RecoverError::new(
                "recover/bad-manifest: payload.entries is not an array",
            )),
        };
    }

    let budget = policy.apply(ByteBudget::FILES_MANIFEST);
    let mut left = ByteBudget {
        bytes: budget.bytes.saturating_sub(size as u64),
        ..budget
    };
    let fetch = |part: &ContentHash| match store.read_manifest_within(left, part.as_str()) {
        Ok(bytes) => {
            left.bytes = left.bytes.saturating_sub(bytes.len() as u64);
            Ok(bytes)
        }
        // Not lost, and what the rest of the list has cannot be said.
        Err(error) if error.over_budget => Err(RecoverError::over_budget(format!(
            "the parts of the file list exceed the {role} budget of {} bytes; {}",
            budget.bytes,
            override_hint(budget.role),
            role = budget.role,
        ))),
        Err(error) => Err(error),
    };
    let mut found = Found {
        list: FileList {
            rows: Vec::new(),
            lost: Vec::new(),
        },
    };
    let list = List::take_from(&mut payload.clone())?;
    ListWalk::new(fetch, &mut KnownParts::default()).walk(list, &mut found)?;
    Ok(found.list)
}

struct Found {
    list: FileList,
}

impl ListVisit<RecoverError> for Found {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), RecoverError> {
        self.list.rows.extend(rows);
        Ok(())
    }

    fn again(&mut self, part: &PartRef, covers: &Covers, sound: bool) -> Result<(), RecoverError> {
        if !sound {
            let error = format!("part {} is lost, as said above", part.hash);
            self.list.lost.push(lost(covers, &error));
        }
        Ok(())
    }

    fn broken(
        &mut self,
        _part: &PartRef,
        covers: &Covers,
        error: RecoverError,
    ) -> Result<(), RecoverError> {
        if error.over_budget {
            return Err(error);
        }
        self.list.lost.push(lost(covers, &error.message));
        Ok(())
    }
}

fn lost(covers: &Covers, why: &str) -> BadEntry {
    BadEntry {
        path: covers.to_string(),
        error: format!("this part of the file list is lost: {why}"),
    }
}

impl From<CheckpointError> for RecoverError {
    fn from(error: CheckpointError) -> Self {
        RecoverError::new(error.to_string())
    }
}
