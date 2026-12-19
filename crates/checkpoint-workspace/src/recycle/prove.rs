//! Step 1: save the tree and prove the save, and the diff it is held to.

use super::*;

impl Run<'_> {
    /// Save the tree onto the old workspace's head and prove it, rounds
    /// repeated for a tree that changed in between. Only while nothing has
    /// been removed (phase intent).
    pub(super) fn prove_whole(&mut self) -> Result<(), CheckpointError> {
        let tree_path = self.tree_path.clone();
        for _ in 0..MAX_ROUNDS {
            let receipt = crate::reclaim::save_and_tag_once(
                self.registry,
                &self.ident,
                &self.old.workspace_id,
                &tree_path,
                &self.policy,
            )?;
            let mut done = HashSet::new();
            crate::reclaim::verify_objects(&self.store, &receipt.checkpoint_id, &mut done)?;
            let check = crate::reclaim::check_tree_keeping(
                &self.store,
                &tree_path,
                &self.head(),
                &self.policy,
            )?;
            match check.saved {
                crate::saved::Saved::Saved { checkpoint, .. }
                    if checkpoint == receipt.checkpoint_id =>
                {
                    let proof = self.proof_of(receipt.checkpoint_id, check.walked, check.held)?;
                    self.proof = Some(proof);
                    return Ok(());
                }
                crate::saved::Saved::CannotTell { reason } => {
                    return Err(fail(
                        "ws/cannot-tell",
                        format!("the rescue cannot be proven: {reason}; nothing was changed"),
                    ))
                }
                _ => {}
            }
        }
        Err(fail(
            "ws/tree-changing",
            format!(
                "{} kept changing while it was being saved ({MAX_ROUNDS} attempts); stop \
                 whatever is writing in it and retry. Nothing was changed",
                self.tree_path.display()
            ),
        ))
    }

    /// The proof of a tree from which files the rescue holds may already be
    /// gone (a resumed clearing). Anything added or changed since the last
    /// rescue checkpoint is saved first, as one more checkpoint of the
    /// rescue, recorded before anything else is removed.
    pub(super) fn prove_resumed(&mut self) -> Result<(), CheckpointError> {
        let tree_path = self.tree_path.clone();
        // A file the stopped run's last look moved aside and did not get to
        // unlink comes first: it is never saved into the rescue under its
        // private name (H136), and it goes only when it is, byte for byte,
        // a rescued file of its own directory that is missing from the tree.
        self.clear_left_asides()?;
        for _ in 0..MAX_ROUNDS {
            let check = crate::reclaim::check_tree_keeping(
                &self.store,
                &tree_path,
                &self.head(),
                &self.policy,
            )?;
            let tip = self
                .info()
                .rescue_tip()
                .map(str::to_string)
                .unwrap_or_default();
            let proven = match &check.saved {
                crate::saved::Saved::Saved { checkpoint, .. } => Some(checkpoint.clone()),
                crate::saved::Saved::Unsaved(unsaved)
                    if unsaved.added == 0 && unsaved.modified == 0 =>
                {
                    Some(unsaved.checkpoint.clone())
                }
                crate::saved::Saved::CannotTell { reason } => {
                    return Err(fail(
                        "ws/cannot-tell",
                        format!("the tree cannot be compared with its rescue: {reason}"),
                    ))
                }
                _ => None,
            };
            if let Some(found) = proven {
                if found != tip {
                    // The head moved past the recorded rescue (a run that
                    // saved and stopped before it recorded the save): the
                    // tree is proven against that checkpoint, which holds all
                    // of it now, so it becomes the rescue's latest part,
                    // recorded before anything more is removed.
                    let adopted = found.clone();
                    self.update_old(|r| {
                        if let Some(info) = r.recycle.as_mut() {
                            if !info.rescue_checkpoints.contains(&adopted) {
                                info.rescue_checkpoints.push(adopted.clone());
                                info.add_note(
                                    "a later save of the tree (its head had moved past the \
                                     recorded rescue) was added to the rescue",
                                );
                            }
                        }
                        Ok(())
                    })?;
                }
                let mut done = HashSet::new();
                for part in &self.info().rescue_checkpoints.clone() {
                    crate::reclaim::verify_objects(&self.store, part, &mut done)?;
                }
                self.proof = Some(self.proof_of(found, check.walked, check.held)?);
                return Ok(());
            }
            // Written to since the proof: one more rescue checkpoint.
            let receipt = crate::reclaim::save_and_tag_once(
                self.registry,
                &self.ident,
                &self.old.workspace_id,
                &tree_path,
                &self.policy,
            )?;
            let mut done = HashSet::new();
            crate::reclaim::verify_objects(&self.store, &receipt.checkpoint_id, &mut done)?;
            let new_tip = receipt.checkpoint_id.clone();
            self.update_old(|r| {
                if let Some(info) = r.recycle.as_mut() {
                    if info.rescue_tip() != Some(new_tip.as_str()) {
                        info.rescue_checkpoints.push(new_tip.clone());
                        info.add_note(
                            "files changed after the rescue was proven; `--continue` saved \
                             them as a later rescue checkpoint before going on",
                        );
                    }
                }
                Ok(())
            })?;
            self.notes.push(format!(
                "files had changed since the rescue was proven: saved first, as rescue \
                 checkpoint {}",
                short(&receipt.checkpoint_id)
            ));
        }
        Err(fail(
            "ws/tree-changing",
            format!(
                "{} kept changing ({MAX_ROUNDS} attempts); stop whatever is writing in it, then \
                 `--continue`",
                self.tree_path.display()
            ),
        ))
    }

    /// See [`Self::prove_resumed`]. Refuses, naming each, any private-name
    /// entry that is not shown to be such a copy.
    pub(super) fn clear_left_asides(&mut self) -> Result<(), CheckpointError> {
        let check = crate::reclaim::check_tree(
            &self.store,
            &self.tree_path,
            &self.head(),
            None,
            &self.policy,
        )?;
        let asides: Vec<String> = check
            .walked
            .entries
            .iter()
            .map(|e| e.path.clone())
            .filter(|p| p.split('/').any(crate::observe::is_aside_name))
            .collect();
        let in_ignored = &check.walked.aside_in_ignored;
        if asides.is_empty() && in_ignored.is_empty() {
            return Ok(());
        }
        // Every rescued file, by path, from every part of the rescue.
        let reader = StoreReader::new(&self.store);
        let mut rescued: HashMap<String, String> = HashMap::new();
        for part in &self.info().rescue_checkpoints {
            let manifest = crate::saved::load_manifest(&reader, part).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                )
            })?;
            for entry in manifest.entries() {
                if let ManifestEntry::File {
                    path,
                    hash: Some(hash),
                    ..
                } = entry
                {
                    rescued.insert(path.clone(), hash.clone());
                }
            }
        }
        let present: HashSet<&str> = check
            .walked
            .entries
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        let tree = self.open_tree()?;
        let budget = checkpoint_fs::ByteBudget {
            role: "recycle-aside",
            bytes: u64::MAX / 2,
        };
        let mut refused: Vec<String> = in_ignored
            .iter()
            .map(|p| format!("{p} (inside an ignored directory)"))
            .collect();
        for aside in &asides {
            let (dir, name) = aside.rsplit_once('/').unwrap_or(("", aside.as_str()));
            let copies = |want: &str| -> Option<String> {
                rescued
                    .iter()
                    .filter(|(path, hash)| {
                        hash.as_str() == want
                            && path.rsplit_once('/').map_or("", |(d, _)| d) == dir
                            && !present.contains(path.as_str())
                    })
                    .map(|(path, _)| path.clone())
                    .min()
            };
            let ours = crate::observe::is_aside_name(name)
                .then(|| tree.hash_file_streaming(aside, budget).ok().flatten())
                .flatten()
                .and_then(|(_, hex)| copies(&hex).map(|original| (hex, original)));
            let Some((hex, original)) = ours else {
                refused.push(aside.clone());
                continue;
            };
            // The rescue's copy must be in the store, whole (read back and
            // re-hashed), before this one goes (review round 2, finding 5).
            let held = checkpoint_format::ContentHash::new(hex.clone())
                .and_then(|h| reader.blobs.read_bytes(&h))
                .is_ok();
            if !held {
                refused.push(format!(
                    "{aside} (a copy of {original}, whose rescued bytes the store could not \
                     serve whole)"
                ));
                continue;
            }
            // Removed through the same last look: its content, re-read on
            // the handle the unlink acts on, must still be the rescued one.
            remove_guarded(&tree, aside, &|existing| {
                use std::io::Read as _;
                let checkpoint_fs::Existing::File(mut file) = existing else {
                    return Err(fail("ws/aside-entry", "it is no longer that file"));
                };
                let mut hasher = checkpoint_format::Sha256::new();
                let mut buf = vec![0u8; 1 << 16];
                loop {
                    let n = file
                        .read(&mut buf)
                        .map_err(|_| fail("ws/aside-entry", "it could not be read"))?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                let got: String = hasher
                    .finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                if got == hex {
                    Ok(())
                } else {
                    Err(fail("ws/aside-entry", "its content changed"))
                }
            })
            .map_err(|err| {
                fail(
                    "ws/aside-entry",
                    format!(
                        "{aside} (the copy an interrupted removal left of {original}) could not \
                         be removed: {}; it was kept",
                        err.message
                    ),
                )
            })?;
            self.notes.push(format!(
                "{aside}, the copy of {original} an interrupted removal left, was the rescued \
                 file byte for byte and was removed"
            ));
        }
        if !refused.is_empty() {
            return Err(fail(
                "ws/aside-entry",
                format!(
                    "{} in {} carr{} the private name a removal moves a file to before it \
                     unlinks it, and {} not, byte for byte, a rescued file missing from its \
                     directory, so the recycle neither saves nor removes {}: {}. Look at each: \
                     rename it back to the name it had, or move it out of the tree, then {}",
                    if refused.len() == 1 {
                        "An entry"
                    } else {
                        "Entries"
                    },
                    self.tree_path.display(),
                    if refused.len() == 1 { "ies" } else { "y" },
                    if refused.len() == 1 {
                        "it is"
                    } else {
                        "they are"
                    },
                    if refused.len() == 1 { "it" } else { "them" },
                    refused.join(", "),
                    self.command("--continue")
                ),
            ));
        }
        Ok(())
    }

    /// The proof of the tree `walked` against the rescue checkpoint `tip`,
    /// whose manifest is `held` when the check that proved it read it (a
    /// checkpoint never changes, so it is not read again).
    pub(super) fn proof_of(
        &self,
        tip: String,
        walked: Walked,
        held: Option<(String, TreeManifest)>,
    ) -> Result<Proof, CheckpointError> {
        let manifest = match held {
            Some((checkpoint, manifest)) if checkpoint == tip => manifest,
            _ => crate::saved::load_manifest(&StoreReader::new(&self.store), &tip).map_err(
                |why| {
                    fail(
                        "ws/rescue-unverified",
                        format!("the rescue's manifest could not be read: {why}"),
                    )
                },
            )?,
        };
        let stamps = walked
            .entries
            .iter()
            .filter_map(|e| e.stamp.map(|s| (e.path.clone(), s)))
            .collect();
        Ok(Proof {
            tip,
            walked,
            manifest,
            stamps,
        })
    }

    /// What the tree must become, from the proof and the new commit.
    pub(super) fn diff(&self) -> Result<Diff, CheckpointError> {
        let proof = self.proof.as_ref().expect("proven before the diff");
        let held: HashMap<&str, &ManifestEntry> = proof
            .manifest
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let present: HashSet<&str> = proof
            .walked
            .entries
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        let tree = self.open_tree()?;
        let (mut keep, mut write, mut anew) = (HashSet::new(), Vec::new(), Vec::new());
        for entry in self.checkout.entries() {
            let path = entry.path();
            // A file hard-linked elsewhere is rewritten, so the result is
            // git's checkout (a file of its own), not a link to another one
            // (review round 2, finding 7a); and so is one that a run which
            // stopped wrote anew for that, whatever came of the link since:
            // the record says what was written (W62).
            let held_same =
                present.contains(path) && held.get(path).is_some_and(|old| same_entry(old, entry));
            let single = || {
                let found = look(&tree, &self.tree_path, path);
                let anew = self.info().rewritten.iter().any(|anew| anew == path);
                !anew && matches!(found, Ok(Some(found)) if found.is_single())
            };
            if held_same && single() {
                keep.insert(path.to_string());
            } else {
                if held_same {
                    anew.push(path.to_string());
                }
                write.push(entry.clone());
            }
        }
        let remove = present
            .iter()
            .filter(|p| !keep.contains(**p))
            .map(|p| p.to_string())
            .collect();
        let mut keep_dirs = HashSet::new();
        for path in self
            .checkout
            .entries()
            .iter()
            .map(|e| e.path())
            .chain(self.git_tree.gitlinks.iter().map(String::as_str))
        {
            let mut at = path;
            while let Some((up, _)) = at.rsplit_once('/') {
                keep_dirs.insert(up.to_string());
                at = up;
            }
        }
        for gitlink in &self.git_tree.gitlinks {
            keep_dirs.insert(gitlink.clone());
        }
        let roots: Vec<String> = proof
            .walked
            .ignored_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if let Some(why) = layout_conflict(&roots, &self.git_tree)
            .or_else(|| ignored_in_commit(&self.policy.ignore, &self.git_tree))
        {
            return Err(fail("ws/recycle-path-conflict", why));
        }
        Ok(Diff {
            remove,
            write,
            anew,
            keep,
            keep_dirs,
        })
    }

    // ---- staging -----------------------------------------------------
}
