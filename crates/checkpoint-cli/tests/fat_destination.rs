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
/// written into `steam/.git/hooks`. A restore that changes paths in such a
/// directory is now refused before anything is written (#136), and nothing
/// reaches `.git/hooks`. Real ext4 image with the casefold feature, private
/// mount namespace.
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
        all.contains("restore/per-dir-casefold-unsupported"),
        "refused before anything was written:\n{all}"
    );
    assert!(all.contains("Nothing was changed"), "{all}");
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

/// A file put at an ignored folded target (`build/x` for the checkpoint's
/// `Build/x`) while the rescue runs is in no rescue. The bindings are asked
/// again before the intent: the run refuses there, before anything is
/// deleted (`stray.txt` stays) and with no interrupted restore on record.
#[test]
fn a_fat_restore_refuses_a_folded_target_that_appears_during_the_rescue() {
    let test = "a_fat_restore_refuses_a_folded_target_that_appears_during_the_rescue";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }
    let sb = Sandbox::new("fat-late-binding");
    let project = sb.project();
    write(&project, ".ckptignore", "build/\n");
    write(&project, "Build/x", "from-checkpoint\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    let fat = sb.0.join("fat");
    std::fs::create_dir_all(&fat).unwrap();
    let fat_s = fat.to_str().unwrap();
    let (signal, release) = (sb.0.join("signal"), sb.0.join("release"));
    let restore = sb.ckpt_as_user_sh(
        &[
            ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
            ("CHECKPOINT_PAUSE_AT", "restore:rescued-before-intent"),
            ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
            ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
        ],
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
    let fat_q = sh_quote(fat_s);
    let script = format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 32M {img} && mkfs.vfat {img} >/dev/null && \
         mount -o loop,uid={uid},gid={gid} {img} {fat_q} || exit 99\n\
         mkdir {fat_q}/build && printf stray > {fat_q}/stray.txt || exit 98\n\
         echo RESTORE-BEGIN; ( {restore} ) > {out} 2>&1 &\n\
         pid=$!; i=0; while [ ! -f {signal} ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n\
         test -f {signal} || echo NO-PAUSE\n\
         printf late-precious > {fat_q}/build/x\n\
         touch {release}; wait $pid; cat {out}; echo RESTORE-END\n\
         echo X-BEGIN; cat {fat_q}/build/x; echo X-END\n\
         test -e {fat_q}/stray.txt && echo STRAY-KEPT\n\
         echo RC=0\n",
        img = sh_quote(sb.0.join("fat.img").to_str().unwrap()),
        uid = id("-u"),
        gid = id("-g"),
        out = sh_quote(sb.0.join("out").to_str().unwrap()),
        signal = sh_quote(signal.to_str().unwrap()),
        release = sh_quote(release.to_str().unwrap()),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    if rc == 99 {
        println!("SKIPPED (vfat could not be mounted here): {test}\n{all}");
        return;
    }
    assert_eq!(rc, 0, "{all}");
    assert!(!all.contains("NO-PAUSE"), "{all}");
    let restore = between(&all, "RESTORE-BEGIN", "RESTORE-END");
    assert!(
        restore.contains("RC=1")
            && restore.contains("restore/changed-after-rescue")
            && restore.contains("Nothing was changed"),
        "{all}"
    );
    assert_eq!(
        between(&all, "X-BEGIN\n", "X-END"),
        "late-precious",
        "{all}"
    );
    assert!(all.contains("STRAY-KEPT"), "the delete pass ran: {all}");
    let save = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(
        save.code, 0,
        "no interrupted restore is on record: {}",
        save.stderr
    );
}

/// The shell lines that make a casefold ext4 image, mount it at `ext` and
/// hand it to the test user (inside [`in_private_mounts`]).
fn casefold_ext4_setup(sb: &Sandbox, ext: &std::path::Path) -> String {
    format!(
        "PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 64M {img} && mkfs.ext4 -q -O casefold {img} && \
         mount -o loop {img} {ext} && rmdir {ext}/lost+found && chown {user} {ext} || exit 99\n",
        img = sh_quote(sb.0.join("ext.img").to_str().unwrap()),
        ext = sh_quote(ext.to_str().unwrap()),
        user = sh_quote(&ws_sandbox::user_name()),
    )
}

fn between<'a>(all: &'a str, begin: &str, end: &str) -> &'a str {
    all.split(begin)
        .nth(1)
        .and_then(|rest| rest.split(end).next())
        .unwrap_or("")
}

