//! Real bind links (`CreateBindLink`, bindfltapi.dll, Windows 11 24H2 and
//! Windows Server 2025) for the Windows tests, made through PowerShell so the
//! tests need no `unsafe`. Creating one needs an elevated token; the CI
//! runner has one. A [`BindLink`] removes itself on drop, BEFORE anything
//! removes the tree: deleting through a bind link deletes the backing
//! directory's files (the hazard the tests are about).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPT: &str = r#"
param([string]$Op, [string]$Virtual, [string]$Backing, [int]$Flags)
$sig = @'
[DllImport("bindfltapi.dll", CharSet = CharSet.Unicode)]
public static extern int CreateBindLink(string virtualPath, string backingPath, int flags, uint exceptionCount, IntPtr exceptionPaths);
[DllImport("bindfltapi.dll", CharSet = CharSet.Unicode)]
public static extern int RemoveBindLink(string virtualPath);
'@
try {
    $t = Add-Type -MemberDefinition $sig -Name BindLinkApi -Namespace CkptTests -PassThru
    if ($Op -eq 'create') { $hr = $t::CreateBindLink($Virtual, $Backing, $Flags, 0, [IntPtr]::Zero) }
    else { $hr = $t::RemoveBindLink($Virtual) }
    'hr={0:x8}' -f $hr
} catch [System.DllNotFoundException] { 'nodll' } catch [System.EntryPointNotFoundException] { 'nodll' }
"#;

/// A live bind link: `virtual_path` shows `backing`.
pub struct BindLink {
    pub virtual_path: PathBuf,
}

/// Why no bind link could be made on this machine.
pub enum Unavailable {
    /// The token is not elevated (`E_ACCESSDENIED`).
    NotElevated,
    /// No bindfltapi.dll: Windows older than 11 24H2 / Server 2025.
    NoApi,
}

impl Unavailable {
    pub fn describe(&self) -> &'static str {
        match self {
            Unavailable::NotElevated => "creating a bind link needs an elevated token",
            Unavailable::NoApi => {
                "this Windows has no bindfltapi.dll (bind links need Windows 11 24H2 or Server 2025)"
            }
        }
    }
}

fn run(op: &str, virtual_path: &Path, backing: &Path, flags: u32) -> String {
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let script =
        std::env::temp_dir().join(format!("ckpt-bindlink-{}-{call}.ps1", std::process::id()));
    std::fs::write(&script, SCRIPT).unwrap();
    let _script_guard = checkpoint_testdir::TestDir::adopt(&script);
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg(op)
        .arg(virtual_path)
        .arg(backing)
        .arg(flags.to_string())
        .output()
        .expect("run powershell");
    let _ = std::fs::remove_file(&script);
    String::from_utf8_lossy(&out.stdout).trim().to_string() + &String::from_utf8_lossy(&out.stderr)
}

/// Make `virtual_path` (which must exist, as a directory or file like
/// `backing`) show `backing`. `merged` asks for `CREATE_BIND_LINK_FLAG_MERGED`.
pub fn bind(virtual_path: &Path, backing: &Path, merged: bool) -> Result<BindLink, Unavailable> {
    let answer = run("create", virtual_path, backing, if merged { 2 } else { 0 });
    if answer.starts_with("nodll") {
        return Err(Unavailable::NoApi);
    }
    if answer.starts_with("hr=80070005") {
        return Err(Unavailable::NotElevated);
    }
    assert!(
        answer.starts_with("hr=00000000"),
        "CreateBindLink({virtual_path:?}, {backing:?}) failed: {answer}"
    );
    Ok(BindLink {
        virtual_path: virtual_path.to_path_buf(),
    })
}

/// [`bind`], or report LOUDLY why not (a `SKIP-LOUD` line the CI log check
/// refuses, so the elevated runner cannot skip it silently).
pub fn bind_or_skip(virtual_path: &Path, backing: &Path, merged: bool) -> Option<BindLink> {
    match bind(virtual_path, backing, merged) {
        Ok(link) => Some(link),
        Err(why) => {
            eprintln!(
                "SKIP-LOUD: {}; the bind-link leg was not executed",
                why.describe()
            );
            None
        }
    }
}

impl Drop for BindLink {
    fn drop(&mut self) {
        let answer = run("remove", &self.virtual_path, Path::new("none"), 0);
        if !answer.starts_with("hr=00000000") {
            eprintln!("RemoveBindLink({:?}): {answer}", self.virtual_path);
        }
    }
}
