//! End-to-end scenarios against a fake network.

use crate::apply;
use crate::curseforge;
use crate::mrpack::{self, Pack};
use crate::net::Fetcher;
use crate::plan::{self, Choice, Status};
use crate::session::{self, Loaded, Options};
use crate::state::{self, Provider};
use crate::util::{curseforge_fingerprint, sha1_hex, sha512_hex};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
struct FakeNet {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    projects: BTreeMap<String, String>, // sha1 -> Modrinth project
    // CurseForge API
    cf_files: Mutex<BTreeMap<u64, Value>>,
    cf_mods: Mutex<BTreeMap<u64, Value>>,
    cf_fingerprints: BTreeMap<u32, u64>, // fingerprint -> project ID
    no_cf_key: bool,
    /// URLs the CurseForge key was sent to.
    keyed: Mutex<Vec<String>>,
}

impl FakeNet {
    fn url_for(&self, project: &str, name: &str, data: &[u8]) -> String {
        // projects starting with '~' simulate non-Modrinth hosts (no project id in URL)
        let url = if project.starts_with('~') {
            format!("https://example.com/{}/{name}", &sha1_hex(data)[..8])
        } else {
            format!(
                "https://cdn.modrinth.com/data/{project}/versions/{}/{name}",
                &sha1_hex(data)[..8]
            )
        };
        self.files
            .lock()
            .unwrap()
            .insert(url.clone(), data.to_vec());
        url
    }
}

impl Fetcher for FakeNet {
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        self.files
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| anyhow!("404 {url}"))
    }
    fn post_json(&self, _url: &str, body: &Value) -> Result<Value> {
        let mut out = serde_json::Map::new();
        for h in body["hashes"].as_array().unwrap() {
            let h = h.as_str().unwrap();
            if let Some(p) = self.projects.get(h) {
                out.insert(h.to_string(), json!({ "project_id": p }));
            }
        }
        Ok(Value::Object(out))
    }
    fn cf_post(&self, url: &str, body: &Value) -> Result<Value> {
        if self.no_cf_key {
            bail!("{}", crate::net::NO_CF_KEY);
        }
        self.keyed.lock().unwrap().push(url.to_string());
        let path = url
            .strip_prefix(&curseforge::api_base())
            .ok_or_else(|| anyhow!("not the CurseForge API: {url}"))?;
        let ids = |key: &str| -> Vec<u64> {
            body[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap())
                .collect()
        };
        let pick = |map: &Mutex<BTreeMap<u64, Value>>, ids: Vec<u64>| {
            let map = map.lock().unwrap();
            let found: Vec<Value> = ids.iter().filter_map(|i| map.get(i).cloned()).collect();
            json!({ "data": found })
        };
        match path {
            "/v1/mods/files" => Ok(pick(&self.cf_files, ids("fileIds"))),
            "/v1/mods" => Ok(pick(&self.cf_mods, ids("modIds"))),
            "/v1/fingerprints" => {
                let matches: Vec<Value> = body["fingerprints"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|fp| {
                        let fp = fp.as_u64()? as u32;
                        let id = self.cf_fingerprints.get(&fp)?;
                        Some(json!({ "id": id, "file": { "fileFingerprint": fp } }))
                    })
                    .collect();
                Ok(json!({ "data": { "exactMatches": matches } }))
            }
            _ => bail!("404 {url}"),
        }
    }
    fn cf_get(&self, url: &str) -> Result<Value> {
        self.keyed.lock().unwrap().push(url.to_string());
        let path = url
            .strip_prefix(&format!("{}/v1/mods/", curseforge::api_base()))
            .ok_or_else(|| anyhow!("404 {url}"))?;
        let (id, rest) = path.split_once(['/', '?']).unwrap_or((path, ""));
        let id: u64 = id.parse()?;
        if rest.starts_with("files") {
            // the project's file list (client packs + server packs)
            let files: Vec<Value> = self
                .cf_files
                .lock()
                .unwrap()
                .values()
                .filter(|f| f["modId"] == id)
                .cloned()
                .collect();
            let n = files.len();
            return Ok(json!({ "data": files, "pagination": { "totalCount": n } }));
        }
        let m = self.cf_mods.lock().unwrap().get(&id).cloned();
        Ok(json!({ "data": m.ok_or_else(|| anyhow!("404 {url}"))? }))
    }
    fn has_cf_key(&self) -> bool {
        !self.no_cf_key
    }
}

