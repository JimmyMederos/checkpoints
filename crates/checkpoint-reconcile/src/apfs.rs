//! Component indexes shared by pure planning and live APFS preflight.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;

#[derive(Default)]
pub(crate) struct Names {
    primary: HashMap<String, Option<String>>,
    uppercase: HashMap<String, Option<String>>,
}

impl Names {
    pub(crate) fn insert(&mut self, policy: ApfsNamePolicy, name: &str) {
        fn add(index: &mut HashMap<String, Option<String>>, key: &str, name: &str) {
            index
                .entry(key.to_string())
                .and_modify(|found| {
                    if found.as_deref() != Some(name) {
                        *found = None;
                    }
                })
                .or_insert_with(|| Some(name.to_string()));
        }
        let key = policy.comparison_key(name);
        add(&mut self.primary, key.primary(), name);
        if let Some(upper) = key.uppercase() {
            add(&mut self.uppercase, upper, name);
        }
    }

    /// A unique spelling among the siblings under both comparison keys.
    pub(crate) fn find(&self, policy: ApfsNamePolicy, name: &str) -> Result<Option<&str>, ()> {
        let key = policy.comparison_key(name);
        let primary = self.primary.get(key.primary());
        let uppercase = key.uppercase().and_then(|key| self.uppercase.get(key));
        match (primary, uppercase) {
            (Some(None), _) | (_, Some(None)) => Err(()),
            (Some(Some(a)), Some(Some(b))) if a != b => Err(()),
            (Some(Some(found)), _) | (_, Some(Some(found))) => Ok(Some(found)),
            (None, None) => Ok(None),
        }
    }
}

pub(crate) fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

pub(crate) fn collision(path: &str, other: &str) -> CheckpointError {
    refusal(
        "files/apfs-name-collision",
        format!("APFS names at {path:?} and {other:?} collide, so nothing was changed"),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("other", JsonValue::from(other)),
        ]),
    )
}

pub(crate) fn unproven(path: &str) -> CheckpointError {
    refusal(
        "restore/apfs-name-unproven",
        format!("could not prove the APFS name binding for {path:?}"),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

pub(crate) fn validate_path(policy: ApfsNamePolicy, path: &str) -> Result<(), CheckpointError> {
    for part in path.split('/') {
        policy.validate_component(part)?;
    }
    checkpoint_fs::validate_rel_path(path)?;
    Ok(())
}

pub(crate) fn validate_paths<'a>(
    policy: ApfsNamePolicy,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), CheckpointError> {
    let mut siblings = HashMap::<&str, Names>::new();
    let mut leaves = HashSet::new();
    let mut dirs = HashSet::new();
    for path in paths {
        validate_path(policy, path)?;
        if !leaves.insert(path) || dirs.contains(path) {
            return Err(collision(path, path));
        }
        let mut parent = "";
        for (at, _) in path
            .match_indices('/')
            .chain(std::iter::once((path.len(), "")))
        {
            let here = &path[..at];
            if at < path.len() {
                if leaves.contains(here) {
                    return Err(collision(path, here));
                }
                if !dirs.insert(here) {
                    parent = here;
                    continue;
                }
            }
            let start = if parent.is_empty() {
                0
            } else {
                parent.len() + 1
            };
            let name = &path[start..at];
            let names = siblings.entry(parent).or_default();
            if let Some(other) = names.find(policy, name).map_err(|()| unproven(here))? {
                return Err(collision(here, &join(parent, other)));
            }
            names.insert(policy, name);
            parent = here;
        }
    }
    Ok(())
}

/// Every observed component, including implicit directories and special
/// entries. A path is matched by descending each uniquely named directory.
pub(crate) struct ObservedPaths {
    policy: ApfsNamePolicy,
    siblings: HashMap<String, Names>,
}

impl ObservedPaths {
    pub(crate) fn new<'a>(policy: ApfsNamePolicy, paths: impl Iterator<Item = &'a str>) -> Self {
        let mut siblings = HashMap::<String, Names>::new();
        let mut seen = HashSet::new();
        for path in paths {
            let mut parent = "";
            for (at, _) in path
                .match_indices('/')
                .chain(std::iter::once((path.len(), "")))
            {
                let here = &path[..at];
                if seen.insert(here) {
                    let start = if parent.is_empty() {
                        0
                    } else {
                        parent.len() + 1
                    };
                    siblings
                        .entry(parent.to_string())
                        .or_default()
                        .insert(policy, &path[start..at]);
                }
                parent = here;
            }
        }
        Self { policy, siblings }
    }

    pub(crate) fn find(&self, path: &str) -> Result<Option<String>, CheckpointError> {
        let mut parent = String::new();
        for part in path.split('/') {
            let Some(names) = self.siblings.get(&parent) else {
                return Ok(None);
            };
            let Some(found) = names.find(self.policy, part).map_err(|()| unproven(path))? else {
                return Ok(None);
            };
            parent = join(&parent, found);
        }
        Ok(Some(parent))
    }
}
