# CurseForge modpack support

Status: **implemented**, tested against a fake API (`src/tests.rs`) and
spot-checked against the live CurseForge API (below).

## Done

1. **Reading packs**: `src/curseforge.rs`. `manifest.json` is parsed and
   `manifestType` is checked. The overrides folder name comes from the
   manifest. Paths are sanitised and `.pakumatic/` is skipped. `modLoaders`
   become the mrpack dependency keys, and `required: false` becomes
   `optional`. `modlist.html` is ignored.
2. **Resolving files**: `POST /v1/mods/files` and `POST /v1/mods`. The class
   maps to a folder: 12 → `resourcepacks`, 6552 → `shaderpacks`,
   17 → `saves`, anything else → `mods`. The identity is
   `curseforge:<projectID>`.
   - Hashes: `PackFile`, `state::IndexRecord` and `plan::Disk` carry a
     `util::Hashes { sha512, sha1 }`. Files are compared by sha512 when both
     sides have it, else by sha1. CurseForge files have only sha1, and files on
     disk always have both. Old `state.json` files (sha512 only) still load.
   - The key goes out through `Fetcher::cf_get` / `cf_post` only. `net::Http`
     refuses any host other than the CurseForge API's (`net::cf_key_allowed`,
     unit-tested).
3. **Blocked downloads** (`downloadUrl: null`): files are found by hash in
   their folder on the server or in `--blocked-dir` (default: the Downloads
   folder). A copy the owner dropped into `mods/` by hand is moved into
   place, so no duplicate is left (`plan::hand_placed_copies`). If anything is
   still missing, apply aborts before backup or any change and lists the file
   pages. The TUI shows a "Manual downloads needed" screen when you press `u`,
   and `r` rescans. Blocked pack zips are handled the same way.
4. **Sources and versions**: `curseforge:<projectID|slug>[@<fileID>]`, and
   local/URL `.zip` files are detected by `session::read_any`.
   `GET /v1/mods/{id}/files` is paginated, and server packs are filtered out.
   `PackMeta` has a `provider` field (old files default to `modrinth`) and
   `provider_version` (alias `modrinth_version`). The TUI picker uses
   `session::PackVersion` for both providers.
5. **Duplicate detection**: `POST /v1/fingerprints` with MurmurHash2 (seed 1,
   whitespace stripped) for CurseForge packs, and Modrinth sha1 lookup for
   Modrinth packs. `replaces` matches full identity strings.
6. **Tests**: the main scenario runs for both formats. Also covered: blocked
   files (missing, in the blocked dir, already on the server), fingerprint
   matching, key scope, no-key error, local zip detection, and old state.

## Server packs

For each version, CurseForge updates use the server files attached to it
(`serverPackFileId`, see `src/serverpack.rs`); the client manifest is a
fallback, with a warning. Checked live on All the Mods 11 0.15.0-beta: 300
mods all matched by fingerprint, NeoForge version detected, no client-only
mods (Sodium etc.).

## Verified against the live API

Checked with `cargo test live_ -- --ignored --nocapture` (needs network and
the key; see the tests at the end of `src/tui/tests.rs`). The pack used was
All the Mods 10.

- [x] Search (`/v1/mods/search`), slug lookup, paginated file list (149
      versions), and pack download.
- [x] Resolving 498 files via `/v1/mods/files` + `/v1/mods`. Class IDs:
      resource packs (12) and shader packs (6552) landed in their folders.
      NeoForge loader id parsed.
- [x] `/v1/fingerprints`: MurmurHash2 of a real jar matched its project.

## Still open

- [ ] Blocked files: the pack above had none. The flow is only tested
      against the fake API.
- [ ] Files whose hashes list no sha1 are rejected (md5 isn't checked).
      See whether these show up in practice.

## Notes

- The key offsets in `flame_key.rs` go stale when the CurseForge app updates;
  see the README section "CurseForge API key".
- CurseForge's API docs: https://docs.curseforge.com/rest-api/
