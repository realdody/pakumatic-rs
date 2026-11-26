# TODO: CurseForge modpack support

Status: **not started.** Updating works only for Modrinth `.mrpack` packs.
Only the API key retrieval is done (`pakumatic flame-key`, `src/flame_key.rs`).

The planner (`plan.rs`), apply/backup/rollback (`apply.rs`) and state
(`state.rs`) don't depend on the pack format. They work on `mrpack::Pack` /
`PackFile`. A CurseForge reader only has to produce a `Pack`; most of the work
is reading the manifest and resolving it.

## 1. Read the CurseForge pack (`src/curseforge.rs`, new)

A CurseForge pack is a zip containing `manifest.json`:

```json
{
  "minecraft": {
    "version": "1.20.1",
    "modLoaders": [{ "id": "forge-47.2.0", "primary": true }]
  },
  "manifestType": "minecraftModpack",
  "manifestVersion": 1,
  "name": "My Pack",
  "version": "1.4.0",
  "files": [{ "projectID": 238222, "fileID": 4712345, "required": true }],
  "overrides": "overrides"
}
```

- [ ] Parse it with serde. Check `manifestType == "minecraftModpack"`.
- [ ] The overrides folder name comes from `"overrides"`; don't hardcode it.
      Read it into `Pack::overrides`, the same way `mrpack::read_pack` does,
      and run every path through `util::sanitize_rel_path`. Skip `.pakumatic/`.
- [ ] Convert `modLoaders[].id` into `dependencies`. `forge-47.2.0` becomes
      `forge: 47.2.0`. Do the same for `neoforge-`, `fabric-` and `quilt-`.
      Use the dependency keys the mrpack reader uses (`fabric-loader`,
      `quilt-loader`, `forge`, `neoforge`, `minecraft`) so
      `session::loader_hints` works unchanged.
- [ ] Skip entries with `required: false`, or mark them `optional`. Prism shows
      an optional-mods dialog for these.
- [ ] Packs often ship `modlist.html`. Ignore it.

## 2. Resolve the files through the API

The manifest has no file names, hashes or URLs.

- [ ] `POST https://api.curseforge.com/v1/mods/files` with body
      `{"fileIds": [...]}` and header `x-api-key: <key>`. Get the key from
      `flame_key::cached()`. If it's missing, tell the user to run
      `pakumatic flame-key`.
- [ ] Each file in the response has `fileName`, `fileLength`, `downloadUrl`
      (can be null, see section 3), `hashes` (`algo` 1 = sha1, 2 = md5), and
      `modId`.
- [ ] The target folder depends on the project's class, not on the file:
      `POST /v1/mods` with `{"modIds": [...]}`, then map `classId` to a folder.
      6 = `mods/`, 12 = `resourcepacks/`, 6552 = `shaderpacks/`,
      4546 = customization. Check these IDs against the API before relying on
      them. Prism does this in `FlameInstanceCreationTask.cpp` / `FileResolvingTask.cpp`.
- [ ] Hashes: CurseForge gives **sha1/md5, not sha512**. `PackFile`, the stored
      state and `apply::verify` currently require sha512. Options:
  - compute sha512 after download and record that (simplest; the planner
    compares hashes taken from disk anyway), or
  - make `PackFile` carry a list of hashes in any algorithm.
  Downloads still have to be checked against the given sha1.
- [ ] Identity: `curseforge:<projectID>`. Add it next to `modrinth:` in
      `mrpack::identity_for` (or set it directly when building the `PackFile`)
      so updated/renamed jars match. Prism matches CurseForge files by
      projectID and fileID.
- [ ] Add an `x-api-key` header to `net::Http` for `api.curseforge.com` only.
      Never send the key to other hosts.

## 3. Blocked downloads

Some mod authors disable third-party distribution, and then `downloadUrl` is
`null`. Prism shows a "blocked mods" dialog: the user downloads the files in a
browser, and Prism watches the Downloads folder and matches them by hash.

- [ ] Collect every blocked file. Before changing anything, check:
  - the server already has a file with the same sha1 → reuse it,
  - a folder from `--blocked-dir <path>` (e.g. `~/Downloads`) contains a file
    with that sha1 → copy it.
- [ ] If any are still missing: list the project/file page URLs
      (`https://www.curseforge.com/minecraft/mc-mods/<slug>/files/<fileID>`)
      and **abort before touching the server**. That matches how failed
      downloads already behave in `apply::download_all`.
- [ ] TUI: a screen listing the blocked mods, with a rescan key.

## 4. Sources, version picker, CLI

- [ ] `session::Source::CurseForge { project, file }` parsed from
      `curseforge:<projectID|slug>[@<fileID>]`, plus a local `.zip` (detect
      `manifest.json` vs `modrinth.index.json` in `session::load`).
- [ ] Version list: `GET /v1/mods/{modId}/files` (paginated, `index`/`pageSize`).
      Pack downloads may themselves be blocked; handle it the same way.
- [ ] Record `project` in `state::PackMeta`, with a provider field
      (`modrinth`/`curseforge`), so `pakumatic update` with no `--pack` knows
      which API to ask. Keep reading old `state.json` files that lack the
      field (serde default).
- [ ] Generalise the TUI version picker (`tui.rs`, `net::Version`) over both
      providers.

## 5. Duplicate detection for hand-added mods

The Modrinth path is `session::scan_untracked` → `net::projects_by_sha1`.

- [ ] CurseForge uses **MurmurHash2 fingerprints** with whitespace bytes
      (9, 10, 13, 32) removed before hashing, seed 1:
      `POST /v1/fingerprints` with `{"fingerprints": [...]}` → `exactMatches[].id`
      (the project ID). Prism has the implementation in
      `launcher/modplatform/helpers/HashUtils.cpp`.
- [ ] Return `curseforge:<id>` identities so `plan_index` can match them.
      `replaces` currently compares Modrinth project IDs only; generalise it to
      full identity strings.

## 6. Tests

Extend the `FakeNet` pattern in `src/tests.rs`:

- [ ] Build a CurseForge zip in memory and fake `/v1/mods/files`,
      `/v1/mods` and `/v1/fingerprints`.
- [ ] Repeat the scenarios from `update_preserves_user_changes_and_rolls_back`
      for a CurseForge pack.
- [ ] Blocked file: present in `--blocked-dir` → installed; missing → error
      and the server is untouched.
- [ ] The key is sent only to the CurseForge host.
- [ ] Old `state.json` without the provider field still loads.

## Notes

- The key offsets in `flame_key.rs` go stale when the CurseForge app updates.
  To get fresh ones, see the README section "CurseForge API key".
- CurseForge's API docs: https://docs.curseforge.com/rest-api/
- The response formats above are from memory and Prism's source