struct Mod<'a> {
    project: &'a str,
    name: &'a str,
    content: &'a str,
}

type Builder = fn(&FakeNet, &str, &[Mod], &[(&str, &str)]) -> Pack;

fn build_pack(net: &FakeNet, version: &str, mods: &[Mod], overrides: &[(&str, &str)]) -> Pack {
    let files: Vec<Value> = mods
        .iter()
        .map(|m| {
            let data = m.content.as_bytes();
            json!({
                "path": format!("mods/{}", m.name),
                "hashes": { "sha512": sha512_hex(data), "sha1": sha1_hex(data) },
                "env": { "client": "required", "server": "required" },
                "downloads": [net.url_for(m.project, m.name, data)],
                "fileSize": data.len(),
            })
        })
        .collect();
    let index = json!({
        "formatVersion": 1, "game": "minecraft", "versionId": version, "name": "Test Pack",
        "files": files, "dependencies": { "minecraft": "1.21.1", "fabric-loader": format!("0.16.{version}") },
    });
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("modrinth.index.json", opt).unwrap();
        zip.write_all(index.to_string().as_bytes()).unwrap();
        for (p, c) in overrides {
            zip.start_file(format!("overrides/{p}"), opt).unwrap();
            zip.write_all(c.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    mrpack::read_pack_bytes(buf.get_ref()).unwrap()
}

/// CurseForge project ID for a test project name.
fn cf_id(project: &str) -> u64 {
    1000 + project.bytes().fold(0u64, |a, b| a * 256 + b as u64)
}

/// A CurseForge pack zip; registers its files/projects with the fake API.
/// Jars named `blocked-*` have no download URL (third-party downloads off).
fn cf_zip(net: &FakeNet, version: &str, mods: &[Mod], overrides: &[(&str, &str)]) -> Vec<u8> {
    let mut entries = Vec::new();
    for m in mods {
        let data = m.content.as_bytes();
        let pid = cf_id(m.project);
        let fid = u64::from_str_radix(&sha1_hex(data)[..8], 16).unwrap();
        let url = if m.name.starts_with("blocked-") {
            Value::Null
        } else {
            let url = format!("https://edge.forgecdn.net/files/{fid}/{}", m.name);
            net.files.lock().unwrap().insert(url.clone(), data.to_vec());
            json!(url)
        };
        net.cf_files.lock().unwrap().insert(
            fid,
            json!({
                "id": fid, "modId": pid, "displayName": m.name, "fileName": m.name,
                "fileLength": data.len(), "downloadUrl": url,
                "hashes": [{ "value": "0123", "algo": 2 }, { "value": sha1_hex(data), "algo": 1 }],
            }),
        );
        let slug = format!("mod-{}", m.project.to_lowercase());
        net.cf_mods.lock().unwrap().insert(
            pid,
            json!({
                "id": pid, "name": m.project, "slug": slug, "classId": 6,
                "links": { "websiteUrl": format!("https://www.curseforge.com/minecraft/mc-mods/{slug}") },
            }),
        );
        entries.push(json!({ "projectID": pid, "fileID": fid, "required": true }));
    }
    let manifest = json!({
        "minecraft": { "version": "1.21.1", "modLoaders": [{ "id": format!("fabric-0.16.{version}"), "primary": true }] },
        "manifestType": "minecraftModpack", "manifestVersion": 1,
        "name": "Test Pack", "version": version, "author": "me",
        "files": entries, "overrides": "my-overrides",
    });
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", opt).unwrap();
        zip.write_all(manifest.to_string().as_bytes()).unwrap();
        zip.start_file("modlist.html", opt).unwrap();
        zip.write_all(b"<ul></ul>").unwrap();
        for (p, c) in overrides {
            zip.start_file(format!("my-overrides/{p}"), opt).unwrap();
            zip.write_all(c.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

fn build_cf_pack(net: &FakeNet, version: &str, mods: &[Mod], overrides: &[(&str, &str)]) -> Pack {
    let bytes = cf_zip(net, version, mods, overrides);
    let l = session::read_any(net, &bytes).unwrap();
    assert_eq!(l.meta.provider, Provider::CurseForge);
    assert!(
        l.warnings.iter().any(|w| w.contains("client pack")),
        "client packs are flagged"
    );
    l.pack
}

/// A server-files zip like CurseForge packs attach: everything in one
/// top-level folder, plus a loader installer and start script.
fn server_zip(version: &str, mods: &[Mod], overrides: &[(&str, &str)]) -> Vec<u8> {
    let top = format!("ServerFiles-{version}");
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opt = zip::write::SimpleFileOptions::default();
        for m in mods {
            zip.start_file(format!("{top}/mods/{}", m.name), opt)
                .unwrap();
            zip.write_all(m.content.as_bytes()).unwrap();
        }
        for (p, c) in overrides {
            zip.start_file(format!("{top}/{p}"), opt).unwrap();
            zip.write_all(c.as_bytes()).unwrap();
        }
        zip.start_file(format!("{top}/neoforge-21.1.{version}-installer.jar"), opt)
            .unwrap();
        zip.write_all(&[0, 1, 2, 3]).unwrap();
        zip.start_file(format!("{top}/startserver.sh"), opt)
            .unwrap();
        zip.write_all(b"#!/bin/sh\nMINECRAFT_VERSION=1.21.1\n")
            .unwrap();
        zip.finish().unwrap();
    }
    buf.into_inner()
}

/// Server zips are read from disk; keep them for the whole test run.
fn kept_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().unwrap().keep())
        .clone()
}

fn build_server_pack(
    net: &FakeNet,
    version: &str,
    mods: &[Mod],
    overrides: &[(&str, &str)],
) -> Pack {
    let bytes = server_zip(version, mods, overrides);
    // A folder per call: parallel tests build identical zips.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = kept_dir().join(n.to_string());
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("ServerFiles-{version}.zip"));
    fs::write(&path, &bytes).unwrap();
    let l = session::read_path(net, &path).unwrap();
    assert!(l.warnings.is_empty());
    l.pack
}

fn loaded(p: &Pack) -> Loaded {
    Loaded {
        pack: p.clone(),
        meta: state::PackMeta {
            name: p.name.clone(),
            version_id: p.version_id.clone(),
            ..Default::default()
        },
        warnings: Vec::new(),
    }
}

fn opts(lookup: bool) -> Options {
    Options {
        lookup,
        blocked_dirs: Vec::new(),
    }
}

fn update(root: &Path, net: &FakeNet, p: &Pack) -> plan::Plan {
    let plan = session::prepare(root, net, loaded(p), None, &opts(true)).unwrap();
    apply::apply(root, &plan, net, &|_| {}).unwrap();
    plan
}

fn read(root: &Path, p: &str) -> Option<String> {
    fs::read_to_string(root.join(p)).ok()
}

fn v1(net: &FakeNet, build: Builder) -> Pack {
    build(
        net,
        "1",
        &[
            Mod {
                project: "A",
                name: "a-1.jar",
                content: "a1",
            },
            Mod {
                project: "B",
                name: "b-1.jar",
                content: "b1",
            },
            Mod {
                project: "C",
                name: "c-1.jar",
                content: "c1",
            },
            Mod {
                project: "D",
                name: "d-1.jar",
                content: "d1",
            },
            Mod {
                project: "F",
                name: "f-1.jar",
                content: "f1",
            },
        ],
        &[
            ("config/x.toml", "a=1\nb=2\nc=3\n"),
            ("config/y.toml", "y=1\n"),
            ("config/z.toml", "z=1\n"),
            ("config/old.toml", "old\n"),
        ],
    )
}

fn v2(net: &FakeNet, build: Builder) -> Pack {
    build(
        net,
        "2",
        &[
            Mod {
                project: "A",
                name: "a-2.jar",
                content: "a2",
            },
            Mod {
                project: "B",
                name: "b-2.jar",
                content: "b2",
            },
            Mod {
                project: "C",
                name: "c-2.jar",
                content: "c2",
            },
            Mod {
                project: "E",
                name: "e-1.jar",
                content: "e1",
            },
            Mod {
                project: "F",
                name: "f-1.jar",
                content: "f1",
            },
        ],
        &[
            ("config/x.toml", "a=1\nb=2\nc=30\n"),
            ("config/y.toml", "y=2\n"),
            ("config/z.toml", "z=1\n"),
            ("config/w.toml", "w=1\n"),
        ],
    )
}

fn preserves_user_changes_and_rolls_back(build: Builder) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut net = FakeNet::default();
    net.projects.insert(sha1_hex(b"mine"), "MINE".into());

    let p1 = v1(&net, build);
    update(root, &net, &p1);
    assert_eq!(read(root, "mods/a-1.jar").as_deref(), Some("a1"));
    assert_eq!(
        read(root, "config/x.toml").as_deref(),
        Some("a=1\nb=2\nc=3\n")
    );

    // --- the server owner customises things
    fs::remove_file(root.join("mods/b-1.jar")).unwrap();
    fs::rename(
        root.join("mods/c-1.jar"),
        root.join("mods/c-1.jar.disabled"),
    )
    .unwrap();
    fs::remove_file(root.join("mods/f-1.jar")).unwrap();
    fs::write(root.join("mods/mine.jar"), "mine").unwrap();
    fs::write(root.join("config/x.toml"), "a=10\nb=2\nc=3\n").unwrap();
    fs::write(root.join("config/y.toml"), "y=mine\n").unwrap();
    fs::write(root.join("config/old.toml"), "old-edited\n").unwrap();
    fs::write(root.join("server.properties"), "motd=hi\n").unwrap();

    let p2 = v2(&net, build);
    let plan = update(root, &net, &p2);
    let status = |p: &str| {
        plan.items
            .iter()
            .find(|i| i.path == p)
            .map(|i| (i.status, i.choice))
            .unwrap()
    };
    assert_eq!(status("mods/a-2.jar"), (Status::Update, Choice::Pack));
    assert_eq!(status("mods/b-2.jar"), (Status::Preserved, Choice::Mine));
    assert_eq!(status("mods/d-1.jar"), (Status::Remove, Choice::Pack));
    assert_eq!(status("config/x.toml"), (Status::Update, Choice::Merge));
    assert_eq!(status("config/y.toml"), (Status::Conflict, Choice::Mine));
    assert_eq!(status("config/old.toml"), (Status::Preserved, Choice::Mine));

    // mods
    assert!(!root.join("mods/a-1.jar").exists());
    assert_eq!(read(root, "mods/a-2.jar").as_deref(), Some("a2"));
    assert!(
        !root.join("mods/b-1.jar").exists() && !root.join("mods/b-2.jar").exists(),
        "removal kept"
    );
    assert!(!root.join("mods/c-1.jar.disabled").exists());
    assert_eq!(
        read(root, "mods/c-2.jar.disabled").as_deref(),
        Some("c2"),
        "stays disabled"
    );
    assert!(!root.join("mods/c-2.jar").exists());
    assert!(!root.join("mods/d-1.jar").exists(), "dropped by pack");
    assert_eq!(read(root, "mods/e-1.jar").as_deref(), Some("e1"));
    assert!(
        !root.join("mods/f-1.jar").exists(),
        "unchanged + removed stays removed"
    );
    assert_eq!(
        read(root, "mods/mine.jar").as_deref(),
        Some("mine"),
        "user mod untouched"
    );
    // configs
    assert_eq!(
        read(root, "config/x.toml").as_deref(),
        Some("a=10\nb=2\nc=30\n"),
        "3-way merge"
    );
    assert_eq!(read(root, "config/y.toml").as_deref(), Some("y=mine\n"));
    assert_eq!(read(root, "config/w.toml").as_deref(), Some("w=1\n"));
    assert_eq!(
        read(root, "config/old.toml").as_deref(),
        Some("old-edited\n")
    );
    assert_eq!(
        read(root, "server.properties").as_deref(),
        Some("motd=hi\n")
    );

    // a third run with the same pack is a no-op
    let again = session::prepare(root, &net, loaded(&p2), None, &opts(true)).unwrap();
    let actionable: Vec<_> = again
        .items
        .iter()
        .filter(|i| i.is_actionable())
        .map(|i| &i.path)
        .collect();
    assert!(actionable.is_empty(), "unexpected work: {actionable:?}");

    // rollback restores the pre-update server exactly
    apply::rollback(root).unwrap();
    assert_eq!(read(root, "mods/a-1.jar").as_deref(), Some("a1"));
    assert!(!root.join("mods/a-2.jar").exists());
    assert!(!root.join("mods/e-1.jar").exists());
    assert_eq!(read(root, "mods/c-1.jar.disabled").as_deref(), Some("c1"));
    assert_eq!(read(root, "mods/d-1.jar").as_deref(), Some("d1"));
    assert_eq!(
        read(root, "config/x.toml").as_deref(),
        Some("a=10\nb=2\nc=3\n")
    );
    assert!(!root.join("config/w.toml").exists());
    assert_eq!(state::load(root).unwrap().unwrap().pack.version_id, "1");
}

