# Where to resume

State (2026-12-16): 0.2.4 released (signed) on boode-hub/te; both repos at the same commit.
`cargo test --release` passes 34 tests (4 opt-in benchmarks are ignored); clippy is clean.

## What te has
- Huge-file engine (doc.rs): files under 64 MB are read and released (never locked), bigger ones
  memory-mapped; edits in a piece table; sparse newline index (one count per 64 KiB); regex scan
  in 8 MiB blocks. UTF-8 BOM, UTF-16 LE/BE and Windows-1252 files (under 64 MB) are converted to
  UTF-8 on load and back on save (`Doc::enc`, Edit > Encoding); saving fails with a message if
  ANSI can't hold a character.
- Editing (editor.rs): Notepad++/Sublime basics: word and line selection by mouse, Ctrl+arrows,
  Ctrl+Backspace/Delete, Ctrl+L, Tab/Shift+Tab on lines, auto-indent, Alt+Up/Down, Ctrl+Up/Down,
  duplicate/delete line, bracket match, selected-word highlight, show whitespace, word wrap with
  a sideways scrollbar otherwise.
- Files changed by another program are checked every 2 s: unedited in-memory tabs reload,
  otherwise a bar offers Reload / Ignore.
- Tabs (drag to reorder, rename, session restore incl. unsaved new tabs), split view up to 4 panes
  with their own scroll and quick search, folder panel, search across tabs or a folder.
- Tools (tools.rs): encoders, decoders, hashes, formatters (JSON, XML, HTML, YAML, TOML, SQL, CSV).
- Split into parts (split.rs), signed self-update (update.rs, updater.rs), appearance window with
  themes, colours, 24 fonts and profiles.
- Closing ends the process with TerminateProcess (`quit_now` in main.rs) once settings and the
  session are written: `std::process::exit` could hang in the graphics driver and leave a
  windowless te holding the session. A 5 s watchdog does the same if the close itself stalls.

## Housekeeping (always, after every task and every push)
- Keep the newest exe in dist/te.exe (`cargo build --release`, copy, `dist/te.exe --self-test`),
  then `cargo clean` (target/ grows to ~1.5 GB).
- Delete test data, demo files, release staging folders, recordings and scratch files.
- Finish with `du -sh .`: the project folder should be ~34 MB.
- dist/te.exe can't be replaced while te runs; ask the user to close it first.

## Releasing (signed)
- The private signing key is at ~/.te-release/te-signing-key.pem (never in a repo); keep a backup.
  It must also be the `TE_SIGNING_KEY` secret on boode-hub/te.
- Bump `version` in Cargo.toml and Cargo.lock, commit, push to origin (BOoDe007/te, private)
  and public (boode-hub/te), then tag: `git tag vX.Y.Z && git push origin vX.Y.Z && git push public vX.Y.Z`.
  .github/workflows/release.yml (runs on the public repo only) lints, tests, builds, self-tests,
  packages, signs and publishes. Then write the release notes (`gh release edit vX.Y.Z --notes`).
- Pushing to boode-hub needs `gh auth switch -u boode-hub`; switch back to BOoDe007 after.
  Commits are authored as BOoDe007.

## Open (pick up here)
1. GUI-check by hand (not automatable while someone uses the PC): whitespace marks, bracket and
   word highlights, tab dragging, the changed-on-disk bar, per-pane search, the colour dialog,
   divider dragging, drag-and-drop onto each pane, 4-pane grid, unsaved-changes prompts.
   Testing note: SendKeys letters arrive as Unicode packets on a non-Latin layout (no Key event),
   so use real virtual keys (keybd_event) when scripting shortcuts.
2. Known limits: files over 64 MB are always shown as UTF-8; a >64 MB file on a network drive
   that disconnects while open can crash (memory-mapped); two panes on one file share one
   cursor; undo history resets on save; lines over 20k chars draw truncated; Page Up/Down moves
   by logical lines in word wrap; an ASCII-only ANSI file reopens as UTF-8 (same bytes).
3. softprops/action-gh-release@v2 runs on deprecated Node 20 (GitHub forces Node 24 for now).
4. Not built yet (bigger features): syntax colouring, multiple cursors / column selection,
   minimap, toggle comment, bookmarks, print.
