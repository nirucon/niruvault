# NIRUVAULT design

NIRUVAULT keeps DAW projects and sample libraries the same on several
computers through one server that every computer reaches over SSH. It knows
what a project is: a REAPER project is the folder that holds the `.RPP`
files, a NIRUDAW project is the folder that holds `project.json`. A whole
project moves at once, never file by file, and nothing is ever overwritten
that does not exist as a version on the server.

## Parts

| Part | What it does |
| --- | --- |
| `niruvault serve` | The server. Runs on demand over SSH standard input and output (like git or restic over SSH). No port, no daemon. |
| `niruvault agent` | The background program on each computer: watches the project folders (inotify), waits for a quiet period, pushes and pulls, holds the soft locks, answers the socket. |
| `niruvault` | The window (NIRUKIT). |
| `niruvault status, sync, pull, push, log, restore, conflicts, resolve, ...` | The command line. Talks to the agent when it runs, works alone when it does not. |
| NIRUBAR module `vault` | A status icon with a menu, fed by the agent's state file. |
| NIRUDAW, REAPER (reaper-suite) | `niruvault open/saved/close PATH --app NAME` when a project is opened, saved and closed. |

## The store (server)

```
STORE/                      (nifelheim: /srv/vault, owned by niru)
  VAULT                     "niruvault-store 1"
  lock                      flock: every change of a log, a lock or a prune
  objects/ab/cdef...        content addressed by BLAKE3 (file chunks and manifests)
  tmp/                      uploads before their rename into objects/
  projects/<key>/log        append-only JSON lines, the history of one project
  projects/<key>/name       the project id, e.g. "reaper/TFO 2027"
  projects/<key>/lock       the soft lock (JSON), if any
```

`<key>` is the first 32 hex digits of BLAKE3 of the project id, so names with
spaces, unicode or slashes never become paths on the server.

- **Objects** are immutable. A file is cut in 4 MiB chunks; each chunk is an
  object named by its BLAKE3 hash. A file of one chunk has the chunk's hash
  as its file hash. The server checks the hash of every upload before the
  rename, writes to `tmp/`, fsyncs the file, renames, fsyncs the folder.
  The same content is stored once across all projects and hosts.
- **Manifests** (one per project version) are objects too: canonical JSON
  with the files (path, size, mtime, executable bit, file hash, chunks),
  symlinks, empty folders, the parent version, host and client time. The
  version id is the BLAKE3 hash of the manifest.
- **The log** is the only mutable record. Each line is one event: `commit`,
  `conflict` (a version kept beside the head), `restore`, `trash`,
  `untrash`, `resolve`. Every line has a sequence number given by the
  server. The head of a project is the version of the newest `commit` or
  `restore` line. Appends happen under the store lock with fsync; a torn last
  line (power cut mid-write) is cut off on the next append.
- **Compare and swap:** a commit names the head it was built on. Under the
  store lock the server compares it with the current head and refuses a
  mismatch, so two computers pushing at once can never overwrite each other:
  one wins, the other sees a conflict. A commit is refused if any chunk it
  names is missing, so a version is never half there.
- **Ordering never uses clocks:** versions are ordered by parent links and
  the server's sequence numbers. Times are only shown and used for the prune
  policy (server clock).

### Prune and garbage collection

`niruvault prune` (on the server, or through a client) thins old versions:
every version of the last 30 days stays, then one per day up to 90 days,
then one per week. The head, unresolved conflict versions and trashed
projects' last versions are always kept. `gc` then deletes objects no kept
manifest names, but only objects older than 24 hours, so a push that is
uploading right now is never collected.

## Sync (client)

Each computer keeps, per project, the **base**: the version it last agreed
with the server, and its manifest. A scan of the folder gives the **local**
manifest (a cache of size, mtime, ctime and inode means only changed files
are hashed again). Then:

| Base | Local vs base | Server head | Action |
| --- | --- | --- | --- |
| none | exists | none | push (new project) |
| none | missing | exists | pull (new project) |
| none | exists | exists | same content: adopt. Equal to an older version: adopt that one, then pull. Otherwise: conflict (local kept and uploaded as a conflict version). |
| b | unchanged | b | in sync |
| b | changed | b | push (compare and swap on b) |
| b | unchanged | newer | pull (atomic swap) |
| b | changed | newer | conflict |
| b | missing | b | project deleted here: trash on the server (recoverable) |
| b | missing | newer | changed elsewhere: pulled again |
| b | unchanged | trashed | removed here too (it is in the server's trash) |
| b | changed | trashed | pushed back: the edit revives it |

Libraries (Drum-machines, Samples) merge instead of conflicting: changes on
both sides are combined file by file; if both changed the same file, the
last push wins and the other stays as a version.

**Pull is atomic.** The new version is put together in
`ROOT/.niruvault/stage/` on the same file system: unchanged files are hard
links of the current ones, missing content comes from any local file with
the same hash or from the server; local cache files (`.reapeaks`, `.peaks`)
are carried over. Just before the swap the project is checked again; then
`renameat2(RENAME_EXCHANGE)` swaps the two folders in one step and the old
one is deleted. A DAW never sees half a project. A project that is open on
this computer (its soft lock is ours) is never swapped: it shows "newer
available" until it is closed.

**Push** scans the project, stops if a file changed during the scan or was
written in the last quiet period (recording), asks the server which chunks
it lacks, uploads them (a window of 16 in flight, each chunk read again and
checked against its hash), and commits with compare and swap. An interrupted
push resumes where it stopped: chunks already on the server are not sent
again.

**Conflicts** never discard anything. The local version is uploaded as a
`conflict` version (so it is safe on the server too), the folder is left
alone, and the owner chooses:

- **Keep mine:** the local version becomes the head; the other stays in the
  history.
- **Take theirs:** the server's head replaces the folder (atomic swap); mine
  stays as a version.
- **Keep both:** the server's head is placed beside it as a new project
  `NAME (HOST YYYY-MM-DD HH.MM)`, and mine becomes the head.

**Never delete wrongly:** a local file is only removed (by a swap or by a
trashed project) when the exact content is a version on the server. If a
whole root folder disappears, or more than a quarter of a root's projects
vanish in one scan, nothing is trashed and the agent asks.

## Soft locks

`niruvault open PATH --app reaper` sets a lock on the server (host, app,
since, expiry 12 hours, renewed on each save) and answers with what it
found: pulled, already newest, or "open on niruxwork since 19:10". It never
blocks: the DAW opens the project either way. `close` clears it. A lock that
expired is ignored everywhere.

## Exclusions

Never synced: `*.reapeaks`, `*.peaks`, `_Peaks/`, `*.RPP-bak` (configurable),
render and NIRUDAW caches, editor and partial files (`*~`, `.#*`, `*.tmp`,
`*.part`, `*.swp`), and `.niruvault/`. A `.niruvaultignore` in a project or
root adds patterns (one per line, `*` and `?`, a trailing `/` for folders,
`#` comments).

### Not managed paths (libraries)

A plain ignore pattern would be wrong for a folder that another tool
syncs: added to a library that is already in the vault, it makes the scan
see the folder's files as removed, the merge drops them from the next
version, and every other computer deletes them on its next pull. So a
library has a second kind of exclusion, paths that are not managed:

- the scan never enters them (`Rules::pruned`, exact path prefixes);
- every comparison and merge uses `managed(version)`, the version without
  those paths, so a missing file there is never a change;
- every version this computer commits (push, merge, restore) gets the
  head's entries under those paths back unchanged (`with_kept`), so the
  vault never loses them and no computer, an older NIRUVAULT included, ever
  sees them deleted;
- a pull skips them in the stage and, right after the exchange, renames the
  folders from the old copy into the new one. A `.keep` note beside the
  stage names them first, so a run killed in between moves them back
  (`clean_stages`) instead of deleting the stage. A folder that appeared in
  the meantime is merged in entry by entry; anything that cannot move is
  kept in `ROOT/.niruvault/kept/`, never removed;
- a library with such a folder present is never removed because of the
  server's trash.

The paths are the root's `exclude` plus every `nirux samples` collection
folder inside the library: built-in defaults (so they hold even without
the file) and the collections of `~/.config/nirux/samples.toml`, read at
every sync. The state remembers the paths of the last sync
(`unmanaged`); a path that is managed again is merged once against a base
without it, so the vault's files come back and nothing is deleted.

## The NIRUDAW library (`src/userlib.rs`)

NIRUDAW's user library lives in NIRUDAW's own folders, and some of it in
files that also hold per computer settings (`ui.json`, `settings.json`). So
the vault does not sync those folders. A **mirror**,
`~/.local/state/niruvault/nirudaw-library/`, holds one file per item, and
the mirror is an ordinary library root (`nirudaw-library`, kind `library`,
added by the engine when `nirudaw_library` is on and never written to the
config file).

| Mirror | NIRUDAW | Items |
| --- | --- | --- |
| `strips/` | `<config>/strips/*.json` | one per file |
| `templates/` | `<config>/templates/*.json` | one per file |
| `project-templates/` | `<config>/project-templates/*.json` | one per file |
| `recipes/` | `<config>/assist/recipes/*.recipe` | one per file |
| `presets/` | `<data>/nirux-audio/presets/**/*.toml` | one per file (saved kits, master and plugin presets) |
| `kits/` | `<config>/kits/*.json` | one per file (NIRUDAW 1.20 strip kits) |
| `smarteq-styles/` | `<xdg>/nirux-audio/nirusmarteq/styles/*.toml` | one per file (NIRUSMARTEQ own styles) |
| `phrases/NAME.json` | `<config>/drum-phrases.json` | one per entry (by `name`) |
| `quantize/NAME.json` | `<config>/quantize-presets.json` | one per entry |
| `keys/ACTION.json` | `<config>/keys.toml` | one per key |
| `desk/KEY.json`, `desk/mix_modes/SETUP.json` | `<ui>/ui.json` | `lcd_time`, `split`, `hide_time_row`, `no_follow`, `hints_seen`, `snap`, `no_zero`; `mix_modes` per screen setup |
| `settings/KEY.json` | `<config>/settings.json` | `artist`, `retro_secs` |

`<xdg>` is `$XDG_CONFIG_HOME` or `~/.config`. The reference songs
(`<config>/references/`, NIRUDAW 1.20) are not in the mirror: they are a
library root of their own, `nirudaw-references` (added with the mirror,
never written to the config file), so songs of any size sync without a
second copy. A project's `recjournal.json` (NIRUDAW's record journal, with
this computer's paths) is in the always-ignored list.

`<config>` is `$NIRUDAW_CONFIG` or `~/.config/nirudaw`, `<ui>` is
`$NIRUDAW_CONFIG`, else `$XDG_CONFIG_HOME/nirudaw`, else `~/.config/nirudaw`,
`<data>` is `$XDG_DATA_HOME` or `~/.local/share` (as NIRUDAW resolves them;
its `userlib` module and `tests/userlib_paths.rs` hold the same rules).
Names become file names with every byte other than letters, digits, space,
`-` and `_` as `%XX`. Never read or written: `devices.json`,
`controllers.json`, `setlist.json`, `part-clipboard.json`, ASSIST models and
keys, the other keys of the two mixed files, `~/.local/share/nirudaw`.

A sync of `nirudaw-library` (`Engine::sync_userlib`) runs in three steps
around the usual library sync:

1. **Export.** NIRUDAW's files are read (a file written in the last 2 s, or
   one that does not parse, leaves its source out of this round). The
   bridge state (`~/.local/state/niruvault/nirudaw-library.json`) has the
   hash and change time of every item as NIRUDAW's files and the mirror
   last agreed. An item that differs from that here is written into the
   mirror (or taken out). A source folder or file that is missing
   altogether is not a deletion: its items are left for the import to put
   back.