/// W24 round 10 (P2-b): an interrupted restore whose `--continue` and
/// `--abort` are refused for the case rule (a directory switched to `+F`
/// after the stop) names the way out by hand, in the text and as
/// `details.recover`, for the run, its `--json` form and its `--dry-run`
/// preview. Each used to refuse with no way out but editing the store.
#[test]
fn a_case_rule_refusal_of_continue_and_abort_names_the_way_out_by_hand() {
    let test = "a_case_rule_refusal_of_continue_and_abort_names_the_way_out_by_hand";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.ext4") || !tool_exists("chattr") {
        println!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        eprintln!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        return;
    }
    let sb = Sandbox::new("casefold-by-hand");
    let project = sb.project();
    write(&project, "box/a.txt", "v1\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    let ext = sb.0.join("ext");
    std::fs::create_dir_all(&ext).unwrap();
    let ext_s = ext.to_str().unwrap();
    let user = ws_sandbox::user_name();
    let run = |env: &[(&str, &str)], args: &[&str]| sb.ckpt_as_user_sh(env, args);
    let script = format!(
        "{setup}\
         sudo -n -u {user} sh -c 'mkdir {ext}/box && echo edited > {ext}/box/a.txt' || exit 98\n\
         echo CRASH-BEGIN; {crash}; echo CRASH-END\n\
         sudo -n -u {user} sh -c 'mv {ext}/box {ext}/old && mkdir {ext}/box && chattr +F {ext}/box && \
         mv {ext}/old/a.txt {ext}/box/ && rmdir {ext}/old && echo stray > {ext}/box/b.txt' || exit 98\n\
         echo CONTINUE-BEGIN; {cont}; echo CONTINUE-END\n\
         echo PREVIEW-BEGIN; {preview}; echo PREVIEW-END\n\
         echo ABORT-BEGIN; {abort}; echo ABORT-END\n\
         echo RC=0\n",
        setup = casefold_ext4_setup(&sb, &ext),
        user = sh_quote(&user),
        ext = sh_quote(ext_s),
        crash = run(
            &[
                ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
                ("CHECKPOINT_CRASH_AT", "restore:writes-done-husks-pending"),
            ],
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
        cont = run(
            &[],
            &[
                "restore-files",
                "--continue",
                "--accept-different-root",
                "--yes",
            ],
        ),
        preview = run(
            &[],
            &[
                "restore-files",
                "--continue",
                "--accept-different-root",
                "--dry-run",
            ],
        ),
        abort = run(&[], &["restore-files", "--abort", "--yes", "--json"]),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    if rc == 98 || rc == 99 {
        println!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}\n{all}");
        eprintln!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}");
        return;
    }
    assert_eq!(rc, 0, "{all}");
    assert!(
        between(&all, "CRASH-BEGIN", "CRASH-END").contains("CRASH-POINT"),
        "{all}"
    );
    for (label, begin, end) in [
        ("continue", "CONTINUE-BEGIN", "CONTINUE-END"),
        ("preview", "PREVIEW-BEGIN", "PREVIEW-END"),
        ("abort --json", "ABORT-BEGIN", "ABORT-END"),
    ] {
        let block = between(&all, begin, end);
        assert!(
            block.contains("restore/per-dir-casefold-unsupported"),
            "{label}: {all}"
        );
        assert!(!block.contains("RC=0"), "{label}: {all}");
        assert!(block.contains("By hand"), "{label}: {all}");
    }
    assert!(
        between(&all, "ABORT-BEGIN", "ABORT-END").contains("\"recover\""),
        "{all}"
    );
}

