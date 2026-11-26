//! End-to-end scenarios against a fake network.

use crate::apply;
use crate::mrpack::{self, Pack};
use crate::net::Fetcher;
use crate::plan::{self, Choice, Status};
use crate::session::{self, Loaded};
use crate::state;
use crate::util::{sha1_hex, sha512_hex};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

#[derive(Default)]
struct FakeNet {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    projects: BTreeMap<String, String>, // sha1 -> project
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
}

struct Mod<'a> {
    project: &'a str,
    name: &'a str,
    content: &'a str,
}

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

fn loaded(p: &Pack) -> Loaded {
    Loaded {
        pack: p.clone(),
        meta: state::PackMeta {
            name: p.name.clone(),
            version_id: p.version_id.clone(),
            ..Default::default()
        },
    }
}

fn update(root: &Path, net: &FakeNet, p: &Pack) -> plan::Plan {
    let plan = session::prepare(root, net, loaded(p), None, true).unwrap();
    apply::apply(root, &plan, net, &|_| {}).unwrap();
    plan
}

fn read(root: &Path, p: &str) -> Option<String> {
    fs::read_to_string(root.join(p)).ok()
}

fn v1(net: &FakeNet) -> Pack {
    build_pack(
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

fn v2(net: &FakeNet) -> Pack {
    build_pack(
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

#[test]
fn update_preserves_user_changes_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut net = FakeNet::default();
    net.projects.insert(sha1_hex(b"mine"), "MINE".into());

    let p1 = v1(&net);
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

    let p2 = v2(&net);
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
    let again = session::prepare(root, &net, loaded(&p2), None, true).unwrap();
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
fn user_added_mod_is_replaced_when_pack_adopts_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut net = FakeNet::default();
    update(root, &net, &v1(&net));
    // user installed project E themselves, an older version
    fs::write(root.join("mods/e-0.9.jar"), "e0").unwrap();
    net.projects.insert(sha1_hex(b"e0"), "E".into());
    let plan = update(root, &net, &v2(&net));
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
fn failed_download_leaves_server_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let net = FakeNet::default();
    update(root, &net, &v1(&net));
    let p2 = v2(&net);
    net.files
        .lock()
        .unwrap()
        .retain(|u, _| !u.ends_with("e-1.jar"));
    let plan = session::prepare(root, &net, loaded(&p2), None, false).unwrap();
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
    let p1 = v1(&net);
    update(root, &net, &p1);
    fs::remove_dir_all(root.join(".pakumatic")).unwrap();
    fs::write(root.join("config/x.toml"), "a=10\nb=2\nc=3\n").unwrap();

    let plan = session::prepare(root, &net, loaded(&v2(&net)), Some(p1), false).unwrap();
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
    let plan = session::prepare(root, &net, loaded(&v1(&net)), None, false).unwrap();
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