#[test]
fn update_preserves_user_changes_and_rolls_back() {
    preserves_user_changes_and_rolls_back(build_pack);
}

#[test]
fn curseforge_update_preserves_user_changes_and_rolls_back() {
    preserves_user_changes_and_rolls_back(build_cf_pack);
}

#[test]
fn server_pack_update_preserves_user_changes_and_rolls_back() {
    preserves_user_changes_and_rolls_back(build_server_pack);
}

#[test]
fn server_pack_contents() {
    let net = FakeNet::default();
    let p = v1(&net, build_server_pack);
    // top-level folder stripped; jars are index files, configs overrides
    let paths: Vec<&str> = p.files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"mods/a-1.jar"), "{paths:?}");
    assert!(paths.contains(&"neoforge-21.1.1-installer.jar"));
    assert!(p.overrides.contains_key("config/x.toml"));
    assert!(p.overrides.contains_key("startserver.sh"));
    assert_eq!(p.dependencies["neoforge"], "21.1.1");
    assert_eq!(p.dependencies["minecraft"], "1.21.1");
    let a = p.files.iter().find(|f| f.path == "mods/a-1.jar").unwrap();
    assert!(a.urls[0].starts_with("zip:"));
    assert_eq!(
        crate::serverpack::read_zip_url(&a.urls[0])
            .unwrap()
            .unwrap(),
        b"a1"
    );
}

