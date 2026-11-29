# Pull request

## What this changes

<!-- One or two sentences, plus the reason. Link the issue if there is one. -->

## Checklist

Every box must be ticked or explained in the PR text. CI runs the same gates.

- [ ] `cargo test --workspace` passes.
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- [ ] `black --check local_app.py tests/test_local_app.py` is clean (the only two Python files).
- [ ] GUI tests pass with `tests/run_gui_headless.sh` (isolated Xvfb display; no output from the operator's `:0`).
- [ ] If `worker/` changed: `npm test` passes in `worker/`.
- [ ] This change emits no `MeshPart` and no `WedgePart`; runtime geometry is still `Part` with `SpecialMesh` (`FileMesh`) or a `Part` shape.
- [ ] This change does not weaken or delete an existing test assertion. Any assertion I changed is justified with evidence in the PR text.
- [ ] No secrets, tokens, `.env` contents, generated addons, uploaded maps, logs or absolute local paths are included.
- [ ] `Cargo.lock` is committed if dependencies changed.

## Evidence

<!-- Commands run and their results, or a short note on why they do not apply. -->
