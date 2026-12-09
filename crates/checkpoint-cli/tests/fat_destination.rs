//! A restore from Linux onto a FAT filesystem (docs/HAZARDS.md W24).
//!
//! Linux mounts FAT, exFAT, SMB and NTFS, and those resolve names the way
//! Windows does: `.GIT` opens `.git`, the 8.3 alias `GIT~1` opens `.git`, a
//! trailing dot is stripped. The restore judged names by the platform
//! (`cfg!(windows)`), so on Linux a checkpoint holding `GIT~1/hooks/x` or
//! `.GIT/hooks/x` was written into the real `.git/hooks` of a FAT volume.
//! The destination's filesystem is now asked (`fstatfs` on the root handle).
//!
//! Real vfat image, loop-mounted inside a private mount namespace. Needs
//! passwordless sudo and mkfs.vfat; prints a loud `SKIPPED` line otherwise.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use ws_sandbox::{in_private_mounts, mounts_available, script_result, sh_quote, write, Sandbox};

fn tool_exists(name: &str) -> bool {
    std::process::Command::new("sh")
        .args([
            "-c",
            &format!("PATH=$PATH:/usr/sbin:/sbin command -v {name}"),
        ])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn id(flag: &str) -> String {
    let out = std::process::Command::new("id").arg(flag).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_restore_onto_fat_never_writes_into_git_through_an_alias() {
    let test = "a_restore_onto_fat_never_writes_into_git_through_an_alias";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        eprintln!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }
    let sb = Sandbox::new("fat-dest");
    let project = sb.project();
    // Saved on the case-sensitive filesystem the project lives on, where
    // each of these is ordinary data.
    write(
        &project,
        "GIT~1/hooks/post-checkout",
        "#!/bin/sh\necho alias\n",
    );
    write(&project, ".GIT/hooks/pre-commit", "#!/bin/sh\necho case\n");
    write(&project, "ok.txt", "fine\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let fat = sb.0.join("fat");
    std::fs::create_dir_all(&fat).unwrap();
    let img = sb.0.join("fat.img");
    let user = ws_sandbox::user_name();
    let restore = |args: &[&str]| sb.ckpt_as_user_sh(&[], args);
    let fat_s = fat.to_str().unwrap();
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 32M {img} && mkfs.vfat {img} >/dev/null && \
         mount -o loop,uid={uid},gid={gid} {img} {fat} || exit 99\n\
         sudo -n -u {user} sh -c 'mkdir -p {fat}/.git/hooks && echo real > {fat}/.git/hooks/sentinel' || exit 98\n\
         {whole}\n\
         {take}\n\
         {take_case}\n\
         echo HOOKS-BEGIN; ls -a {fat}/.git/hooks; echo HOOKS-END\n\
         echo RC=0\n",
        img = sh_quote(img.to_str().unwrap()),
        fat = sh_quote(fat_s),
        uid = id("-u"),
        gid = id("-g"),
        user = sh_quote(&user),
        whole = restore(&[
            "restore-files",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ]),
        take = restore(&[
            "take",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--yes",
            "--",
            "GIT~1/hooks/post-checkout",
        ]),
        take_case = restore(&[
            "take",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--yes",
            "--",
            ".GIT/hooks/pre-commit",
        ]),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 0, "{all}");
    let hooks: Vec<&str> = all
        .split("HOOKS-BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("HOOKS-END").next())
        .unwrap_or("")
        .split_whitespace()
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert_eq!(
        hooks,
        vec!["sentinel"],
        "something was written into the volume's .git/hooks:\n{all}"
    );
    // The whole restore refused before anything changed, naming why.
    let first = all.split("RC=").next().unwrap_or("");
    assert!(
        first.contains("files/short-name-alias") || first.contains("files/names-unwritable"),
        "{all}"
    );
}

/// W24 review: the casefold flag was read on the root only, so a `chattr +F`
/// directory below a case-sensitive ext4 root (a Steam / Proton / Wine
/// prefix) was judged by exact names: `steam/.GIT/hooks/pre-commit` was
/// written into `steam/.git/hooks`. The directories above such a path are now
/// asked. Real ext4 image with the casefold feature, private mount namespace.
#[test]
fn a_casefold_directory_below_a_posix_root_protects_its_git() {
    let test = "a_casefold_directory_below_a_posix_root_protects_its_git";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.ext4") || !tool_exists("chattr") {
        println!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        eprintln!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        return;
    }
    let sb = Sandbox::new("casefold-dest");
    let project = sb.project();
    write(
        &project,
        "steam/.GIT/hooks/pre-commit",
        "#!/bin/sh\necho case\n",
    );
    write(&project, "steam/ok.txt", "fine\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let ext = sb.0.join("ext");
    std::fs::create_dir_all(&ext).unwrap();
    let img = sb.0.join("ext.img");
    let user = ws_sandbox::user_name();
    let ext_s = ext.to_str().unwrap();
    let steam = ext.join("steam");
    let steam_s = steam.to_str().unwrap();
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 64M {img} && mkfs.ext4 -q -O casefold {img} && \
         mount -o loop {img} {ext} && rmdir {ext}/lost+found && chown {user} {ext} || exit 99\n\
         sudo -n -u {user} sh -c 'mkdir {steam} && chattr +F {steam} && \
         mkdir -p {steam}/.git/hooks && echo real > {steam}/.git/hooks/sentinel' || exit 98\n\
         {whole}\n\
         echo HOOKS-BEGIN; ls -a {steam}/.git/hooks; echo HOOKS-END\n\
         echo RC=0\n",
        img = sh_quote(img.to_str().unwrap()),
        ext = sh_quote(ext_s),
        steam = sh_quote(steam_s),
        user = sh_quote(&user),
        whole = sb.ckpt_as_user_sh(
            &[],
            &[
                "restore-files",
                "main",
                "--root",
                ext_s,
                "--accept-different-root",
                "--confirm-unusual",
                "--yes",
            ],
        ),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    if rc == 98 || rc == 99 {
        println!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}\n{all}");
        eprintln!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}");
        return;
    }
    assert_eq!(rc, 0, "{all}");
    let hooks: Vec<&str> = all
        .split("HOOKS-BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("HOOKS-END").next())
        .unwrap_or("")
        .split_whitespace()
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert_eq!(
        hooks,
        vec!["sentinel"],
        "something was written into the casefold directory's .git/hooks:\n{all}"
    );
    assert!(
        all.contains("protected boundary"),
        "reported as skipped:\n{all}"
    );
}

/// Issue #65 item 1 (docs/HAZARDS.md H179): on a real vfat loop mount,
/// restoring a tree with `Sub/f.txt`, renaming `Sub` to `SUB`, editing the
/// file, and restoring again used to refuse `restore/changed-after-rescue`
/// because `RescueDigests` folded case only under `cfg!(windows)`.
#[test]
fn a_restore_onto_fat_after_case_only_dir_rename_succeeds() {
    let test = "a_restore_onto_fat_after_case_only_dir_rename_succeeds";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        eprintln!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }
    let sb = Sandbox::new("fat-case-rename");
    let project = sb.project();
    write(&project, "Sub/f.txt", "saved\n");
    write(&project, "Sub/g.txt", "unchanged\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let fat = sb.0.join("fat");
    std::fs::create_dir_all(&fat).unwrap();
    let img = sb.0.join("fat.img");
    let user = ws_sandbox::user_name();
    let fat_s = fat.to_str().unwrap();
    let restore = sb.ckpt_as_user_sh(
        &[],
        &[
            "restore-files",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 32M {img} && mkfs.vfat {img} >/dev/null && \
         mount -o loop,uid={uid},gid={gid} {img} {fat} || exit 99\n\
         echo STEP1-BEGIN; {restore}; echo STEP1-END\n\
         sudo -n -u {user} sh -c 'mv {fat}/Sub {fat}/tmp-sub && mv {fat}/tmp-sub {fat}/SUB && printf \"edited\\n\" > {fat}/SUB/f.txt' || exit 98\n\
         echo STEP2-BEGIN; {restore}; echo STEP2-END\n\
         echo STEP3-BEGIN; {restore}; echo STEP3-END\n\
         echo CONTENT-F; cat {fat}/SUB/f.txt; echo CONTENT-END\n\
         echo CONTENT-G; cat {fat}/SUB/g.txt; echo CONTENT-G-END\n\
         echo RC=0\n",
        img = sh_quote(img.to_str().unwrap()),
        fat = sh_quote(fat_s),
        uid = id("-u"),
        gid = id("-g"),
        user = sh_quote(&user),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 0, "{all}");
    for step in ["STEP1", "STEP2", "STEP3"] {
        let block = all
            .split(&format!("{step}-BEGIN"))
            .nth(1)
            .and_then(|rest| rest.split(&format!("{step}-END")).next())
            .unwrap_or("");
        assert!(
            block.contains("RC=0") && !block.contains("restore/changed-after-rescue"),
            "{step} failed:\n{all}"
        );
    }
    let step3 = all
        .split("STEP3-BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("STEP3-END").next())
        .unwrap_or("");
    assert!(
        step3.contains("deleted 0 file(s), wrote 0 "),
        "restore did not converge on vfat:\n{all}"
    );
    let content_f = all
        .split("CONTENT-F\n")
        .nth(1)
        .and_then(|rest| rest.split("CONTENT-END").next())
        .unwrap_or("");
    assert_eq!(content_f, "saved\n", "{all}");
    let content_g = all
        .split("CONTENT-G\n")
        .nth(1)
        .and_then(|rest| rest.split("CONTENT-G-END").next())
        .unwrap_or("");
    assert_eq!(content_g, "unchanged\n", "{all}");
}

/// Issue #65 item 2 (docs/HAZARDS.md H179): restoring a Linux-made checkpoint
/// carrying `Build/x` and `.ckptignore` `build/` onto a case-insensitive vfat
/// volume holding an ignored `build/x` and `build/sibling.txt` rescues
/// `build/x`, replaces it cleanly, leaves `build/sibling.txt` untouched and
/// out of the rescue, and can restore the rescue head back over `build/x`.
#[test]
fn a_restore_onto_fat_rescues_folded_write_inside_ignored_dir() {
    let test = "a_restore_onto_fat_rescues_folded_write_inside_ignored_dir";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        eprintln!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }
    let sb = Sandbox::new("fat-folded-ignore");
    let project = sb.project();
    write(&project, ".ckptignore", "build/\n");
    write(&project, "Build/x", "from-checkpoint\n");
    write(&project, "keep.txt", "kept\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let fat = sb.0.join("fat");
    std::fs::create_dir_all(&fat).unwrap();
    let img = sb.0.join("fat.img");
    let user = ws_sandbox::user_name();
    let fat_s = fat.to_str().unwrap();
    let restore = sb.ckpt_as_user_sh(
        &[],
        &[
            "restore-files",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 32M {img} && mkfs.vfat {img} >/dev/null && \
         mount -o loop,uid={uid},gid={gid} {img} {fat} || exit 99\n\
         sudo -n -u {user} sh -c 'mkdir -p {fat}/build && printf \"local-precious\\n\" > {fat}/build/x && \
         printf \"ignored-sibling\\n\" > {fat}/build/sibling.txt && printf \"stray\\n\" > {fat}/stray.txt' || exit 98\n\
         echo RESTORE-BEGIN; {restore}; echo RESTORE-END\n\
         echo X-BEGIN; cat {fat}/build/x; echo X-END\n\
         echo SIBLING-BEGIN; cat {fat}/build/sibling.txt; echo SIBLING-END\n\
         echo STRAY-EXISTS; test -e {fat}/stray.txt && echo YES || echo NO\n\
         echo RC=0\n",
        img = sh_quote(img.to_str().unwrap()),
        fat = sh_quote(fat_s),
        uid = id("-u"),
        gid = id("-g"),
        user = sh_quote(&user),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 0, "{all}");
    let restore_block = all
        .split("RESTORE-BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("RESTORE-END").next())
        .unwrap_or("");
    assert!(
        restore_block.contains("RC=0") && !restore_block.contains("restore/changed-after-rescue"),
        "{all}"
    );
    let x = all
        .split("X-BEGIN\n")
        .nth(1)
        .and_then(|rest| rest.split("X-END").next())
        .unwrap_or("");
    assert_eq!(x, "from-checkpoint\n", "{all}");
    let sibling = all
        .split("SIBLING-BEGIN\n")
        .nth(1)
        .and_then(|rest| rest.split("SIBLING-END").next())
        .unwrap_or("");
    assert_eq!(sibling, "ignored-sibling\n", "{all}");
    assert!(all.contains("STRAY-EXISTS\nNO\n"), "{all}");

    // Confirm the rescue head captured `build/x` ("local-precious\n") and
    // NOT `build/sibling.txt`, while preserving `build/` in its ignore set.
    let heads = sb.ckpt(&["heads", "--all", "--json"]);
    assert_eq!(heads.code, 0, "{}", heads.stderr);
    let rescue_head = ws_sandbox::json(&heads)
        .as_object()
        .and_then(|o| o.get("heads"))
        .and_then(checkpoint_format::JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|h| h.as_object()?.get("name")?.as_str())
        .find(|name| name.starts_with("pre-restore-"))
        .expect("rescue head was created")
        .to_string();
    let paths = checkpoint_format::layout::layout(sb.store());
    let head_val =
        checkpoint_history::heads::HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
            .read(&rescue_head)
            .unwrap();
    let rec_id = checkpoint_format::RecordId::from_json_field(
        head_val.as_object().and_then(|o| o.get("checkpoint_id")),
    )
    .unwrap();
    let record = checkpoint_history::records::RecordStoreReader::new(&paths.records_dir)
        .read(&rec_id)
        .unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&paths);
    let payload = checkpoint_history::lanes::read_manifest(
        &blobs,
        &checkpoint_history::lanes::LaneRegistryReader::engine_lanes(),
        &record,
        checkpoint_history::lanes::FILES_LANE,
    )
    .unwrap();
    let manifest = checkpoint_reconcile::TreeManifest::from_payload(&payload).unwrap();
    let expected_hash = checkpoint_format::sha256_hex(b"local-precious\n");
    assert!(
        manifest.entries().iter().any(|entry| matches!(
            entry,
            checkpoint_reconcile::ManifestEntry::File { path, hash, .. }
                if path == "build/x" && hash.as_deref() == Some(expected_hash.as_str())
        )),
        "rescue must hold build/x with its pre-restore bytes: {:?}",
        manifest.entries()
    );
    assert!(
        !manifest.contains("build/sibling.txt"),
        "ignored sibling must stay out of rescue: {:?}",
        manifest.entries()
    );
    assert_eq!(manifest.ignore_patterns(), ["build/"]);

    // Restoring the rescue head back onto the same vfat image recovers
    // `build/x` ("local-precious\n") and `stray.txt`, while keeping
    // `build/sibling.txt` untouched, and `take` of `Build/x` overwrites it
    // cleanly too.
    let restore_rescue = sb.ckpt_as_user_sh(
        &[],
        &[
            "restore-files",
            &rescue_head,
            "--root",
            fat_s,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let take_x = sb.ckpt_as_user_sh(
        &[],
        &[
            "take",
            "main",
            "--root",
            fat_s,
            "--accept-different-root",
            "--yes",
            "--",
            "Build/x",
        ],
    );
    let roundtrip = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         mount -o loop,uid={uid},gid={gid} {img} {fat} || exit 99\n\
         echo ABORT-BEGIN; {restore_rescue}; echo ABORT-END\n\
         echo X1-BEGIN; cat {fat}/build/x; echo X1-END\n\
         echo SIB1-BEGIN; cat {fat}/build/sibling.txt; echo SIB1-END\n\
         echo STRAY1-BEGIN; cat {fat}/stray.txt; echo STRAY1-END\n\
         echo TAKE-BEGIN; {take_x}; echo TAKE-END\n\
         echo X2-BEGIN; cat {fat}/build/x; echo X2-END\n\
         echo SIB2-BEGIN; cat {fat}/build/sibling.txt; echo SIB2-END\n\
         echo RC=0\n",
        img = sh_quote(img.to_str().unwrap()),
        fat = sh_quote(fat_s),
        uid = id("-u"),
        gid = id("-g"),
    );
    let (rc, all2) = script_result(&in_private_mounts(&roundtrip));
    assert_eq!(rc, 0, "{all2}");
    for step in ["ABORT", "TAKE"] {
        let block = all2
            .split(&format!("{step}-BEGIN"))
            .nth(1)
            .and_then(|rest| rest.split(&format!("{step}-END")).next())
            .unwrap_or("");
        assert!(
            block.contains("RC=0") && !block.contains("restore/changed-after-rescue"),
            "{step} failed:\n{all2}"
        );
    }
    let slice = |start: &str, end: &str| {
        all2.split(start)
            .nth(1)
            .and_then(|rest| rest.split(end).next())
            .unwrap_or("")
    };
    assert_eq!(slice("X1-BEGIN\n", "X1-END"), "local-precious\n", "{all2}");
    assert_eq!(
        slice("SIB1-BEGIN\n", "SIB1-END"),
        "ignored-sibling\n",
        "{all2}"
    );
    assert_eq!(slice("STRAY1-BEGIN\n", "STRAY1-END"), "stray\n", "{all2}");
    assert_eq!(slice("X2-BEGIN\n", "X2-END"), "from-checkpoint\n", "{all2}");
    assert_eq!(
        slice("SIB2-BEGIN\n", "SIB2-END"),
        "ignored-sibling\n",
        "{all2}"
    );
}

/// The kernel resolves K to k, but the rescue's coarser lookup also buckets
/// the distinct Kelvin-sign entry under K. A replacement must refuse before
/// planned deletes, but a matching file can be verified in place.
#[test]
fn a_fat_rescue_fold_collision_only_blocks_replacement() {
    use std::os::unix::fs::PermissionsExt;

    let test = "a_fat_rescue_fold_collision_only_blocks_replacement";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }

    let sb = Sandbox::bare("fat-rescue-collision");
    let project = sb.project();
    write(&project, ".ckptignore", "k\n");
    write(&project, "K", "checkpoint");
    std::fs::set_permissions(project.join("K"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let saved = sb.ckpt(&["save", "--files", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let fat = sb.0.join("fat");
    std::fs::create_dir(&fat).unwrap();
    let image = sb.0.join("fat.img");
    let fat_path = fat.to_str().unwrap();
    let restore = sb.ckpt_as_user_sh(
        &[],
        &[
            "restore-files",
            "main",
            "--root",
            fat_path,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let take = sb.ckpt_as_user_sh(
        &[],
        &[
            "take",
            "main",
            "--root",
            fat_path,
            "--accept-different-root",
            "--yes",
            "--",
            "K",
        ],
    );
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 32M {image} && mkfs.vfat {image} >/dev/null && \
         mount -o loop,utf8,uid={uid},gid={gid},fmask=0133,dmask=0022 {image} {fat} || exit 99\n\
         printf 'k\\n' > {fat}/.ckptignore && printf local > {fat}/k && \
         printf sibling > {fat}/K && printf stray > {fat}/stray.txt || exit 98\n\
         test {fat}/K -ef {fat}/k && ! test {fat}/K -ef {fat}/K || exit 97\n\
         echo REPLACE-BEGIN; {restore}; echo REPLACE-END\n\
         test \"$(cat {fat}/stray.txt)\" = stray && test \"$(cat {fat}/K)\" = sibling && \
         test \"$(cat {fat}/k)\" = local || exit 96\n\
         test ! -e {intent} && printf checkpoint > {fat}/k || exit 95\n\
         echo VERIFY-BEGIN; {take}; echo VERIFY-END\n\
         test \"$(cat {fat}/stray.txt)\" = stray && test \"$(cat {fat}/K)\" = sibling && \
         test \"$(cat {fat}/k)\" = checkpoint && test {fat}/K -ef {fat}/k || exit 94\n",
        image = sh_quote(image.to_str().unwrap()),
        fat = sh_quote(fat_path),
        intent = sh_quote(
            sb.store()
                .join("restore/restore-intent.json")
                .to_str()
                .unwrap()
        ),
        uid = id("-u"),
        gid = id("-g"),
    );
    let out = in_private_mounts(&script);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let output = format!("{}{}", out.stdout, out.stderr);
    let replace = output
        .split("REPLACE-BEGIN")
        .nth(1)
        .unwrap()
        .split("REPLACE-END")
        .next()
        .unwrap();
    assert!(
        replace.contains("RC=1")
            && replace.contains("restore/changed-after-rescue")
            && replace.contains("Nothing was changed"),
        "{output}"
    );
    let verify = output
        .split("VERIFY-BEGIN")
        .nth(1)
        .unwrap()
        .split("VERIFY-END")
        .next()
        .unwrap();
    assert!(
        verify.contains("RC=0")
            && verify.contains("took 0 file(s)")
            && verify.contains("1 already matched")
            && verify.contains("deleted 0 file(s)"),
        "{output}"
    );
}