#[test]
fn curseforge_version_uses_its_server_pack() {
    let net = FakeNet::default();
    let project = 777_001;
    // the client pack ships a client-only mod; the server pack doesn't
    let client = cf_zip(
        &net,
        "1",
        &[Mod {
            project: "SODIUM",
            name: "sodium-1.jar",
            content: "s1",
        }],
        &[],
    );
    let server = server_zip(
        "1",
        &[Mod {
            project: "A",
            name: "a-1.jar",
            content: "a1",
        }],
        &[("config/x.toml", "x=1\n")],
    );
    let (client_id, server_id) = (5_001u64, 5_002u64);
    let server_url = "https://edge.forgecdn.net/files/5002/ServerFiles-1.0.0.zip";
    let client_url = "https://edge.forgecdn.net/files/5001/Pack-1.0.0.zip";
    net.files
        .lock()
        .unwrap()
        .insert(server_url.into(), server.clone());
    net.files
        .lock()
        .unwrap()
        .insert(client_url.into(), client.clone());
    let file =
        |id: u64, name: &str, url: &str, data: &[u8], server_of: Option<u64>, is_server: bool| {
            json!({
                "id": id, "modId": project, "displayName": name, "fileName": format!("{name}.zip"),
                "fileLength": data.len(), "downloadUrl": url, "fileDate": "2026-01-01T00:00:00Z",
                "releaseType": 1, "gameVersions": ["NeoForge", "1.21.1"],
                "hashes": [{ "value": sha1_hex(data), "algo": 1 }],
                "serverPackFileId": server_of, "isServerPack": is_server,
            })
        };
    net.cf_files.lock().unwrap().insert(
        client_id,
        file(
            client_id,
            "My Pack-1.0.0",
            client_url,
            &client,
            Some(server_id),
            false,
        ),
    );
    net.cf_files.lock().unwrap().insert(
        server_id,
        file(
            server_id,
            "ServerFiles-1.0.0",
            server_url,
            &server,
            None,
            true,
        ),
    );
    net.cf_mods.lock().unwrap().insert(
        project,
        json!({ "id": project, "name": "My Pack", "slug": "my-pack", "classId": 4471 }),
    );

    for want in [None, Some(server_id.to_string())] {
        let src = session::Source::CurseForge {
            project: project.to_string(),
            file: want,
        };
        let l = session::load(&net, &src, &[]).unwrap();
        assert!(l.warnings.is_empty(), "{:?}", l.warnings);
        assert_eq!(l.pack.name, "My Pack");
        assert_eq!(l.pack.version_id, "1.0.0");
        assert_eq!(l.pack.dependencies["minecraft"], "1.21.1");
        assert_eq!(l.pack.dependencies["neoforge"], "21.1.1");
        let paths: Vec<&str> = l.pack.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"mods/a-1.jar"), "{paths:?}");
        assert!(
            !paths.contains(&"mods/sodium-1.jar"),
            "client-only mod left out"
        );
        assert_eq!(l.meta.provider, Provider::CurseForge);
        assert_eq!(l.meta.project.as_deref(), Some("777001"));
        assert_eq!(l.meta.provider_version.as_deref(), Some("5001"));
    }

    // install it, then re-adopting replaces the record
    let dir = tempfile::tempdir().unwrap();
    let src = session::Source::CurseForge {
        project: project.to_string(),
        file: None,
    };
    let l = session::load(&net, &src, &[]).unwrap();
    let plan = session::prepare(dir.path(), &net, l, None, &opts(false)).unwrap();
    apply::apply(dir.path(), &plan, &net, &|_| {}).unwrap();
    assert_eq!(read(dir.path(), "mods/a-1.jar").as_deref(), Some("a1"));
    assert_eq!(read(dir.path(), "config/x.toml").as_deref(), Some("x=1\n"));
    let l = session::load(&net, &src, &[]).unwrap();
    assert!(session::adopt(dir.path(), l, false).is_err());
    let l = session::load(&net, &src, &[]).unwrap();
    assert!(session::adopt(dir.path(), l, true).is_ok());
}

