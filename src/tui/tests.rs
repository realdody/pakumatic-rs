//! Drive the TUI with key presses and check what it renders (no network:
//! packs come from local files and carry overrides only).

use super::*;
use ratatui::backend::TestBackend;
use std::io::Write;
use std::path::Path;

fn app(root: &Path) -> App {
    let opts = Options {
        lookup: true,
        blocked_dirs: Vec::new(),
    };
    App::new(root.to_path_buf(), None, opts).unwrap()
}

fn screen(app: &mut App) -> String {
    let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    let buf = t.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn press(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        press(app, KeyCode::Char(c));
    }
}

/// Choose the home menu entry whose label contains `label`.
fn choose(app: &mut App, label: &str) {
    let items = app.home_items_for_test();
    let i = items
        .iter()
        .position(|l| l.contains(label))
        .unwrap_or_else(|| panic!("no menu item {label:?} in {items:?}"));
    app.home.menu.select(Some(i));
    press(app, KeyCode::Enter);
}

/// Handle background messages until the app stops loading.
fn settle(app: &mut App) {
    loop {
        if !matches!(app.screen, Screen::Loading(_) | Screen::Applying { .. }) {
            return;
        }
        let msg = app
            .rx
            .recv_timeout(Duration::from_secs(10))
            .expect("background job finished");
        app.on_msg(msg);
    }
}

/// An `.mrpack` with only overrides, so nothing has to be downloaded.
fn mrpack(dir: &Path, version: &str, overrides: &[(&str, &str)]) -> PathBuf {
    let index = serde_json::json!({
        "formatVersion": 1, "game": "minecraft", "versionId": version, "name": "Test Pack",
        "files": [], "dependencies": { "minecraft": "1.21.1" },
    });
    let path = dir.join(format!("pack-{version}.mrpack"));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let opt = zip::write::SimpleFileOptions::default();
    zip.start_file("modrinth.index.json", opt).unwrap();
    zip.write_all(index.to_string().as_bytes()).unwrap();
    for (p, c) in overrides {
        zip.start_file(format!("overrides/{p}"), opt).unwrap();
        zip.write_all(c.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    path
}

/// Pick "Enter a project ID, file path or URL" and enter `path`.
fn enter_pack_path(app: &mut App, path: &Path) {
    press(app, KeyCode::Down);
    press(app, KeyCode::Down);
    press(app, KeyCode::Enter);
    assert!(matches!(app.screen, Screen::Input(_)));
    type_str(app, &path.display().to_string());
    press(app, KeyCode::Enter);
    settle(app);
}

#[test]
fn home_without_record_offers_adopt() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    let s = screen(&mut app);
    assert!(s.contains("No install record yet"), "{s}");
    assert!(s.contains("Adopt the installed pack"), "{s}");
    assert!(s.contains("Install / update from a pack"), "{s}");
    assert!(!s.contains("Roll back"), "{s}");
}

#[test]
fn settings_and_directory_input_with_tab_completion() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("servers").join("alpha")).unwrap();
    let mut app = app(dir.path());

    choose(&mut app, "Duplicate-mod lookup");
    assert!(screen(&mut app).contains("Duplicate-mod lookup: off"));

    choose(&mut app, "Server directory");
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let base = format!("{}/serv", dir.path().display());
    type_str(&mut app, &base);
    press(&mut app, KeyCode::Tab);
    type_str(&mut app, "al");
    press(&mut app, KeyCode::Tab);
    let Screen::Input(i) = &app.screen else {
        panic!("not an input")
    };
    assert!(i.value.ends_with("servers/alpha/"), "{}", i.value);
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.screen, Screen::Home));
    assert!(app.root.ends_with("alpha"));

    // a bad directory is reported in place
    choose(&mut app, "Server directory");
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_str(&mut app, "/does/not/exist");
    press(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("is not a directory"));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.screen, Screen::Home));
}

#[test]
fn adopt_update_and_roll_back_from_the_home_screen() {
    let packs = tempfile::tempdir().unwrap();
    let server = tempfile::tempdir().unwrap();
    let root = server.path();
    let v1 = mrpack(packs.path(), "1", &[("config/a.toml", "a=1\n")]);
    let v2 = mrpack(packs.path(), "2", &[("config/a.toml", "a=2\n")]);
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::write(root.join("config/a.toml"), "a=1\n").unwrap();
    let mut app = app(root);

    // adopt v1
    choose(&mut app, "Adopt");
    assert!(screen(&mut app).contains("Which pack is installed?"));
    enter_pack_path(&mut app, &v1);
    let s = screen(&mut app);
    assert!(s.contains("Recorded Test Pack 1"), "{s}");
    press(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Installed: Test Pack 1"));

    // update to v2: plan -> confirm -> apply -> summary -> home
    choose(&mut app, "Update from another pack");
    enter_pack_path(&mut app, &v2);
    let s = screen(&mut app);
    assert!(s.contains("config/a.toml") && s.contains("UPDATE"), "{s}");
    press(&mut app, KeyCode::Char('u'));
    assert!(screen(&mut app).contains("Apply now?"));
    press(&mut app, KeyCode::Char('y'));
    settle(&mut app);
    assert!(screen(&mut app).contains("Update complete"));
    press(&mut app, KeyCode::Enter);
    let s = screen(&mut app);
    assert!(s.contains("Installed: Test Pack 2"), "{s}");
    assert_eq!(
        std::fs::read_to_string(root.join("config/a.toml")).unwrap(),
        "a=2\n"
    );

    // roll back (anything but y cancels)
    choose(&mut app, "Roll back");
    assert!(screen(&mut app).contains("Roll back now?"));
    press(&mut app, KeyCode::Char('n'));
    assert!(screen(&mut app).contains("Installed: Test Pack 2"));
    choose(&mut app, "Roll back");
    press(&mut app, KeyCode::Char('y'));
    assert!(screen(&mut app).contains("Rolled back"));
    press(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Installed: Test Pack 1"));
    assert_eq!(
        std::fs::read_to_string(root.join("config/a.toml")).unwrap(),
        "a=1\n"
    );
}

#[test]
fn errors_return_to_the_home_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    choose(&mut app, "Install / update from a pack");
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    type_str(&mut app, "missing.mrpack");
    press(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("is not a file"));

    // a file that isn't a pack: error message, then back home
    let junk = dir.path().join("junk.zip");
    std::fs::write(&junk, b"not a zip").unwrap();
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_str(&mut app, &junk.display().to_string());
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert!(screen(&mut app).contains("not a zip archive"));
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.screen, Screen::Home));
}

