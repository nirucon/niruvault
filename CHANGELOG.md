# Changelog

## 0.3.2 (2027-01-02)

- The NIRUDAW library (for NIRUDAW 1.20) also keeps the strip kits
  (`~/.config/nirudaw/kits/*.json`, one item per kit) and NIRUSMARTEQ's
  own styles (`~/.config/nirux-audio/nirusmarteq/styles/*.toml`, one item
  per style) the same on every computer. NIRUSMARTEQ and NIRUEQ user
  presets were already in as plugin presets.
- NIRUDAW's reference songs (`~/.config/nirudaw/references/`, the songs
  and `library.json` with their loop regions) are a library of their own,
  `nirudaw-references`, on with the NIRUDAW library: synced as the folder
  it is, so songs of any size travel (the library's 8 MB per item does
  not apply) without a second copy in the mirror.
- Never synced: a project's record journal (`recjournal.json`, with this
  computer's take paths) is always left out of project sync, and
  settings.json `second_copy` stays on each computer (listed by
  `niruvault library status`).

## 0.3.1 (2027-01-02)

- The NIRUDAW library (for NIRUDAW 1.19) also keeps the action chains
  (`action-chains.json`, one item per chain) and the media explorer's
  favourites (`media-stars.txt`, one item per starred sound) the same on
  every computer, and three more desk settings: where the CONSOLE shows
  its returns (`returns_plate`), RIPPLE and the colour rules.

## 0.3.0 (2027-01-01)

- The NIRUDAW library: NIRUDAW's user library is kept the same on every
  computer where NIRUVAULT is on: strip presets, track and project
  templates, DRUMMER phrases, quantize presets, saved kits and other plugin
  presets, ASSIST recipes, key bindings and the desk settings. One item per
  preset, phrase, key or setting; the newest change of an item wins and the
  other stays in the history. Per computer settings (audio device, buffers,
  I/O, MIDI hardware, window places, recent lists) never move. Changes are
  put in place only while no NIRUDAW runs (it asks for them as it starts).
  The first time on a computer: a backup on the server, then a merge.
  `niruvault library status|on|off|apply`, `nirudaw_library = false` to
  turn it off, and a `library` line in `niruvault status` and the bar file.
- `niruvault restore PROJECT VERSION PATH` puts back one file of a library.
- `backup = "SSH:DIR"` sets where first-time backups go (also for
  `niruvault enable`).

## 0.2.0 (2026-12-30)

- Folders in a library that NIRUVAULT does not manage: every `nirux samples`
  collection folder inside a library (by default
  `~/Music/Drum-machines/NIRU Drum Samples`; others from
  `~/.config/nirux/samples.toml`), and the paths of a library's new
  `exclude` list. They are neither sent nor fetched, and nothing in them is
  ever deleted: not here, not on other computers, not in the vault, also
  not when a folder first becomes not managed. What the vault holds of them
  stays in every version as history. A fetched version leaves them as they
  are. `nirux_samples = false` turns the automatic part off.
- A folder that is managed again is merged once with the vault's copy, so
  its files come back and none count as deleted.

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