2. **The vault.** The mirror syncs like any library (push, pull, or the
   three-way merge). For this root the merge lets the newer change of a
   file win (its time is the time NIRUDAW changed the item; for an entry of
   a shared file, when it was first seen with that content): the merge with
   "mine wins" is committed first and the newest-wins result on top, so the
   losing side is always a version in the history.
3. **Import.** What the vault changed in the mirror (the mirror differs
   from NIRUDAW's file while that file is unchanged since step 1) is
   written into NIRUDAW's files with `write_atomic`: whole files as they
   are (with their change time), entries and keys by reading the file,
   changing only them and writing it whole. A whole file that goes is moved
   to the trash (`$XDG_DATA_HOME/Trash`, with a `.trashinfo`). Only while
   no process named `nirudaw` of this user runs: NIRUDAW rewrites
   `ui.json`, `settings.json` and `keys.toml` from memory. Otherwise the
   changes wait (`waiting` in the state and the view); the agent looks
   again every 15 s while something waits, and NIRUDAW calls
   `niruvault library apply --pid PID` as it starts, before it reads its
   settings (its own process does not count).

One more case: an item that waits for the import (NIRUDAW runs) and is
changed in NIRUDAW as well. The newer of the two wins: when the vault's is
newer, this computer's change is sent first and the vault's is put back and
sent right after, so both are in the history.

The first time on a computer (no bridge state), everything of the library
is backed up first: a tar of the whole source files and folders to
`backup` (default: the server's `/srv/archive/daw-preimport`, as
`niruvault enable` does; none when the server is `local` and no `backup` is
set), verified by byte count and entry list. Then all items go into the
mirror and the first sync merges them with the vault's (no base: union,
the newer of each item). If the backup fails, the library waits and tries
again.

