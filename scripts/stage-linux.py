#!/usr/bin/env python3
"""Stage the Linux CLI and its offline guide from the same checkout."""
import argparse
from pathlib import Path
import re
import shutil
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("stage", type=Path)
    args = parser.parse_args()
    stage = args.stage.resolve()
    root = Path(__file__).resolve().parents[1]
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    stage.mkdir()
    for name in ("ckpt", "checkpoint-recover", "ckpt-holder-scan"):
        shutil.copy(args.binaries / name, stage)
    for name in ("LICENSE", "LICENSE-MIT", "LICENSE-APACHE", "README.md"):
        shutil.copy(root / name, stage)
    (stage / "docs").mkdir()
    for guide in (root / "docs").glob("*.md"):
        shutil.copy(guide, stage / "docs")
    skill = Path("skills/checkpoints/SKILL.md")
    (stage / skill.parent).mkdir(parents=True)
    shutil.copy(root / skill, stage / skill)
    shutil.copy(root / skill, stage)

    # Demos and benchmark inputs live in the source checkout. Pin those
    # references to this revision. Any other absent local guide is an error.
    def link(match):
        target = match[1]
        if "://" in target or (guide.parent / target).is_file():
            return match[0]
        source = (root / guide.parent.relative_to(stage) / target).resolve(strict=True)
        path = source.relative_to(root).as_posix()
        if not (path.startswith("scripts/") or path == "docs/bench"):
            raise ValueError(f"missing local link in {guide.name}: {target}")
        kind = "tree" if source.is_dir() else "blob"
        return f"](https://github.com/JimmyMederos/checkpoints/{kind}/{revision}/{path}"

    for guide in stage.rglob("*.md"):
        text = guide.read_text(encoding="utf-8")
        guide.write_text(re.sub(r"\]\(([^\s)#]+)", link, text), encoding="utf-8")
    output = subprocess.check_output([stage / "ckpt", "agent"])
    if output != (stage / "SKILL.md").read_bytes() or output != (stage / skill).read_bytes():
        raise ValueError("the bundled guides and ckpt agent disagree")


if __name__ == "__main__":
    main()
