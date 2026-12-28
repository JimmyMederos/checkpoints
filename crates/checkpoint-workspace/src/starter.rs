//! Suggestions for a project without a .ckptignore. A toolchain marker
//! alone cannot prove that a directory contains only build output. Never
//! install these suggestions as a policy or turn off output detection.

use std::path::Path;

/// How a marker is recognised among the names at the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    /// Exactly this name.
    Name(&'static str),
    /// Any name ending in this extension (`.csproj`), compared without ASCII
    /// case: Visual Studio and the `dotnet` CLI do not agree on the case of
    /// a project file's extension.
    Extension(&'static str),
}

/// Every suggestion is anchored. An unanchored build/ could exclude a
/// Java package named build anywhere below the source root (H123).
const MARKERS: &[(Marker, &str, &[&str])] = &[
    (Marker::Name("Cargo.toml"), "Cargo.toml", &["/target/"]),
    (
        Marker::Name("package.json"),
        "package.json",
        &["/node_modules/"],
    ),
    (
        Marker::Name("pyproject.toml"),
        "pyproject.toml",
        &["/.venv/", "/__pycache__/"],
    ),
    (
        Marker::Name("requirements.txt"),
        "requirements.txt",
        &["/.venv/", "/__pycache__/"],
    ),
    (
        Marker::Name("setup.py"),
        "setup.py",
        &["/.venv/", "/__pycache__/"],
    ),
    (
        Marker::Name("build.gradle"),
        "build.gradle",
        &["/build/", "/.gradle/"],
    ),
    (
        Marker::Name("build.gradle.kts"),
        "build.gradle.kts",
        &["/build/", "/.gradle/"],
    ),
    (Marker::Name("pom.xml"), "pom.xml", &["/target/"]),
    (Marker::Extension(".sln"), "*.sln", &["/bin/", "/obj/"]),
    (
        Marker::Extension(".csproj"),
        "*.csproj",
        &["/bin/", "/obj/"],
    ),
    (
        Marker::Extension(".fsproj"),
        "*.fsproj",
        &["/bin/", "/obj/"],
    ),
    (
        Marker::Extension(".vbproj"),
        "*.vbproj",
        &["/bin/", "/obj/"],
    ),
    (
        Marker::Name("CMakeLists.txt"),
        "CMakeLists.txt",
        &["/build/", "/out/"],
    ),
];

impl Marker {
    fn matches(self, name: &str) -> bool {
        match self {
            Marker::Name(want) => name == want,
            Marker::Extension(ext) => {
                name.len() > ext.len()
                    && name
                        .get(name.len() - ext.len()..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            }
        }
    }
}

/// A marker found at the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    /// The marker as shown: a file name, or `*.csproj` for an extension.
    pub marker: &'static str,
    pub patterns: &'static [&'static str],
}

/// Which markers are present among `names`, the entries at the root. Pure:
/// the caller lists the root.
pub fn detect(names: &[String]) -> Vec<Detected> {
    MARKERS
        .iter()
        .filter(|(marker, _, _)| names.iter().any(|name| marker.matches(name)))
        .map(|(_, shown, patterns)| Detected {
            marker: shown,
            patterns,
        })
        .collect()
}

/// The names of the entries at `root` (an unreadable root lists nothing).
pub fn root_names(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The distinct patterns, in first-seen order.
pub fn patterns_of(detected: &[Detected]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for found in detected {
        for pattern in found.patterns {
            if !out.contains(pattern) {
                out.push(pattern);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn markers_map_to_their_regenerable_outputs() {
        let found = detect(&present(&["Cargo.toml", "package.json", "README.md"]));
        assert_eq!(patterns_of(&found), ["/target/", "/node_modules/"]);
        let found = detect(&present(&["pyproject.toml", "requirements.txt"]));
        assert_eq!(patterns_of(&found), ["/.venv/", "/__pycache__/"]);
        let found = detect(&present(&["build.gradle.kts"]));
        assert_eq!(patterns_of(&found), ["/build/", "/.gradle/"]);
        assert_eq!(
            patterns_of(&detect(&present(&["pom.xml", "Cargo.toml"]))),
            ["/target/"]
        );
    }

    #[test]
    fn dotnet_projects_are_found_by_extension_in_any_case() {
        for name in [
            "App.sln",
            "App.csproj",
            "Lib.fsproj",
            "Old.vbproj",
            "Shout.CSPROJ",
        ] {
            let found = detect(&present(&[name]));
            assert_eq!(patterns_of(&found), ["/bin/", "/obj/"], "{name}");
        }
        // A solution and its project are one entry each, one pattern each.
        let found = detect(&present(&["App.sln", "App.csproj"]));
        assert_eq!(
            found.iter().map(|d| d.marker).collect::<Vec<_>>(),
            ["*.sln", "*.csproj"]
        );
        assert_eq!(patterns_of(&found), ["/bin/", "/obj/"]);
        // The extension alone, or inside a name, is not a project file.
        for name in [".csproj", "App.csproj.user", "notes-on.sln.md", "csproj"] {
            assert!(detect(&present(&[name])).is_empty(), "{name}");
        }
    }

    #[test]
    fn cmake_output_is_anchored_so_a_source_package_named_build_is_kept() {
        let found = detect(&present(&["CMakeLists.txt"]));
        assert_eq!(patterns_of(&found), ["/build/", "/out/"]);
        let ignore = checkpoint_capture::IgnoreSet::explicit(
            None,
            patterns_of(&found).iter().map(|p| p.to_string()).collect(),
        );
        let ignored = |path: &str| checkpoint_capture::ignore::is_ignored(path, &ignore);
        assert!(ignored("build/CMakeCache.txt"));
        assert!(ignored("out/build/x64-Debug/app.exe"));
        assert!(!ignored("src/build/NewWork.cpp"));
        assert!(!ignored("tools/out/report.txt"));
        // Visual Studio's own settings are not output.
        assert!(!ignored(".vs/App/v17/.suo"));
    }

    #[test]
    fn go_and_unknown_projects_detect_nothing() {
        assert!(detect(&present(&["go.mod", "main.go"])).is_empty());
        assert!(detect(&present(&[])).is_empty());
    }

    #[test]
    fn all_suggestions_are_anchored_to_the_project_root() {
        for (_, marker, patterns) in MARKERS {
            for pattern in *patterns {
                assert!(pattern.starts_with('/'), "{marker} suggests {pattern}");
            }
        }
    }
}
