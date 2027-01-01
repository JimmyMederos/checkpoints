# Keep installed dependencies working during Linux cleanup

An ignored binary can be part of an installed application. Removing a
native Python module or a Node addon can break the next import even
when its archived bytes are intact.

Start with `ckpt cleanup recommend`. Its archive suggestions leave Python
environments and Node packages in place. A cache tag alone can also mark
an environment. The reviewer skips generic cache directories other than
tagged `target` directories and leaves .NET runtime output for individual
review. It still considers tagged targets, detected CMake output and .NET
intermediate output. The separate custom Cargo rule retains its narrower
checks. [File and activity checks](CLEANUP-PLAN.md#archive-individual-build-artifacts)
still apply to every suggestion.

An installation marker inside a detected root, including `pyvenv.cfg`,
`node_modules`, `site-packages` or `vendor`, keeps the entire root out of
the suggestion. This includes CMake builds containing `vcpkg_installed`,
`_deps` or third-party source trees such as `third_party` and `external`.
An independent build root in the same checkout can still qualify.

A Cargo build script might stay up to date even if one of its outputs
disappears. Within tagged targets, the reviewer skips each
`build/<unit>/out` subtree while still considering other artifacts.

When no artifact qualifies and an installation or ambiguous
root was withheld, the recommendation reports the blocker
`cleanup/archive-review-required`. Checkpoints repeats the inspection
before applying a selection.
These are conservative layout checks. Review the actual files, especially
if your project installs libraries into its build directory.

For individual review use `ckpt cleanup --archive-output .`. This read-only
preview can include installed libraries. Use `ckpt cleanup -i --archive-output .`
only if you can tolerate rebuilding or reinstalling the listed files.
Review all listed files for every selected tree. A confirmed archive
removes originals after verification.

Use `ckpt cleanup history` to find the recovery command. It restores a
verified copy under a new directory. The active environment remains
unchanged. Before relying on it again, reinstall trusted dependencies
or return the verified files to their intended paths after checking for
newer versions. Retest the affected imports.