#[test]
fn user_added_mod_is_replaced_when_pack_adopts_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut net = FakeNet::default();
    update(root, &net, &v1(&net, build_pack));
    // user installed project E themselves, an older version
    fs::write(root.join("mods/e-0.9.jar"), "e0").unwrap();
    net.projects.insert(sha1_hex(b"e0"), "E".into());
    let plan = update(root, &net, &v2(&net, build_pack));
    let e = plan
        .items
        .iter()
        .find(|i| i.path == "mods/e-1.jar")
        .unwrap();
    assert_eq!(e.status, Status::Update);
    assert!(!root.join("mods/e-0.9.jar").exists());
    assert!(root.join("mods/e-1.jar").exists());
}

#[test]
fn curseforge_fingerprint_finds_user_added_mod() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut net = FakeNet::default();
    update(root, &net, &v1(&net, build_cf_pack));
    // "e 0" fingerprints the same as "e0": whitespace is ignored
    fs::write(root.join("mods/e-0.9.jar"), "e 0").unwrap();
    net.cf_fingerprints
        .insert(curseforge_fingerprint(b"e0"), cf_id("E"));
    let plan = update(root, &net, &v2(&net, build_cf_pack));
    let e = plan
        .items
        .iter()
        .find(|i| i.path == "mods/e-1.jar")
        .unwrap();
    assert_eq!(e.status, Status::Update, "{}", e.note);
    assert!(!root.join("mods/e-0.9.jar").exists());
    assert!(root.join("mods/e-1.jar").exists());
}

