//! Phases 2 and 3 — the RESCUE and the DURABLE INTENT. Nothing below this
//! line may run before the rescue exists, and the intent is written BEFORE
//! anything is unlinked.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, PlatformRootedDir};

use super::admission::{VerifiedFresh, WitnessedRescue};
use super::{now_iso, refuse, RestoreContext, Site};
use crate::announce::{Announcement, ManifestEntry};
use crate::describe::{Lineage, RescueNote, RestoreIntent, RestorePhase};
use crate::RescueSink;

/// Phase 2 — RESCUE FIRST. Nothing below this line may run before it. Every
/// run takes its own: a run that carried an earlier process's rescue could
/// not say what is in it, and deleted files edited since with nothing
/// holding them (docs/HAZARDS.md H133).
pub(crate) fn phase_rescue<S: RescueSink>(
    site: &Site<'_>,
    rescue: Option<&S>,
) -> Result<WitnessedRescue, CheckpointError> {
    // Preflight already refused a rescue-less destructive run; restated
    // for the type system (never unreachable! in a safety path).
    let Some(rescue) = rescue else {
        return Err(refuse(
            "restore/no-rescue",
            "a destructive restore requires a rescue sink; the pre-restore tree is captured before anything is unlinked and that is not optional",
            JsonObject::new(),
        ));
    };
    // Check the path before capture. The walk itself uses the held root.
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    checkpoint_format::seam::pause_point("restore:root-checked-before-rescue");
    let case_insensitive_non_apfs =
        site.apfs.is_none() && site.authority.name_semantics().case_insensitive;
    let extra_required_paths = if case_insensitive_non_apfs {
        non_apfs_required_rescue_paths(site.rooted, &site.plan.entries, site.skipped_writes)?
    } else {
        Vec::new()
    };
    let required: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => extra_required_paths.iter().map(String::as_str).collect(),
    };
    let r = rescue.capture_from_authority(site.authority, &required)?;
    let (rescue_ref, rescue_head, rescue_id) = (r.ref_, r.head, r.id);
    if rescue_ref.is_empty() {
        return Err(refuse(
            "restore/rescue-failed",
            "the rescue capture produced no reference; refusing to delete anything without one",
            JsonObject::new(),
        ));
    }
    // A directory that held nothing has nothing a restore could lose, and
    // every path in it is "created after the rescue".
    let digests = match r.digests {
        Some(digests) => digests.with_case_folding(case_insensitive_non_apfs),
        None if rescue_ref == crate::NOTHING_TO_RESCUE => {
            crate::RescueDigests::empty().with_case_folding(case_insensitive_non_apfs)
        }
        // The sink took a copy but cannot say what is in it. The restore
        // would have to delete and replace on trust: it does not start.
        None => {
            return Err(refuse(
                "restore/rescue-unverifiable",
                format!(
                    "the rescue ({rescue_ref}) cannot say what it holds, so the restore cannot check that \
                     a file is in it before deleting or replacing the file. Nothing was changed"
                ),
                JsonObject::new(),
            ));
        }
    };
    Ok(WitnessedRescue {
        ref_: rescue_ref,
        head: rescue_head,
        id: rescue_id,
        digests,
        extra_required_paths,
    })
}

