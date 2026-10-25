//! Shared source enumeration for the environment and process API assertions.
use std::io;
use std::path::{Path, PathBuf};

pub fn rust_sources(root: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    if !std::fs::symlink_metadata(root)?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source root is not a directory",
        ));
    }
    let mut pending = vec![root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                if path.extension().is_some_and(|extension| extension == "rs") {
                    let text = std::fs::read_to_string(&path)?;
                    sources.push((path, text));
                }
            } else {
                // Do not silently omit a linked directory or linked Rust source.
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported source entry: {}", path.display()),
                ));
            }
        }
    }
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source tree contains no Rust files",
        ));
    }
    sources.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(sources)
}

pub fn forbidden_tokens(
    root: &Path,
    banned: &[&str],
    ignore_line_comments: bool,
) -> io::Result<Vec<String>> {
    let mut hits = Vec::new();
    for (path, text) in rust_sources(root)? {
        for (number, line) in text.lines().enumerate() {
            let code = if ignore_line_comments {
                line.split("//").next().unwrap_or("")
            } else {
                line
            };
            for token in banned {
                // Preserve the existing process scanner's source-text rule.
                if code.contains(token)
                    && !(ignore_line_comments && code.contains("forbid(unsafe_code)"))
                {
                    hits.push(format!(
                        "{}:{}: {token}: {}",
                        path.display(),
                        number + 1,
                        line.trim()
                    ));
                }
            }
        }
    }
    Ok(hits)
}
