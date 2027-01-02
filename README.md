# NIRUVAULT

DAW projects and sample libraries, the same on every computer. NIRUVAULT
syncs whole projects (a REAPER folder with its `.RPP`, a NIRUDAW project
folder) and libraries (drum machines, samples) through one server that every
computer reaches over SSH. It never overwrites anything that is not kept as a
version on the server, and it never shows a DAW half a project.

Part of [NIRUX](https://github.com/nirucon/nirux) as an extra:

    nirux extras install niruvault
    niruvault init --enable          # the server is niru@nifelheim, store /srv/vault

## How it works

- **Projects, not files.** A change is sent when the project has been quiet
  for a moment (20 s by default; a DAW's save says so at once). The whole
  version arrives on the other computers in one step: it is built next to the
  project and swapped in with `renameat2(RENAME_EXCHANGE)`.
- **The server** is `niruvault serve` over SSH standard input and output, like
  git or restic: no port, no daemon. The store is content addressed (BLAKE3,
  4 MiB chunks), so the same sample or take is stored once, whatever project
  or computer it came from. Every version of every project stays in the
  history until the prune policy thins it (all of 30 days, then daily to 90
  days, then weekly).
- **Two computers changed the same project:** both versions are kept (the
  other one safely on the server) and you choose: keep mine, take theirs, or
  keep both (the other becomes `NAME (HOST DATE)` beside it).
- **Open elsewhere:** REAPER and NIRUDAW tell NIRUVAULT when they open a
  project. You see "open on niruxwork since 19:10", and a project that is open
  here is never replaced underneath the DAW.
- **The first import** on a computer that already has projects never
  overwrites: identical projects are recognised, differing ones become a
  conflict to resolve.
- **Deleting** a project folder moves it to the server's trash
  (`niruvault restore`). If a whole folder vanishes, or many projects at once,
  nothing is trashed until you confirm.
- **Offline** is normal: changes wait and go when the server is back.
  Interrupted transfers resume; a full disk or a broken connection leaves the
  project as it was.

The design, the store format and the socket protocol: [docs/DESIGN.md](docs/DESIGN.md).

## Folders

| Root | Folder | What a project is |
| --- | --- | --- |
| `reaper` | `~/Music/Reaper-projects` | a subfolder holding a `.RPP` |
| `nirudaw` | `~/Music/NIRUDAW` | a subfolder holding `project.json` |
| `drum-machines` | `~/Music/Drum-machines` | the whole folder is one library |
| `samples` | `~/Music/Samples` | the whole folder is one library |

Never synced: peak files (`.reapeaks`, `.peaks`, `_Peaks/`), `.RPP-bak`
(set `sync_rpp_bak = true` to include them), partial and editor files, and
whatever a `.niruvaultignore` in a project or root lists (`*` and `?`, a
trailing `/` for folders). Folders without a project file (`_Unsaved`,
`Backups`) are listed and left alone.

### Folders NIRUVAULT does not manage

Some folders inside a library belong to another sync, such as the sample
packs of `nirux samples` (`~/Music/Drum-machines/NIRU Drum Samples`). Such a
folder is not managed at all:

- its files are neither sent nor fetched, and a new version fetched into
  the library leaves the folder exactly as it is (it is moved across, never
  copied or rebuilt);
- nothing in it is ever deleted, here, on another computer or in the vault,
  also not when the folder first becomes not managed: what the vault
  already holds of it stays in every new version, unchanged, as history;
- a library that holds such a folder is never removed because it was
  trashed elsewhere.

Which folders: every `nirux samples` collection folder that lies inside a
library. NIRUVAULT knows the two defaults (`NIRU Drum Samples` and
`NIRU Instruments`) and reads `~/.config/nirux/samples.toml` for others, at
every sync. `nirux_samples = false` turns this off. A library can list more
with `exclude` (paths inside it). When a folder is managed again, the next
sync merges it once with what the vault has there, so its files come back
and nothing counts as deleted.

## The NIRUDAW library

NIRUDAW's user library travels too, so NIRUDAW feels the same on every
computer: strip presets, track and project templates, DRUMMER phrases,
quantize presets, saved NIRUDRUMS kits, master presets and other plugin
presets (`~/.local/share/nirux-audio/presets`), ASSIST recipes, changed key
bindings (`keys.toml`), action chains (`action-chains.json`), the media
explorer's favourites (`media-stars.txt`, one item per sound), strip kits
(`kits/*.json`), NIRUSMARTEQ's own styles
(`~/.config/nirux-audio/nirusmarteq/styles/*.toml`; NIRUSMARTEQ and NIRUEQ
user presets are plugin presets) and the desk settings (time display,
snap, the Edit split, follow, the Mix view look per screen, where the
CONSOLE shows its returns, RIPPLE and the colour rules). It is on wherever
NIRUVAULT is on; `niruvault library off` (or `nirudaw_library = false`)
turns it off for one computer.

The reference songs of NIRUDAW's reference library
(`~/.config/nirudaw/references/`, the songs and `library.json` with their
loop regions) come with it as a library of their own,
`nirudaw-references`: synced as the folder it is, so songs of any size
travel (the per item limit of 8 MB of the NIRUDAW library does not apply)
and take no second copy on disk. Never synced: a project's record journal
(`recjournal.json`, this computer's takes) and the second copy folder
(`second_copy` in settings.json).

- **Per item:** each preset, template, phrase, key or setting is one item.
  When two computers changed the same item, the newer change wins and the
  other stays in the vault's history (`niruvault log nirudaw-library`).
  `niruvault restore nirudaw-library VERSION PATH` puts one item back
  (`strips/LEAD.json`, `phrases/PHRASE 1.json`, as `niruvault diff` names
  them).
- **Never per computer things:** `devices.json` (audio device, rates,
  buffers, channel names, I/O), `controllers.json` (MIDI hardware), the
  setlist, ASSIST models and keys, and the other keys of `settings.json`
  and `ui.json` (MIDI and clock ports, window places, threads, the machine
  profile, recent commands) stay where they are.
- **Never under a running NIRUDAW:** changes from other computers are put
  in place only while no NIRUDAW runs, atomically; NIRUDAW asks for them as
  it starts (`niruvault library apply`). Until then the status says how
  many wait.
- **Deleting** an item deletes it everywhere; a whole file that goes is
  moved to the trash (`~/.local/share/Trash`) on the other computers. A
  settings folder that is missing altogether deletes nothing: its items
  come back from the vault.
- **The first time** on a computer, its library is backed up to the server
  (`/srv/archive/daw-preimport/HOST-nirudaw-library-STAMP.tar`) and merged
  with the vault's: everything from both sides, the newer of each item.

`niruvault library status` lists what syncs, from where, and what never does.

## Use

    niruvault                         the window
    niruvault status                  every project and its state
    niruvault sync                    now (the agent also does it by itself)
    niruvault log "reaper/TFO 2027"   the versions
    niruvault diff "TFO 2027" 3f2a9c  what changed since a version
    niruvault restore "TFO 2027" 3f2a9c
    niruvault restore nirudaw-library 3f2a9c "phrases/PHRASE 1.json"
    niruvault library status | on | off
    niruvault conflicts
    niruvault resolve "TFO 2027" mine|theirs|both
    niruvault pause | resume
    niruvault du | prune

The agent (`niruvault agent`) starts with the session. It sleeps until a file
changes or the server reports a change from another computer.

DAW hooks: `niruvault open PATH --app NAME`, `niruvault saved PATH`,
`niruvault close PATH`. They never fail and do nothing without a running
agent.

## Settings

`~/.config/niruvault/config.toml`:

```toml
enabled = true
server = "nifelheim"
quiet_seconds = 20
sync_rpp_bak = false
pull_new = true
nirux_samples = true   # leave the nirux samples folders out of libraries
nirudaw_library = true # NIRUDAW's presets, templates, phrases, kits, keys
# backup = "niru@nifelheim:/srv/archive/daw-preimport"  # first-time backups

[[servers]]
name = "nifelheim"
ssh = "niru@nifelheim"
command = ".local/bin/niruvault serve --store /srv/vault"

[[roots]]
name = "reaper"
path = "~/Music/Reaper-projects"
kind = "reaper"        # reaper, nirudaw, folders or library

[[roots]]
name = "drum-machines"
path = "~/Music/Drum-machines"
kind = "library"
exclude = ["Loops/"]   # libraries only: not managed, never deleted
```

The server needs the same `niruvault` program in `~/.local/bin` and a store
folder it owns. Logs: `~/.local/state/niruvault/agent.log`.

## Build and test

    cargo test                 # unit tests and end-to-end tests with real server processes
    tests/xvfb.sh target/debug # the window in a private Xvfb

The end-to-end tests cover two computers syncing both ways, conflicts and
all three resolutions, the first import, trash and restore, the guards,
library merges, files still being written, a connection cut mid-push and
mid-pull, a full disk mid-pull, four computers pushing at once, a large sparse
file, two running agents carrying a save and a lock, and the NIRUDAW library
(`tests/library.rs`: both ways, newest wins, undo of one item, deletes to the
trash, per computer files that never move, the first-time merge and backup,
nothing written while NIRUDAW runs, off per computer).

## License

MIT