/// W24 round 10 (P2-e): an emptied directory the husk pass keeps because
/// the directory above it started folding during the restore is reported,
/// on the result screen and in `--json` (moved from `emptied` to `kept`,
/// with its reason), instead of a silent exit 0 that still listed it as
/// removed.
#[test]
fn a_kept_husk_is_reported_in_text_and_json() {
    let test = "a_kept_husk_is_reported_in_text_and_json";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.ext4") || !tool_exists("chattr") {
        println!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        eprintln!("SKIPPED (needs mkfs.ext4 and chattr): {test}");
        return;
    }
    let sb = Sandbox::new("casefold-kept-husk");
    let project = sb.project();
    write(&project, "top.txt", "v1\n");
    let saved = sb.ckpt(&["save", "--root", project.to_str().unwrap()]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    let ext = sb.0.join("ext");
    std::fs::create_dir_all(&ext).unwrap();
    let user = ws_sandbox::user_name();
    let mut script = casefold_ext4_setup(&sb, &ext);
    for (tag, json) in [("text", false), ("json", true)] {
        let root = ext.join(tag);
        let root_s = root.to_str().unwrap();
        let signal = sb.0.join(format!("signal-{tag}"));
        let release = sb.0.join(format!("release-{tag}"));
        let mut args = vec![
            "restore-files",
            "main",
            "--root",
            root_s,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ];
        if json {
            args.push("--json");
        }
        let restore = sb.ckpt_as_user_sh(
            &[
                ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
                ("CHECKPOINT_PAUSE_AT", "materialize:before-file-publish"),
                ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
                ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
            ],
            &args,
        );
        script.push_str(&format!(
            "sudo -n -u {user} sh -c 'mkdir -p {root}/box/Sub && echo edited > {root}/top.txt && \
             echo x > {root}/box/Sub/stray.txt' || exit 98\n\
             ( {restore} ) > {out} 2>&1 &\n\
             pid=$!; i=0; while [ ! -f {signal} ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n\
             sudo -n -u {user} sh -c 'rmdir {root}/box/Sub && chattr +F {root}/box && mkdir {root}/box/Sub' || exit 98\n\
             touch {release}; wait $pid\n\
             echo {tag}-BEGIN; cat {out}; echo {tag}-END\n\
             echo {tag}-SUB; test -d {root}/box/Sub && echo KEPT || echo REMOVED\n",
            user = sh_quote(&user),
            root = sh_quote(root_s),
            out = sh_quote(sb.0.join(format!("out-{tag}")).to_str().unwrap()),
            signal = sh_quote(signal.to_str().unwrap()),
            release = sh_quote(release.to_str().unwrap()),
        ));
    }
    script.push_str("echo RC=0\n");
    let (rc, all) = script_result(&in_private_mounts(&script));
    if rc == 98 || rc == 99 {
        println!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}\n{all}");
        eprintln!("SKIPPED (casefold ext4 could not be made here, rc {rc}): {test}");
        return;
    }
    assert_eq!(rc, 0, "{all}");
    assert!(all.contains("text-SUB\nKEPT"), "{all}");
    assert!(all.contains("json-SUB\nKEPT"), "{all}");
    let text = between(&all, "text-BEGIN", "text-END");
    assert!(text.contains("RC=0"), "{all}");
    assert!(text.contains("kept box/Sub/ — not removed"), "{all}");
    let json_out = between(&all, "json-BEGIN", "json-END");
    assert!(json_out.contains("RC=0"), "{all}");
    let document = match (json_out.find('{'), json_out.rfind('}')) {
        (Some(start), Some(end)) => &json_out[start..=end],
        _ => panic!("no JSON document: {all}"),
    };
    let value = checkpoint_format::parse_json(document).unwrap_or_else(|e| panic!("{e}: {all}"));
    let directories = value
        .as_object()
        .and_then(|o| o.get("announcement"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get("directories"))
        .and_then(|d| d.as_object())
        .unwrap_or_else(|| panic!("no announcement.directories: {all}"));
    let emptied = directories
        .get("emptied")
        .and_then(|e| e.as_array())
        .unwrap();
    assert!(
        !emptied.iter().any(|p| p.as_str() == Some("box/Sub")),
        "{all}"
    );
    let kept = directories.get("kept").and_then(|k| k.as_array()).unwrap();
    assert!(
        kept.iter().any(|row| {
            let row = row.as_object().unwrap();
            row.get("path").and_then(|p| p.as_str()) == Some("box/Sub")
                && row.get("reason").and_then(|r| r.as_str())
                    == Some("restore/per-dir-casefold-unsupported")
        }),
        "{all}"
    );
}