/// On-disk files and symlinks exposed to writable manifest entries on a
/// case-insensitive destination off APFS (Windows NTFS, Linux vfat/exFAT/SMB/
/// ntfs3/casefold ext4; docs/HAZARDS.md H179). Passing their on-disk spellings
/// as required rescue paths ensures the rescue walk descends into an ignored
/// directory such as `build/` to capture an existing `build/x` that a folded
/// write `Build/x` (or a later `--abort`) will open, while leaving ignored
/// siblings untouched and out of the rescue.
fn non_apfs_required_rescue_paths(
    rooted: &PlatformRootedDir,
    entries: &[ManifestEntry],
    skipped_writes: &HashSet<&str>,
) -> Result<Vec<String>, CheckpointError> {
    let mut cache: HashMap<String, Option<DirListing>> = HashMap::new();
    let mut paths: Vec<String> = Vec::new();
    for entry in entries {
        let rel = entry.path();
        if skipped_writes.contains(rel) {
            continue;
        }
        if let Some(on_disk) = resolve_on_disk_leaf(rooted, rel, &mut cache)? {
            paths.push(on_disk);
        }
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

struct DirListing {
    entries: Vec<(String, EntryKind)>,
    exact: HashMap<String, usize>,
    folded: Option<HashMap<String, Vec<usize>>>,
}

impl DirListing {
    fn from_raw(raw: Vec<DirEntryInfo>) -> Self {
        let mut entries = Vec::with_capacity(raw.len());
        let mut exact = HashMap::with_capacity(raw.len());
        for item in raw {
            let Some(name) = item.name.to_str() else {
                continue;
            };
            let idx = entries.len();
            exact.insert(name.to_string(), idx);
            entries.push((name.to_string(), item.kind));
        }
        Self {
            entries,
            exact,
            folded: None,
        }
    }

    fn lookup(
        &mut self,
        rooted: &PlatformRootedDir,
        parent: &str,
        part: &str,
    ) -> Result<Option<(&str, EntryKind)>, CheckpointError> {
        if let Some(&idx) = self.exact.get(part) {
            let (name, kind) = &self.entries[idx];
            return Ok(Some((name.as_str(), *kind)));
        }
        let folded = self.folded.get_or_insert_with(|| {
            let mut map: HashMap<String, Vec<usize>> = HashMap::with_capacity(self.entries.len());
            for (idx, (name, _)) in self.entries.iter().enumerate() {
                map.entry(fold_for_ntfs(name)).or_default().push(idx);
            }
            map
        });
        let key = fold_for_ntfs(part);
        let Some(indices) = folded.get(&key) else {
            return Ok(None);
        };
        match indices.as_slice() {
            [] => Ok(None),
            [idx] => {
                let (name, kind) = &self.entries[*idx];
                Ok(Some((name.as_str(), *kind)))
            }
            many => disambiguate(rooted, parent, part, &self.entries, many),
        }
    }
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn entry_identity(
    rooted: &PlatformRootedDir,
    path: &str,
) -> Result<Option<(u64, u64)>, CheckpointError> {
    let meta = match rooted.metadata(path) {
        Ok(Some(meta)) => meta,
        Ok(None) => return Ok(None),
        Err(e) if e.code == "fs/type-mismatch" => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(meta
        .facts
        .and_then(|facts| Some((facts.device?, facts.inode?))))
}

fn disambiguate<'a>(
    rooted: &PlatformRootedDir,
    parent: &str,
    part: &str,
    entries: &'a [(String, EntryKind)],
    indices: &[usize],
) -> Result<Option<(&'a str, EntryKind)>, CheckpointError> {
    let requested = join_rel(parent, part);
    if let Some(target_id) = entry_identity(rooted, &requested)? {
        let mut matched = None;
        for &idx in indices {
            let (name, kind) = &entries[idx];
            if entry_identity(rooted, &join_rel(parent, name))? == Some(target_id) {
                if matched.is_some() {
                    return Ok(None);
                }
                matched = Some((name.as_str(), *kind));
            }
        }
        return Ok(matched);
    }
    // On platforms whose metadata omits StatFacts (Windows), fall back to a
    // unique ASCII case-insensitive match when coarse Unicode folding grouped
    // multiple distinct entries together (e.g. `k` and `\u{212A}`).
    let mut ascii_matches = indices
        .iter()
        .map(|&idx| &entries[idx])
        .filter(|(name, _)| name.eq_ignore_ascii_case(part));
    match (ascii_matches.next(), ascii_matches.next()) {
        (Some((name, kind)), None) => Ok(Some((name.as_str(), *kind))),
        _ => Ok(None),
    }
}

fn load_dir_listing(
    rooted: &PlatformRootedDir,
    parent: &str,
) -> Result<Option<DirListing>, CheckpointError> {
    let raw = if parent.is_empty() {
        let root_handle = rooted.walk_root()?;
        Some(rooted.walk_list(&root_handle, ".", ByteBudget::DIR_ENTRIES)?)
    } else {
        match rooted.read_dir_bounded(parent, ByteBudget::DIR_ENTRIES) {
            Ok(Some(list)) => Some(list),
            Ok(None) => None,
            Err(e) if e.code == "fs/type-mismatch" => None,
            Err(e) => return Err(e),
        }
    };
    Ok(raw.map(DirListing::from_raw))
}

fn resolve_on_disk_leaf(
    rooted: &PlatformRootedDir,
    rel: &str,
    cache: &mut HashMap<String, Option<DirListing>>,
) -> Result<Option<String>, CheckpointError> {
    let mut parent = String::new();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if !cache.contains_key(&parent) {
            let loaded = load_dir_listing(rooted, &parent)?;
            cache.insert(parent.clone(), loaded);
        }
        let Some(listing) = cache.get_mut(&parent).and_then(Option::as_mut) else {
            return Ok(None);
        };
        let Some((matched_name, raw_kind)) = listing.lookup(rooted, &parent, part)? else {
            return Ok(None);
        };
        let next = join_rel(&parent, matched_name);
        let kind = if raw_kind == EntryKind::Unknown {
            match rooted.metadata(&next) {
                Ok(Some(meta)) => meta.kind,
                Ok(None) => return Ok(None),
                Err(e) if e.code == "fs/type-mismatch" => return Ok(None),
                Err(e) => return Err(e),
            }
        } else {
            raw_kind
        };
        if parts.peek().is_some() {
            if kind != EntryKind::Dir {
                return Ok(None);
            }
            parent = next;
        } else {
            return Ok(matches!(kind, EntryKind::File | EntryKind::Symlink).then_some(next));
        }
    }
    Ok(None)
}

/// Phase 3 — durable evidence, minted bound to this run's own confirmation
/// receipt.
pub(crate) fn mint_intent(
    verified: &VerifiedFresh<'_>,
    authority: &crate::LiveTreeAuthority,
    plan: &super::RestorePlan,
    rescue: &RescueNote,
    announcement: &Announcement,
    assessment: &crate::announce::Assessment,
    ctx: &RestoreContext,
) -> Result<RestoreIntent, CheckpointError> {
    let root_id = authority.identity_summary();
    let intent = {
        {
            let token = verified.token;
            // WHERE THIS RESTORE CAME FROM. A first run records what it is for
            // and the rescue it just took. A run that SUPERSEDES an interrupted
            // record keeps that record's origin: its target, its ORIGINAL
            // rescue (the one `--abort` goes back to, however many passes
            // follow) and every rescue taken since, and adds the rescue this
            // pass just took.
            let (rescue_ref, rescue_head, lineage) = match &ctx.supersede {
                Some(prior) => {
                    let Some(mut lineage) = prior.lineage.clone() else {
                        return Err(refuse(
                            "restore/no-lineage",
                            "the interrupted record does not say what the restore was for, so it cannot be superseded",
                            JsonObject::new(),
                        ));
                    };
                    lineage.attempt += 1;
                    if rescue.rescue_ref != crate::NOTHING_TO_RESCUE {
                        lineage.later_rescues.push(rescue.clone());
                    }
                    (
                        prior.rescue_ref.clone(),
                        prior.rescue_head.clone(),
                        Some(lineage),
                    )
                }
                None => (
                    rescue.rescue_ref.clone(),
                    rescue.rescue_head.clone(),
                    ctx.target.clone().map(|target| Lineage {
                        target,
                        rescue_id: rescue.rescue_id.clone(),
                        later_rescues: Vec::new(),
                        attempt: 1,
                        durability_unconfirmed: false,
                        durability_dirs: None,
                    }),
                ),
            };
            RestoreIntent {
                phase: RestorePhase::Rescued,
                root: authority.root_real().to_string_lossy().to_string(),
                root_id: root_id.clone(),
                rescue_ref,
                rescue_head,
                announced: crate::describe::AnnouncedTotals {
                    count: announcement.count(),
                    total_bytes: announcement.total_bytes(),
                    overwrite_count: announcement.overwrite_count(),
                    overwrite_bytes: announcement.overwrite_bytes(),
                },
                confirmed_unusual: token.confirmed_unusual,
                unusual_reasons: assessment.reasons.iter().map(|(c, _)| c.clone()).collect(),
                planned_deletes: plan.delete_paths.clone(),
                planned_writes: plan.entries.iter().map(|e| e.path().to_string()).collect(),
                plan_digest: Some(token.plan_digest.clone()),
                started_at: now_iso(),
                finished_at: None,
                lineage,
            }
        }
    };
    Ok(intent)
}

impl crate::RescueIdentityBudget {
    /// Placeholders whose encoded lengths cover the longest possible values.
    /// The nullable fields reserve at least the width of `null`, and the
    /// reference stands for a real rescue (the largest lineage adds a note).
    pub(super) fn largest_note(self) -> RescueNote {
        let placeholder = |width: usize, minimum: usize| {
            let limit = checkpoint_fs::ByteBudget::RESTORE_INTENT.bytes as usize;
            "x".repeat(width.clamp(minimum, limit) - 2)
        };
        RescueNote {
            rescue_ref: placeholder(self.reference, 3),
            rescue_head: Some(placeholder(self.head, 4)),
            rescue_id: Some(placeholder(self.id, 4)),
        }
    }

    pub(super) fn check_note(self, note: &RescueNote) -> Result<(), CheckpointError> {
        let encoded_len = |value: Option<&str>| {
            let json = value.map_or(
                checkpoint_format::JsonValue::Null,
                checkpoint_format::JsonValue::from,
            );
            checkpoint_format::stringify_json(&json).map(|text| text.len())
        };
        for (field, value, limit) in [
            (
                "rescue_ref",
                Some(note.rescue_ref.as_str()),
                self.reference.max(3),
            ),
            ("rescue_head", note.rescue_head.as_deref(), self.head.max(4)),
            ("rescue_id", note.rescue_id.as_deref(), self.id.max(4)),
        ] {
            if encoded_len(value)? > limit {
                return Err(refuse(
                    "restore/rescue-identity-out-of-budget",
                    format!(
                        "the rescue sink returned {field} larger than its declared intent bound"
                    ),
                    JsonObject::from([("field", checkpoint_format::JsonValue::from(field))]),
                ));
            }
        }
        Ok(())
    }
}

/// Say, on a failure that came after the rescue was taken, where the rescue is.
/// The message gains one sentence and the detail gains `rescue_ref` and
/// `rescue_head`; nothing else about the error changes. A directory that held
/// nothing has no rescue, and says nothing.
pub(super) fn name_the_rescue(
    mut error: CheckpointError,
    witnessed: &super::admission::WitnessedRescue,
    superseding: bool,
) -> CheckpointError {
    if witnessed.ref_ == crate::NOTHING_TO_RESCUE || witnessed.ref_.is_empty() {
        return error;
    }
    let head = witnessed.head.as_deref().filter(|h| !h.is_empty());
    let saved = match head {
        Some(head) => format!("head \"{head}\" (checkpoint {})", witnessed.ref_),
        None => format!("checkpoint {}", witnessed.ref_),
    };
    let kept = if superseding {
        " It is kept, and listed in the interrupted-restore record, so `--abort` still goes back \
         to the tree before the first restore."
    } else {
        ""
    };
    // The error's own sentence may or may not end with a full stop.
    let said = error.message.trim_end();
    let stop = if said.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    error.message = format!(
        "{said}{stop} This attempt had already saved the tree as it was just before it began on {saved}.{kept}"
    );
    error.detail.set(
        "rescue_ref",
        checkpoint_format::JsonValue::from(witnessed.ref_.as_str()),
    );
    if let Some(head) = head {
        error
            .detail
            .set("rescue_head", checkpoint_format::JsonValue::from(head));
    }
    error
}

#[cfg(test)]
mod name_the_rescue_tests {
    use super::*;

    fn rescued() -> super::super::admission::WitnessedRescue {
        super::super::admission::WitnessedRescue {
            ref_: "pre-load-1022@abcd1234".to_string(),
            head: Some("pre-load-1022".to_string()),
            id: None,
            digests: crate::RescueDigests::empty(),
            extra_required_paths: Vec::new(),
        }
    }

    fn error(message: &str) -> CheckpointError {
        checkpoint_format::error::refusal("restore/test", message, JsonObject::new())
    }

    /// PR #4 review 2, item 4: a sentence that does not end in a full stop got
    /// "...carries on This attempt..." glued on.
    #[test]
    fn the_added_sentence_starts_a_new_sentence() {
        for message in ["it stops here", "it stops here.", "it stops here. "] {
            let said = name_the_rescue(error(message), &rescued(), false).message;
            assert!(
                said.starts_with("it stops here. This attempt had already saved the tree"),
                "{message:?} -> {said:?}"
            );
            assert!(!said.contains(".."), "{said:?}");
            assert!(
                said.contains("head \"pre-load-1022\" (checkpoint pre-load-1022@abcd1234)"),
                "{said:?}"
            );
        }
        let said = name_the_rescue(error("why?"), &rescued(), true).message;
        assert!(said.starts_with("why? This attempt"), "{said:?}");
        assert!(said.contains("`--abort` still goes back"), "{said:?}");
    }

    #[test]
    fn nothing_to_rescue_says_nothing() {
        let mut none = rescued();
        none.ref_ = crate::NOTHING_TO_RESCUE.to_string();
        assert_eq!(
            name_the_rescue(error("it stops here"), &none, false).message,
            "it stops here"
        );
    }
}
