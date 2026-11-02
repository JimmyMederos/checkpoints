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