#[test]
fn curseforge_pack_contents_and_key_scope() {
    let net = FakeNet::default();
    let p = v1(&net, build_cf_pack);
    assert_eq!(p.version_id, "1");
    assert_eq!(p.dependencies["minecraft"], "1.21.1");
    assert_eq!(p.dependencies["fabric-loader"], "0.16.1");
    assert_eq!(p.files.len(), 5);
    let a = p.files.iter().find(|f| f.path == "mods/a-1.jar").unwrap();
    assert_eq!(a.identity(), format!("curseforge:{}", cf_id("A")));
    assert_eq!(a.hashes.sha1, sha1_hex(b"a1"));
    assert!(a.hashes.sha512.is_empty());
    // overrides folder name comes from the manifest; modlist.html is ignored
    assert_eq!(p.overrides.len(), 4);
    assert!(p.overrides.contains_key("config/x.toml"));
    // the key went only to the API, downloads are plain requests
    let keyed = net.keyed.lock().unwrap();
    assert!(!keyed.is_empty());
    assert!(
        keyed
            .iter()
            .all(|u| u.starts_with(&format!("{}/v1/", curseforge::api_base())))
    );
}

#[test]
fn curseforge_without_key_asks_for_flame_key() {
    let net = FakeNet {
        no_cf_key: true,
        ..Default::default()
    };
    let bytes = cf_zip(&net, "1", &[], &[]);
    let Err(err) = session::read_any(&net, &bytes) else {
        panic!("expected an error")
    };
    assert!(
        format!("{err:#}").contains("pakumatic flame-key"),
        "{err:#}"
    );
}

