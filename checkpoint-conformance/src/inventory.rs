//! Fixture inventory: the corpus is the PAIRING of `expected/<name>.json`
//! with `fixtures/<name>/`, discovered from disk, never hard-coded. An
//! expected doc without a fixture store (or vice versa) is a corpus defect
//! and fails the gate before any answer runs.

use std::path::{Path, PathBuf};

/// One corpus member: its name, its store directory, its expected-answer file.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub name: String,
    pub store_dir: PathBuf,
    pub expected_file: PathBuf,
}

/// The discovered corpus.
#[derive(Debug, Clone)]
pub struct Inventory {
    pub fixtures: Vec<Fixture>,
}

/// Discover the corpus under the conformance root (the directory holding
/// `expected/` and `fixtures/`). Names come from the expected docs' file
/// stems; each must pair with a fixture directory, and each fixture directory
/// must pair back.
pub fn discover(root: &Path) -> Result<Inventory, String> {
    let expected_dir = root.join("expected");
    let fixtures_dir = root.join("fixtures");

    let mut expected_names: Vec<String> = Vec::new();
    let listing = std::fs::read_dir(&expected_dir)
        .map_err(|err| format!("cannot list {}: {err}", expected_dir.display()))?;
    for entry in listing {
        let entry = entry.map_err(|err| format!("cannot read expected dir entry: {err}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".json") {
            expected_names.push(stem.to_string());
        }
    }
    expected_names.sort();

    let mut fixture_names: Vec<String> = Vec::new();
    let listing = std::fs::read_dir(&fixtures_dir)
        .map_err(|err| format!("cannot list {}: {err}", fixtures_dir.display()))?;
    for entry in listing {
        let entry = entry.map_err(|err| format!("cannot read fixtures dir entry: {err}"))?;
        let is_dir = entry
            .file_type()
            .map_err(|err| format!("cannot stat fixtures dir entry: {err}"))?
            .is_dir();
        if is_dir {
            fixture_names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    fixture_names.sort();

    let mut problems: Vec<String> = Vec::new();
    for name in &expected_names {
        if !fixture_names.contains(name) {
            problems.push(format!(
                "expected doc {name}.json has no fixtures/{name}/ store"
            ));
        }
    }
    for name in &fixture_names {
        if !expected_names.contains(name) {
            problems.push(format!(
                "fixtures/{name}/ store has no expected doc {name}.json"
            ));
        }
    }
    if !problems.is_empty() {
        return Err(format!(
            "corpus inventory mismatch ({} problem(s)): {}",
            problems.len(),
            problems.join("; ")
        ));
    }

    Ok(Inventory {
        fixtures: expected_names
            .into_iter()
            .map(|name| Fixture {
                store_dir: fixtures_dir.join(&name),
                expected_file: expected_dir.join(format!("{name}.json")),
                name,
            })
            .collect(),
    })
}