`niruvault restore nirudaw-library VERSION PATH` restores one item (a new
version with only that path from the old one), then imports it.

## The agent

- One per user (flock in `$XDG_RUNTIME_DIR/niruvault/`), started with the
  session (XDG autostart, written by NIRUX).
- inotify on every folder of the roots; a change starts a quiet timer for
  that project (default 20 s). No timers run when nothing is pending: idle,
  the agent sleeps in `poll` with no wake-ups.
- One long-lived `watch` connection to the server tells it at once when
  another computer pushed. If it drops, it reconnects with backoff (30 s up
  to 10 min).
- Nice 10 and idle I/O priority.
- State in `~/.local/state/niruvault/` (bases, manifests, scan cache), the
  socket and the bar file in `$XDG_RUNTIME_DIR/niruvault/`.

### Socket protocol

`$XDG_RUNTIME_DIR/niruvault/agent.sock`, one JSON object per line each way.
Requests have `"cmd"`; answers have `"ok": true|false`.

| cmd | fields | answer |
| --- | --- | --- |
| `status` | | `{ok, state}` (see below) |
| `subscribe` | | `{ok, state}` then a `{event:"state", state}` line on every change |
| `sync` | `project?` | `{ok}` (queued) |
| `pause` / `resume` | | `{ok}` |
| `open` | `path`, `app` | `{ok, project, action:"pulled"|"newest"|"offline"|"not-in-vault"|"conflict"|"newer-held", locked_by?: {host, app, since}}` |
| `saved` | `path` | `{ok}` (push after the quiet period) |
| `close` | `path` | `{ok}` |
| `log` | `project` | `{ok, versions:[...]}` |
| `diff` | `project`, `a`, `b?` (none = local) | `{ok, added, removed, changed}` |
| `restore` | `project`, `version`, `path?` (one file of a library) | `{ok}` |
| `resolve` | `project`, `choice:"mine"|"theirs"|"both"` | `{ok}` |
| `du` | | `{ok, store_bytes, objects, ...}` |
| `library-apply` | `pid?` (a starting NIRUDAW) | `{ok, done, waiting}` |

The state object:

```json
{"agent":"0.1.0","host":"othala","server":"nifelheim","online":true,"paused":false,
 "summary":"ok|syncing|attention|offline|paused","last_sync":1766426400,
 "transfer":{"project":"reaper/TFO 2027","dir":"up","done":123,"total":456},
 "projects":[{"id":"reaper/TFO 2027","root":"reaper","name":"TFO 2027","kind":"project",
   "path":"/home/niru/Music/Reaper-projects/TFO 2027","status":"in-sync|local-changes|newer|uploading|downloading|conflict|error|new|missing|trashed",
   "lock":{"host":"niruxwork","app":"reaper","since":1766426400,"mine":false},
   "detail":"text","version":"ab12cd34ef","bytes":123456,"files":42}],
 "messages":["..."],
 "library":{"on":true,"items":42,"waiting":0,"status":"in-sync","detail":""}}
```

The bar reads `$XDG_RUNTIME_DIR/niruvault/bar.json` (the same object without
the file lists), replaced atomically on every change, through its inotify
folder watch: no polling and no socket.

## Budgets

- Agent idle: 0 wake-ups per second besides the watch connection's SSH
  keepalive (one per minute), under 10 MB RSS.
- No-change rescan of every root: under 100 ms for 5000 files.
- Window first frame: under 100 ms.
- A 2 GB project over the LAN: limited by the network and the server disk.