#[test]
fn local_curseforge_zip_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    let path = dir.path().join("pack.zip");
    fs::write(&path, cf_zip(&net, "7", &[], &[("config/a.txt", "a")])).unwrap();
    let loaded = session::load(&net, &session::Source::parse(path.to_str().unwrap()), &[]).unwrap();
    assert_eq!(loaded.meta.provider, Provider::CurseForge);
    assert_eq!(loaded.pack.version_id, "7");
}

fn blocked_v2(net: &FakeNet) -> Pack {
    build_cf_pack(
        net,
        "2",
        &[
            Mod {
                project: "A",
                name: "blocked-a-2.jar",
                content: "a2",
            },
            Mod {
                project: "B",
                name: "b-1.jar",
                content: "b1",
            },
        ],
        &[],
    )
}

fn blocked_v1(net: &FakeNet) -> Pack {
    build_cf_pack(
        net,
        "1",
        &[
            Mod {
                project: "A",
                name: "a-1.jar",
                content: "a1",
            },
            Mod {
                project: "B",
                name: "b-1.jar",
                content: "b1",
            },
        ],
        &[],
    )
}

fn prepare_with(root: &Path, net: &FakeNet, p: &Pack, dirs: Vec<PathBuf>) -> plan::Plan {
    let o = Options {
        lookup: false,
        blocked_dirs: dirs,
    };
    session::prepare(root, net, loaded(p), None, &o).unwrap()
}

#[test]
fn blocked_download_missing_leaves_server_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let downloads = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    update(root, &net, &blocked_v1(&net));

    let backups = apply::list_backups(root).len();
    let p2 = blocked_v2(&net);
    let plan = prepare_with(root, &net, &p2, vec![downloads.path().to_path_buf()]);
    let missing = apply::missing_blocked(root, &plan);
    assert_eq!(missing.len(), 1);
    assert_eq!(
        missing[0].page.as_deref(),
        Some(
            format!(
                "https://www.curseforge.com/minecraft/mc-mods/mod-a/files/{}",
                u64::from_str_radix(&sha1_hex(b"a2")[..8], 16).unwrap()
            )
            .as_str()
        )
    );
    let err = apply::apply(root, &plan, &net, &|_| {}).unwrap_err();
    assert!(format!("{err:#}").contains("mods/blocked-a-2.jar"));
    assert_eq!(read(root, "mods/a-1.jar").as_deref(), Some("a1"));
    assert!(!root.join("mods/blocked-a-2.jar").exists());
    assert_eq!(state::load(root).unwrap().unwrap().pack.version_id, "1");
    assert_eq!(
        apply::list_backups(root).len(),
        backups,
        "no backup was even started"
    );
}

#[test]
fn blocked_download_found_in_blocked_dir_is_installed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let downloads = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    update(root, &net, &blocked_v1(&net));
    // the browser saved it under another name; it's matched by hash
    fs::write(downloads.path().join("blocked-a-2 (1).jar"), "a2").unwrap();
    fs::write(downloads.path().join("other.jar"), "zz").unwrap();

    let p2 = blocked_v2(&net);
    let plan = prepare_with(root, &net, &p2, vec![downloads.path().to_path_buf()]);
    assert!(apply::missing_blocked(root, &plan).is_empty());
    apply::apply(root, &plan, &net, &|_| {}).unwrap();
    assert_eq!(read(root, "mods/blocked-a-2.jar").as_deref(), Some("a2"));
    assert!(!root.join("mods/a-1.jar").exists());
    assert_eq!(state::load(root).unwrap().unwrap().pack.version_id, "2");
}

