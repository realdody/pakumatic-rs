# pakumatic

A terminal UI for **updating Minecraft modpack servers** to a new pack version
**without losing your changes**: mods you added, removed or disabled, and
config files you edited.

```
Demo Pack  1.0.0 → 1.1.0   /srv/minecraft
1 conflicts  1 kept  2 add  3 update  2 remove  2 unchanged     view: changes
fabric-loader: 0.15.0 -> 0.16.5
──────────────────────────────────────────────────────────────────────────────────────
  STATUS   TYPE   PATH                         ACTION       NOTE
▶ CONFLICT config config/lithium.toml          ‹keep mine›  both you and the pack changed this
  KEPT     mod    mods/jei-16.jar              ‹keep mine›  you removed this mod; pack updated it
  ADD      mod    mods/newmod-1.jar            ‹use pack›
  UPDATE   mod    mods/lithium-0.12.jar        ‹use pack›   stays disabled
  UPDATE   mod    mods/sodium-0.6.jar          ‹use pack›
  UPDATE   config config/sodium.toml           ‹merge›      your edits merged with the pack's changes
  REMOVE   mod    mods/oldlib-1.jar            ‹use pack›   dropped by pack
```

Supports Modrinth modpacks (`.mrpack`) and CurseForge modpacks, from a local
file, a URL, or straight from the platform (`modrinth:<project>`,
`curseforge:<project>`), with a version picker. For CurseForge, pakumatic
uses the **server files** the pack author uploads with each version (see
[Server packs](#server-packs)).
CurseForge needs an API key first: run `pakumatic flame-key` once (see
[CurseForge API key](#curseforge-api-key)).

## Usage

### Interactive (TUI)

```sh
pakumatic /srv/mc        # or just `pakumatic` inside the server directory
```

This opens the home screen. It shows what's installed and has a menu for
everything pakumatic does:

* **Update** to a newer version of the recorded project, or from another pack.
  You can search Modrinth or CurseForge by name, or enter
  `modrinth:`/`curseforge:` IDs, a `.mrpack`/`.zip` path (Tab completes paths)
  or a URL.
* **Adopt** the pack already installed on a server that was set up by hand.
* **Roll back** the last update.
* **Fetch the CurseForge API key.**
* **Settings:** server directory, duplicate-mod lookup, and the folder for
  manual downloads.

It is a terminal UI so it works over SSH. Paste works, and `esc` always goes
back.

### Commands (scripts, cron)

```sh
# First time on a server that was installed by hand: tell pakumatic which
# pack version is installed now, so it can tell your edits from the pack's.
pakumatic adopt /srv/mc --pack modrinth:my-pack@1.4.0

# Update (interactive). With no --pack it lists versions of the recorded project.
pakumatic update /srv/mc
pakumatic update /srv/mc --pack modrinth:my-pack          # pick a version
pakumatic update /srv/mc --pack ./my-pack-1.5.0.mrpack     # local file

# CurseForge: project ID or slug, optionally @<fileID>; local .zip works too
pakumatic flame-key                                        # once, fetches the API key
pakumatic update /srv/mc --pack curseforge:all-the-mods-9
pakumatic update /srv/mc --pack ./MyPack-1.5.0.zip --blocked-dir ~/Downloads

# Or do the first update and the adoption in one step
pakumatic update /srv/mc --base modrinth:my-pack@1.4.0 --pack modrinth:my-pack@1.5.0

# Scripted (cron/CI): apply the safe defaults, or only print the plan
pakumatic update /srv/mc --yes
pakumatic update /srv/mc --dry-run

pakumatic status /srv/mc
pakumatic rollback /srv/mc     # undo the most recent update
```

Keys in the plan view: `↑↓`/`jk` move, `space` changes the action for the
selected file, `enter` shows details and diffs, `f` switches the view (changes
/ needs attention / everything), `p`/`m` set every conflict to *use pack* /
*keep mine*, `u` applies, `esc` goes back to the home screen.

**Stop the server before applying.** After an update that changes the
Minecraft or loader version, pakumatic prints what to install (Fabric/Quilt
launcher, Forge/NeoForge installer); it does not replace the server launcher
itself.

## How Prism Launcher updates modpacks

Source: `launcher/modplatform/modrinth/ModrinthInstanceCreationTask.cpp`,
`launcher/modplatform/flame/FlameInstanceCreationTask.cpp`,
`launcher/modplatform/helpers/OverrideUtils.cpp`,
`launcher/InstanceTask.cpp`, `launcher/InstanceList.cpp`
(`commitStagedInstance`), `launcher/FileSystem.cpp` (`overrideFolder`).

1. **What it remembers.** On install Prism keeps the pack's index in the
   instance (`mrpack/modrinth.index.json` or `flame/manifest.json`) and writes
   `overrides.txt` / `client-overrides.txt`. These list every file path that
   came from the pack's `overrides/` folder. They store paths only, not hashes.
2. **Finding the instance.** When you import a pack whose managed name or ID
   matches an existing instance, Prism asks whether to *update existing* or
   *create new*.
3. **Diffing pack files.** Prism compares the new index with the stored old one.
   Modrinth files are matched by **sha512**. CurseForge files are matched by
   **projectID + fileID**. Files that match are skipped, so they are not
   downloaded again and are not touched on disk. Old files with no match are
   *scheduled for deletion*, together with their `.disabled` twin. For
   CurseForge, the old file names have to be looked up through the API first.
4. **Overrides.** Every path in the old `overrides.txt` is scheduled for
   deletion. The new pack's overrides are then written in full. The source
   has `TODO: Currently 'overrides' will always override the stuff on update.
   How do we preserve unchanged overrides?`. If a path is under `saves/`,
   Prism first asks whether to delete it.
5. **Building and committing.** The new version is built in a staging
   directory: overrides plus downloads that pass checksum checks. Prism then
   deletes the scheduled files. `FS::overrideFolder` copies the staging tree
   on top of the existing instance with `overwrite_existing`. Files the pack
   never knew about survive because nothing references them. This covers
   worlds, `options.txt` and mods the user added.

What this means in practice:

| Situation | Prism's result |
|---|---|
| Mod you added yourself | kept ✅ |
| Pack mod you removed, unchanged in the new version | stays removed ✅ (it is skipped because its hash matches) |
| Pack mod you removed, **updated** in the new version | **re-added** ❌ |
| Pack mod you disabled, unchanged | stays disabled ✅ |
| Pack mod you disabled, **updated** | **re-enabled** (the new jar is installed enabled) ❌ |
| You added a mod that the pack now also ships | **two copies** of the mod, so the game crashes ❌ |
| Config you edited that comes from the pack's overrides | **overwritten**, even if the pack didn't change it ❌ |
| Override the pack dropped but you edited | deleted ❌ |
| No stored index (instance not made by Prism) | warns that files may be duplicated ❌ |
| Download fails halfway through | deletions/commit don't happen, but there is no backup or undo |

## How pakumatic does it

pakumatic uses the same base idea, *remember what the pack installed and diff
against it*, and turns it into a real **three-way merge** with **base**,
**ours** and **theirs**:

* **base**: `.pakumatic/state.json` records every file the pack installed
  last time. For index files it stores the sha512 and an identity. For
  overrides it stores the sha512, and `.pakumatic/base/` keeps a pristine
  copy of each text override.
* **ours**: the file currently on the server.
* **theirs**: the file in the new pack version.

### Pack files (mods, resource packs, …)

Files are matched by path first, then by **identity**, so that
`sodium-0.5.jar → sodium-0.6.jar` counts as an update of one mod rather than
a remove plus an add. The identity is the Modrinth project ID taken from the
`cdn.modrinth.com/data/<project>/…` URL. For other hosts it is the jar name
with the version-like parts removed, e.g. `jei-1.20.1-15.2.jar → mods/jei`.

| ours (disk) vs base | pack changed it | pack dropped it |
|---|---|---|
| untouched | **update** | **remove** |
| disabled (`.disabled`) | update, **stays disabled** | remove |
| deleted by you | **kept deleted** (can switch to *use pack*) | nothing to do |
| replaced by you | **conflict**, defaults to keep mine | kept, untracked |

* CurseForge files get the identity `curseforge:<projectID>`.
* **New mods**: before adding one, pakumatic asks which project each *untracked*
  jar in `mods/` belongs to: Modrinth (`/v2/version_files` by sha1) for
  Modrinth packs, CurseForge (`/v1/fingerprints`, MurmurHash2 fingerprints)
  for CurseForge packs. If you had already added that mod by hand, your copy
  is replaced instead of being duplicated. Turn this off with `--no-lookup`.
* Optional server files (`env.server = optional`) are listed and installed by
  default. Client-only files (`env.server = unsupported`) are skipped.
  `server-overrides/` is layered over `overrides/`, and `client-overrides/` is
  ignored.
* CurseForge client packs (`manifest.json`) are used only when a version
  has no server files, and the plan then shows a warning. Files with
  `required: false` are listed as optional. The target folder comes from the
  project's class (mods, resource packs, shader packs). CurseForge only gives
  sha1 hashes, so those files are stored and compared by sha1.

### Server packs

A CurseForge client pack also contains client-only mods, shaders and assets.
For servers, pack authors upload separate server files (a zip of a
ready-to-run server folder) with each version. When you choose a CurseForge
version, pakumatic downloads that version's server files (`serverPackFileId`).
A local or downloaded zip with no manifest is also read as server files.

* A single top-level folder (`ServerFiles-0.15.0-beta/`) is stripped.
* Small text files (configs, scripts, `user_jvm_args.txt`) are overrides
  with three-way merging. Everything else (jars, images) is tracked by hash
  and copied straight from the zip, so it isn't loaded into memory.
* Mods are matched to their CurseForge projects by fingerprint, so renamed
  jars count as updates. The Minecraft and loader versions come from the
  version's metadata, the installer jar name and the start scripts.
* Downloaded server packs are cached in the temp folder
  (`PAKUMATIC_CACHE_DIR`), so a `--dry-run` followed by the real update
  downloads them once.

Modrinth has no separate server packs. An `.mrpack` marks client-only files
itself, and those are skipped.

A server that was adopted from the client pack (as earlier versions of
pakumatic did) should be re-adopted: choose **Re-adopt** on the home screen,
or run `pakumatic adopt --force`.

### CurseForge blocked downloads

Some mod authors disable third-party downloads; CurseForge then gives no
download URL. pakumatic looks for each such file, by hash, in its folder on
the server (so a jar you dropped into `mods/` is moved into place) and in the
`--blocked-dir` folders (default: your Downloads folder). If any are still
missing, it lists their download pages and stops **before touching the
server**. In the TUI that list appears when you press `u`; download the
files in a browser and press `r` to rescan.

### Overrides (configs, scripts, …)

| | pack didn't change it | pack changed it | pack dropped it |
|---|---|---|---|
| you didn't touch it | nothing | **update** | **remove** |
| you edited it | **keep yours** | **clean merge** if possible, else conflict (default keeps yours) | keep yours |
| you deleted it | stays deleted | kept deleted (can switch) | nothing |

The merge is line-based (`diffy`), the same algorithm git uses for text
files. It is offered only when it applies cleanly, so a config never ends up
with conflict markers. The detail view (`enter`) shows the pack's changes,
your changes, and exactly what *merge* or *use pack* would do to your file.

### Safety

1. All downloads go to `.pakumatic/staging/` first and are checked against
   sha512/sha1. If any download fails, **the server directory is not touched**.
2. Every file that will be overwritten or deleted, plus the old state, is
   copied to `.pakumatic/backups/<timestamp>/`, along with a list of files
   being created. `pakumatic rollback` restores all of it.
3. Pack paths are sanitised: no absolute paths and no `..`, and nothing is
   written inside `.pakumatic/`.
4. The stored state always records *what the pack shipped*, whatever you
   chose. So a decision like "keep mine" is remembered and is not raised again
   until the pack changes that file again.

## CurseForge API key

Resolving CurseForge pack downloads needs a Flame API key, which CurseForge
does not hand out but ships inside its own desktop app. `pakumatic flame-key`
retrieves it the way FjordLauncher does — it range-requests the single SquashFS
block of the CurseForge Linux AppImage that contains the key (~84 KiB, not the
whole ~130 MiB app), inflates just that block, and reads `cfCoreApiKey` out of
it. (Reimplemented in Rust in `src/flame_key.rs`; see the file header for
attribution — only the technique is shared, not the C++/Qt code.)

```sh
pakumatic flame-key            # fetch and cache (see below for where)
pakumatic flame-key --show     # also print it
pakumatic flame-key --refresh  # re-fetch
```

The byte offsets are specific to one build of the CurseForge app and go stale
when it updates; find fresh ones with
[appimage-token-finder](https://github.com/unmojang/appimage-token-finder) and
pass them without recompiling.

The key is cached in `%APPDATA%\pakumatic\flame_api_key` on Windows, and in
`~/.config/pakumatic/flame_api_key` (mode 0600, or under `$XDG_CONFIG_HOME`)
elsewhere. `PAKUMATIC_FLAME_KEY_FILE` overrides the location.

Example of passing fresh offsets:

```sh
PAKUMATIC_FLAME_APPIMAGE_URL=https://curseforge.overwolf.com/electron/linux/CurseForge-X.Y.Z.AppImage \
PAKUMATIC_FLAME_BLOCK_START=... PAKUMATIC_FLAME_BLOCK_SIZE=... \
pakumatic flame-key --refresh
```

`PAKUMATIC_FLAME_API_KEY` overrides everything if you already have a key.
pakumatic sends the key only to the CurseForge API host (`api.curseforge.com`),
never to download CDNs or other hosts.
This pulls a key out of a third party's app — use it to update your own packs,
respect CurseForge's terms, and don't redistribute the key.

## Limitations / next steps

* The modloader/server launcher is not installed automatically. Only the
  commands are printed.

## Development

```sh
cargo test            # scenario tests with a fake network (src/tests.rs, src/tui/tests.rs)
cargo test live_ -- --ignored --nocapture   # checks against the real Modrinth/CurseForge APIs
cargo build --release
```

`PAKUMATIC_MODRINTH_API` / `PAKUMATIC_CURSEFORGE_API` override the Modrinth /
CurseForge API base URLs (for testing).
`PAKUMATIC_USER_AGENT` overrides the User-Agent header.

Code layout: `mrpack.rs` reads `.mrpack` packs, `curseforge.rs` reads and
resolves CurseForge packs, `serverpack.rs` reads server-files zips,
`state.rs` stores state, `plan.rs` does the
three-way planning, `apply.rs` handles download, backup, apply and rollback,
`session.rs` resolves sources and scans for duplicates, `net.rs` handles HTTP
and the Modrinth API, `flame_key.rs` fetches the CurseForge key, and `tui/`
is the interface (`home.rs` home screen and flows, `plan_view.rs` plan review,
`input.rs` text input with path completion).