#[test]
#[ignore]
fn live_modrinth_search_and_versions() {
    let f = Http::new().unwrap();
    let hits = session::search(&f, Provider::Modrinth, "fabulously optimized").unwrap();
    assert!(!hits.is_empty());
    println!(
        "{} hits; first: {} by {} ({})",
        hits.len(),
        hits[0].title,
        hits[0].author,
        hits[0].downloads
    );
    let v = session::list_versions(&f, Provider::Modrinth, &hits[0].id).unwrap();
    println!(
        "{} versions; newest {} {} {}",
        v.len(),
        v[0].label(),
        v[0].date(),
        v[0].info()
    );
}

#[test]
#[ignore]
fn live_curseforge() {
    let f = Http::new().unwrap();
    let hits = session::search(&f, Provider::CurseForge, "all the mods 9").unwrap();
    println!(
        "{} hits; first: {} by {} ({}) id {}",
        hits.len(),
        hits[0].title,
        hits[0].author,
        hits[0].downloads,
        hits[0].id
    );
    let v = session::list_versions(&f, Provider::CurseForge, &hits[0].id).unwrap();
    println!(
        "{} versions; newest {} {} {} {}",
        v.len(),
        v[0].label(),
        v[0].date(),
        v[0].kind(),
        v[0].info()
    );
    // slug lookup
    let id = crate::curseforge::resolve_project(&f, "all-the-mods-9").unwrap();
    println!("slug all-the-mods-9 -> {id}");
    let loaded = session::load_version(&f, &v[0], &[]).unwrap();
    let p = &loaded.pack;
    println!("pack {} {} deps {:?}", p.name, p.version_id, p.dependencies);
    let mut folders = std::collections::BTreeMap::new();
    for x in &p.files {
        *folders
            .entry(x.path.split('/').next().unwrap().to_string())
            .or_insert(0) += 1;
    }
    let blocked: Vec<_> = p.files.iter().filter(|x| x.is_blocked()).collect();
    println!(
        "{} files {:?}, {} overrides, {} blocked",
        p.files.len(),
        folders,
        p.overrides.len(),
        blocked.len()
    );
    for b in blocked.iter().take(3) {
        println!("  blocked {} {}", b.path, b.page.as_deref().unwrap_or(""));
    }
    // fingerprint of a real jar
    let small = p
        .files
        .iter()
        .filter(|x| !x.is_blocked() && x.path.ends_with(".jar"))
        .min_by_key(|x| x.size)
        .unwrap();
    let data = crate::net::Fetcher::get(&f, &small.urls[0]).unwrap();
    small.hashes.verify(&data).unwrap();
    let fp = crate::util::curseforge_fingerprint(&data);
    let m = crate::curseforge::projects_by_fingerprint(&f, &[fp]).unwrap();
    println!(
        "fingerprint {} of {} -> {:?} (identity {})",
        fp,
        small.path,
        m,
        small.identity()
    );
    assert_eq!(
        m.get(&fp).map(|id| format!("curseforge:{id}")),
        Some(small.identity())
    );
}

#[test]
#[ignore]
fn live_curseforge_server_pack() {
    let f = Http::new().unwrap();
    let src = Source::parse("curseforge:all-the-mods-11");
    let t = std::time::Instant::now();
    let l = session::load(&f, &src, &[]).unwrap();
    let p = &l.pack;
    println!(
        "loaded in {:?}: {} {} deps {:?} warnings {:?}",
        t.elapsed(),
        p.name,
        p.version_id,
        p.dependencies,
        l.warnings
    );
    let mut top = std::collections::BTreeMap::new();
    for x in &p.files {
        *top.entry(x.path.split('/').next().unwrap().to_string())
            .or_insert(0) += 1;
    }
    let ids = p
        .files
        .iter()
        .filter(|x| x.identity().starts_with("curseforge:"))
        .count();
    println!(
        "{} files {:?}; {} with curseforge ids; {} overrides",
        p.files.len(),
        top,
        ids,
        p.overrides.len()
    );
    let root: Vec<_> = p
        .overrides
        .keys()
        .chain(p.files.iter().map(|x| &x.path))
        .filter(|k| !k.contains('/'))
        .collect();
    println!("root files: {root:?}");
    for client_only in ["iris", "sodium", "euphoria", "justzoom"] {
        let hit = p
            .files
            .iter()
            .any(|x| x.path.to_lowercase().contains(client_only));
        println!("  contains {client_only}: {hit}");
    }
}