#[test]
fn blocked_download_already_on_server_is_reused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    update(root, &net, &blocked_v1(&net));
    // the owner dropped the new jar into mods/ by hand already
    fs::write(root.join("mods/manual-a.jar"), "a2").unwrap();
    let p2 = blocked_v2(&net);
    let plan = prepare_with(root, &net, &p2, vec![]);
    assert!(apply::missing_blocked(root, &plan).is_empty());
    apply::apply(root, &plan, &net, &|_| {}).unwrap();
    assert_eq!(read(root, "mods/blocked-a-2.jar").as_deref(), Some("a2"));
    assert!(
        !root.join("mods/manual-a.jar").exists(),
        "no duplicate left behind"
    );
    assert!(!root.join("mods/a-1.jar").exists());
    // and rollback brings the hand-placed copy back
    apply::rollback(root).unwrap();
    assert_eq!(read(root, "mods/manual-a.jar").as_deref(), Some("a2"));
}

#[test]
fn failed_download_leaves_server_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    update(root, &net, &v1(&net, build_pack));
    let p2 = v2(&net, build_pack);
    net.files
        .lock()
        .unwrap()
        .retain(|u, _| !u.ends_with("e-1.jar"));
    let plan = session::prepare(root, &net, loaded(&p2), None, &opts(false)).unwrap();
    assert!(apply::apply(root, &plan, &net, &|_| {}).is_err());
    assert!(root.join("mods/a-1.jar").exists());
    assert!(!root.join("mods/a-2.jar").exists());
    assert_eq!(state::load(root).unwrap().unwrap().pack.version_id, "1");
}

#[test]
fn adoption_with_base_detects_edits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    // installed by hand (e.g. via Prism export / server pack), no state file
    let p1 = v1(&net, build_pack);
    update(root, &net, &p1);
    fs::remove_dir_all(root.join(".pakumatic")).unwrap();
    fs::write(root.join("config/x.toml"), "a=10\nb=2\nc=3\n").unwrap();

    let plan = session::prepare(
        root,
        &net,
        loaded(&v2(&net, build_pack)),
        Some(p1),
        &opts(false),
    )
    .unwrap();
    let x = plan
        .items
        .iter()
        .find(|i| i.path == "config/x.toml")
        .unwrap();
    assert_eq!(x.choice, Choice::Merge);
    let a = plan
        .items
        .iter()
        .find(|i| i.path == "mods/a-2.jar")
        .unwrap();
    assert_eq!(a.status, Status::Update);
}

#[test]
fn no_base_treats_differences_as_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::write(root.join("config/x.toml"), "mine\n").unwrap();
    let plan = session::prepare(
        root,
        &net,
        loaded(&v1(&net, build_pack)),
        None,
        &opts(false),
    )
    .unwrap();
    let x = plan
        .items
        .iter()
        .find(|i| i.path == "config/x.toml")
        .unwrap();
    assert_eq!(x.status, Status::Conflict);
    assert!(!plan.warnings.is_empty());
}

#[test]
fn renamed_jars_without_project_ids_keep_user_choices() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    let p1 = build_pack(
        &net,
        "1",
        &[
            Mod {
                project: "~",
                name: "jei-1.20.1-15.0.jar",
                content: "j15",
            },
            Mod {
                project: "~",
                name: "lithium-fabric-0.11.jar",
                content: "l11",
            },
        ],
        &[],
    );
    update(root, &net, &p1);
    fs::remove_file(root.join("mods/jei-1.20.1-15.0.jar")).unwrap();
    fs::rename(
        root.join("mods/lithium-fabric-0.11.jar"),
        root.join("mods/lithium-fabric-0.11.jar.disabled"),
    )
    .unwrap();
    let p2 = build_pack(
        &net,
        "2",
        &[
            Mod {
                project: "~",
                name: "jei-1.20.1-16.0.jar",
                content: "j16",
            },
            Mod {
                project: "~",
                name: "lithium-fabric-0.12.jar",
                content: "l12",
            },
        ],
        &[],
    );
    update(root, &net, &p2);
    assert!(
        !root.join("mods/jei-1.20.1-16.0.jar").exists(),
        "removal preserved across rename"
    );
    assert!(
        root.join("mods/lithium-fabric-0.12.jar.disabled").exists(),
        "disable preserved across rename"
    );
    assert!(!root.join("mods/lithium-fabric-0.11.jar.disabled").exists());
}