/// Off APFS, the check after `--continue` accepted any entry whose name
/// folded like a written one as "the same file under another case". On vfat
/// the Kelvin sign `\u{212A}` folds like `K` under `fold_for_ntfs`, yet it is
/// its own file: one put back after the delete pass removed it was taken for
/// the written `K`, and the restore released its record with a planned
/// delete still on disk. The alias now has to open the written entry. The
/// control pass (nothing put back) still verifies, including `DIR`, the file
/// the checkpoint's `dir/` replaces, which vfat opens as that directory.
#[test]
fn a_fat_continue_refuses_a_folded_sibling_put_back_before_verify() {
    let test = "a_fat_continue_refuses_a_folded_sibling_put_back_before_verify";
    if !mounts_available(test) {
        return;
    }
    if !tool_exists("mkfs.vfat") {
        println!("SKIPPED (needs mkfs.vfat): {test}");
        return;
    }
    const KELVIN: &str = "\u{212A}";
    let mut script = String::from("PATH=$PATH:/usr/sbin:/sbin\n");
    let mut sandboxes = Vec::new();
    for tag in ["control", "put-back"] {
        let sb = Sandbox::bare(&format!("fat-verify-fold-{tag}"));
        let project = sb.project();
        write(&project, "K", "checkpoint");
        write(&project, "dir/x", "inside");
        let saved = sb.ckpt(&["save", "--files", "--root", project.to_str().unwrap()]);
        assert_eq!(saved.code, 0, "{}", saved.stderr);
        let fat = sb.0.join("fat");
        std::fs::create_dir(&fat).unwrap();
        let fat_s = fat.to_str().unwrap().to_string();
        let signal = sb.0.join("signal");
        let release = sb.0.join("release");
        let interrupted = sb.ckpt_as_user_sh(
            &[
                ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
                ("CHECKPOINT_CRASH_AT", "restore:rescued-nothing-deleted"),
            ],
            &[
                "restore-files",
                "main",
                "--root",
                &fat_s,
                "--accept-different-root",
                "--confirm-unusual",
                "--yes",
            ],
        );
        let put_back = tag == "put-back";
        let mut env = vec![
            ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
            ("CHECKPOINT_PAUSE_AT", "restore:written-before-verify"),
            ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
            ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
        ];
        if !put_back {
            env.clear();
        }
        let resume = sb.ckpt_as_user_sh(
            &env,
            &[
                "restore-files",
                "--continue",
                "--accept-different-root",
                "--confirm-unusual",
                "--yes",
            ],
        );
        let fat_q = sh_quote(&fat_s);
        let kelvin = sh_quote(&format!("{fat_s}/{KELVIN}"));
        script.push_str(&format!(
            "truncate -s 32M {image} && mkfs.vfat {image} >/dev/null && \
             mount -o loop,utf8,uid={uid},gid={gid},fmask=0133,dmask=0022 {image} {fat_q} || exit 99\n\
             printf local > {fat_q}/k && printf sibling > {kelvin} && printf file > {fat_q}/DIR || exit 98\n\
             test {fat_q}/K -ef {fat_q}/k && ! test {fat_q}/k -ef {kelvin} || exit 97\n\
             echo {tag}-FIRST; {interrupted}\n\
             test -e {kelvin} || exit 96\n",
            image = sh_quote(sb.0.join("fat.img").to_str().unwrap()),
            uid = id("-u"),
            gid = id("-g"),
        ));
        if put_back {
            script.push_str(&format!(
                "echo {tag}-BEGIN; ( {resume} ) > {out} 2>&1 &\n\
                 pid=$!; i=0; while [ ! -f {signal} ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n\
                 test -f {signal} || echo NO-PAUSE\n\
                 test ! -e {kelvin} && printf back > {kelvin} || echo NOT-DELETED\n\
                 touch {release}; wait $pid; cat {out}; echo {tag}-END\n",
                out = sh_quote(sb.0.join("out").to_str().unwrap()),
                signal = sh_quote(signal.to_str().unwrap()),
                release = sh_quote(release.to_str().unwrap()),
            ));
        } else {
            script.push_str(&format!("echo {tag}-BEGIN; {resume}; echo {tag}-END\n"));
        }
        script.push_str(&format!(
            "echo {tag}-TREE; ls -A {fat_q}; echo {tag}-TREE-END; umount {fat_q}\n"
        ));
        sandboxes.push(sb);
    }
    script.push_str("echo RC=0\n");
    let (rc, all) = script_result(&in_private_mounts(&script));
    if rc == 99 {
        println!("SKIPPED (vfat could not be mounted here): {test}\n{all}");
        return;
    }
    assert_eq!(rc, 0, "{all}");
    assert!(
        !all.contains("NO-PAUSE") && !all.contains("NOT-DELETED"),
        "{all}"
    );

    let control = between(&all, "control-BEGIN", "control-END");
    assert!(control.contains("RC=0"), "{all}");
    let tree = between(&all, "control-TREE", "control-TREE-END");
    assert!(!tree.contains(KELVIN) && tree.contains("dir"), "{all}");

    let put_back = between(&all, "put-back-BEGIN", "put-back-END");
    assert!(
        put_back.contains("RC=1") && put_back.contains("restore/outcome-unverified"),
        "{all}"
    );
    assert!(put_back.contains(KELVIN), "{all}");
    drop(sandboxes);
}
