# Changelog

## 0.1.0 (2026-12-22)

First release.

- Project-aware sync of DAW projects (REAPER folders with a `.RPP`, NIRUDAW
  folders with `project.json`) and sample libraries through a server over
  SSH (`niruvault serve`, no open port).
- The store: content-addressed BLAKE3 chunks of 4 MiB, deduplicated across
  projects and computers, one append-only log per project, compare-and-swap
  commits, fsync and atomic renames throughout.
- Pulls are atomic: a version is built beside the project and swapped in
  with one `renameat2(RENAME_EXCHANGE)`; never while the project is open here.
- Conflicts keep both versions; keep mine, take theirs or keep both.
- The first import never overwrites: same content is adopted, different
  content becomes a conflict.
- Deleted projects go to the server's trash; a vanished root or many missing
  projects at once hold everything until confirmed.
- Soft locks: "open on HOST since" for REAPER and NIRUDAW.
- Versions with history, compare, restore, prune and garbage collection.
- The agent: inotify, quiet period, the server's change feed, no wake-ups
  while idle, nice and idle I/O.
- The window, the command line and the NIRUBAR module.
