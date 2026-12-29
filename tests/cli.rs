//! Runs the real binary against disposable profiles. Only `herdr-app` is a stand-in; it behaves like
//! 0.1.21 did in a real window: it writes generated files into the folder and fails on broken code.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const HERDR_APP: &str = r#"#!/bin/sh
[ "$1" = check ] || exit 2
echo "$2" >> "$CHECK_LOG"
if [ -f "$2/main.js" ]; then echo generated > "$2/gpui-kit.d.ts"; echo generated > "$2/jsconfig.json"; fi
if grep -qs BROKEN "$2/main.js"; then echo "missing formal parameter" >&2; exit 1; fi
echo "// changed by the check" >> "$2/main.js"
"#;

const KEYS: &str = r#"{
  "terminal": {
    "ctrl-1": "terminal"
  },
  "global": {
    "alt-t": "tab.new",
    "alt-a": "tab.next"
  }
}
"#;

struct World {
    dir: TempDir,
}

struct Run {
    ok: bool,
    text: String,
}

impl Run {
    #[track_caller]
    fn ok(self) -> String {
        assert!(self.ok, "{}", self.text);
        self.text
    }

    #[track_caller]
    fn fails(self, with: &str) -> String {
        assert!(!self.ok && self.text.contains(with), "expected a failure with {with:?}:\n{}", self.text);
        self.text
    }
}

impl World {
    fn new() -> World {
        let world = World { dir: TempDir::new().unwrap() };
        write(&world.path("bin/herdr-app"), HERDR_APP);
        fs::set_permissions(world.path("bin/herdr-app"), fs::Permissions::from_mode(0o755)).unwrap();
        world.profile("a");
        world
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn profile(&self, name: &str) {
        let home = self.path(name);
        write(&home.join("installed.json"), r#"{"tabs": {}, "layout:main": {}}"#);
        write(&home.join("shared.json"), r#"{"layout": "mine"}"#);
        write(&home.join("seen.json"), r#"["tabs"]"#);
        write(&home.join("keys.json"), KEYS);
        write(&home.join("mods/tabs/main.js"), "shipped");
        write(&home.join("layouts/main.json"), "{}");
        write(&home.join("layouts/mine.json"), r#"{"id": "root", "children": [{"id": "x", "size": {"px": 1.5}}]}"#);
    }

    /// Runs Curator in profile `a` with shared settings, answering every question with `answer`.
    fn run(&self, answer: &str, args: &[&str]) -> Run {
        self.run_in("a", "x", answer, args)
    }

    fn run_in(&self, home: &str, xdg: &str, answer: &str, args: &[&str]) -> Run {
        let path = format!("{}:{}", self.path("bin").display(), std::env::var("PATH").unwrap());
        let mut child = Command::new(env!("CARGO_BIN_EXE_herdr-curator"))
            .args(args)
            .env("PATH", path)
            .env("HOME", self.path("home"))
            .env("HERDR_APP_HOME", self.path(home))
            .env("XDG_CONFIG_HOME", self.path(&format!("{xdg}/config")))
            .env("XDG_DATA_HOME", self.path(&format!("{xdg}/data")))
            .env("XDG_CACHE_HOME", self.path(&format!("{xdg}/cache")))
            .env("CHECK_LOG", self.path("checks"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(answer.as_bytes());
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        Run { ok: out.status.success(), text }
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(self.path("repo"))
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self, files: &[(&str, &str)]) -> String {
        if !self.path("repo").exists() {
            fs::create_dir(self.path("repo")).unwrap();
            self.git(&["init", "-q", "-b", "main"]);
        }
        for (path, text) in files {
            write(&self.path("repo").join(path), text);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "change"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn demo(&self, label: &str) -> String {
        self.commit(&[
            ("mods/demo/main.js", label),
            ("mods/demo/mod.json", r#"{"place": "right"}"#),
            ("mods/demo/art/logo.svg", "<svg/>"),
            ("README.md", "unrelated"),
        ])
    }

    /// The Git repository as a remote, not as a local folder.
    fn repo(&self) -> String {
        format!("file://{}", self.path("repo").display())
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn list(&self, home: &str, xdg: &str) -> BTreeMap<String, Value> {
        let report: Value = serde_json::from_str(&self.run_in(home, xdg, "", &["list", "--json"]).ok()).unwrap();
        let rows = report["installed"].as_array().unwrap().iter();
        rows.map(|r| (r["id"].as_str().unwrap().to_owned(), r.clone())).collect()
    }

    /// Runs a command as the panel does, without anything on its standard input.
    fn json(&self, args: &[&str]) -> Value {
        let text = self.run("", &[&["--json"], args].concat()).text;
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    /// Everything a cancelled or failed command must leave alone.
    fn state(&self) -> BTreeMap<PathBuf, String> {
        let mut files = BTreeMap::new();
        for root in ["a", "x/config", "x/data/herdr-curator/receipts"] {
            snapshot(&self.path(root), &mut files);
        }
        files
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn snapshot(path: &Path, files: &mut BTreeMap<PathBuf, String>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            snapshot(&entry.unwrap().path(), files);
        }
    } else if path.exists() {
        files.insert(path.to_owned(), fs::read_to_string(path).unwrap());
    }
}

#[test]
fn p1_installs_only_the_reviewed_mod() {
    let world = World::new();
    let commit = world.demo("one");
    let text = world.run("y\n", &["add", &world.repo()]).ok();
    for shown in [&commit, "dock it on the right of mine", "art/logo.svg", "your user permissions"] {
        assert!(text.contains(shown), "{shown} missing:\n{text}");
    }
    // The check ran the code and changed its copy, so this also proves the live one is fresh.
    assert_eq!(world.read("a/mods/demo/main.js"), "one");
    assert_eq!(world.read("a/mods/demo/art/logo.svg"), "<svg/>");
    let names: Vec<_> = fs::read_dir(world.path("a/mods/demo")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(!world.path("a/README.md").exists());

    assert_eq!(
        world.read("x/config/herdr-curator/plugins.toml"),
        format!("[[plugin]]\nsource = \"{}\"\nmods = [\"demo\"]\n", world.repo())
    );
    assert!(world.read("x/config/herdr-curator/plugins.lock").contains(&commit));
    let demo = &world.list("a", "x")["demo"];
    assert_eq!((&demo["state"], &demo["commit"]), (&json!("managed"), &json!(commit)));
}

#[test]
fn p2_finds_nested_packages_from_the_root_or_a_subdirectory() {
    let world = World::new();
    world.commit(&[
        ("packages/one/mods/one/main.js", "1"),
        ("packages/one/mods/one/mod.json", "{}"),
        ("packages/two/mods/two/main.js", "2"),
        ("packages/two/mods/two/mod.json", "{}"),
    ]);
    let text = world.run("", &["add", &world.repo()]).fails("nothing chosen");
    assert!(text.contains("packages/one/mods/one") && text.contains("packages/two/mods/two"));
    world.run("three\ny\n", &["add", &world.repo()]).fails("no mod named three");
    world.run("3\ny\n", &["add", &world.repo()]).fails("no mod named 3");

    world.run("y\n", &["add", &world.repo(), "--subdir", "packages/one"]).ok();
    assert!(!world.path("a/mods/two").exists());
    world.run("2\ny\n", &["add", &world.repo()]).ok();
    assert!(world.path("a/mods/one/main.js").exists() && world.path("a/mods/two/main.js").exists());
    let config = world.read("x/config/herdr-curator/plugins.toml");
    assert!(config.contains("subdir = \"packages/one\"\nmods = [\"one\"]"), "{config}");
}

#[test]
fn p3_adding_again_changes_nothing() {
    let world = World::new();
    world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    let before = world.state();
    assert!(world.run("", &["add", &world.repo()]).ok().contains("already installed"));
    // A commit that does not touch the mod is not a new version of it.
    world.commit(&[("README.md", "more")]);
    assert!(world.run("", &["add", &world.repo()]).ok().contains("already installed"));
    assert_eq!(world.state(), before);

    world.demo("two");
    world.run("y\n", &["add", &world.repo()]).fails("run `herdr-curator update demo`");
    assert_eq!(world.state(), before);
}

#[test]
fn p4_cancelling_runs_and_writes_nothing() {
    let world = World::new();
    world.demo("one");
    let before = world.state();
    for answer in ["n\n", "", "\n"] {
        assert!(world.run(answer, &["add", &world.repo()]).ok().contains("Nothing changed"));
    }
    assert_eq!(world.state(), before);
    assert!(!world.path("checks").exists(), "the mod's code ran before approval");
}

#[test]
fn p5_refuses_folders_that_are_not_curators() {
    let world = World::new();
    world.demo("one");
    write(&world.path("a/mods/demo/main.js"), "personal");
    let before = world.state();
    world.run("y\n", &["add", &world.repo()]).fails("differs from");
    assert_eq!(world.state(), before);

    fs::remove_dir_all(world.path("a/mods/demo")).unwrap();
    symlink(world.path("repo/mods/demo"), world.path("a/mods/demo")).unwrap();
    world.run("y\n", &["add", &world.repo()]).fails("is a link");
    fs::remove_file(world.path("a/mods/demo")).unwrap();

    write(&world.path("a/mods/demo/main.js"), "one");
    write(&world.path("a/data/pkg/packages.json"), r#"{"packages": {"mod:demo": {}}}"#);
    world.run("y\n", &["add", &world.repo()]).fails("herdr-pkg already manages");

    world.commit(&[("mods/tabs/main.js", "x"), ("mods/tabs/mod.json", "{}")]);
    world.run("y\n", &["add", &world.repo(), "--mod", "tabs"]).fails("Herdr's own");
}

#[test]
fn p6_rejects_unsafe_and_malformed_packages() {
    let world = World::new();
    world.commit(&[("mods/empty/readme", ""), ("mods/nocode/mod.json", "{}")]);
    let text = world.run("y\n", &["add", &world.repo()]).fails("no mods found");
    assert!(text.contains("mods/empty: no mod.json") && text.contains("mods/nocode: no main.js or link.js"));

    world.commit(&[("mods/json/main.js", ""), ("mods/json/mod.json", "{oops")]);
    world.run("y\n", &["add", &world.repo(), "--mod", "json"]).fails("not valid JSON");

    world.commit(&[("mods/out/main.js", ""), ("mods/out/mod.json", "{}")]);
    symlink("/etc/passwd", world.path("repo/mods/out/secret")).unwrap();
    world.commit(&[]);
    world.run("y\n", &["add", &world.repo(), "--mod", "out"]).fails("is a link");

    world.commit(&[("a/mods/twin/main.js", ""), ("a/mods/twin/mod.json", "{}")]);
    world.commit(&[("b/mods/twin/main.js", ""), ("b/mods/twin/mod.json", "{}")]);
    world.run("y\n", &["add", &world.repo(), "--mod", "twin"]).fails("more than once");
    world.run("y\n", &["add", &world.repo(), "--subdir", "../x"]).fails("leaves the repository");

    // Git itself refuses to create this tree, but a hostile server can send one.
    let blob = world.git(&["hash-object", "-w", "README"].map(|a| if a == "README" { "mods/json/main.js" } else { a }));
    let raw = |name: &str, mode: &str, id: &str| {
        let bytes = (0..20).map(|i| u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).unwrap());
        [format!("{mode} {name}\0").into_bytes(), bytes.collect()].concat()
    };
    let tree = |entries: Vec<u8>| {
        fs::write(world.path("tree"), entries).unwrap();
        let file = world.path("tree");
        world.git(&["hash-object", "-w", "-t", "tree", "--literally", file.to_str().unwrap()])
    };
    let up = tree(raw("escaped", "100644", &blob));
    let json = world.git(&["rev-parse", "HEAD:mods/nocode/mod.json"]);
    let evil = tree([raw("..", "40000", &up), raw("main.js", "100644", &blob), raw("mod.json", "100644", &json)].concat());
    let root = tree(raw("mods", "40000", &tree(raw("evil", "40000", &evil))));
    let commit = world.git(&["commit-tree", &root, "-m", "evil"]);
    world.git(&["update-ref", "refs/heads/main", &commit]);
    world.run("y\n", &["add", &world.repo()]).fails("unsafe file name");

    let left: Vec<_> = fs::read_dir(world.path("a/mods")).unwrap().collect();
    assert_eq!(left.len(), 1);
    assert!(!world.path("checks").exists());
}

#[test]
fn p7_a_failed_check_installs_nothing() {
    let world = World::new();
    world.demo("BROKEN");
    let before = world.state();
    world.run("y\n", &["add", &world.repo()]).fails("missing formal parameter");
    assert_eq!(world.state(), before);
}

#[test]
fn p8_removal_keeps_edits_and_personal_files() {
    let world = World::new();
    world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    write(&world.path("a/mods/demo/main.js"), "my edit");
    write(&world.path("a/mods/demo/jsconfig.json"), "generated");
    write(&world.path("a/mods/demo/notes/mine.txt"), "personal");
    write(&world.path("a/data/demo/store.json"), "{}");
    let before = world.state();
    world.run("y\n", &["remove", "demo"]).fails("local edits: main.js");
    assert_eq!(world.state(), before);

    write(&world.path("a/mods/demo/main.js"), "one");
    let before = world.state();
    world.run("n\n", &["remove", "demo"]).ok();
    assert_eq!(world.state(), before);

    world.run("y\n", &["remove", "demo"]).ok();
    let mut left = BTreeMap::new();
    snapshot(&world.path("a/mods/demo"), &mut left);
    assert_eq!(left.into_values().collect::<Vec<_>>(), ["personal"]);
    assert!(world.path("a/data/demo/store.json").exists());
    assert!(!world.read("x/config/herdr-curator/plugins.toml").contains("demo"));
    assert!(!world.read("x/config/herdr-curator/plugins.lock").contains("demo"));
    world.run("y\n", &["remove", "demo"]).fails("does not manage");
}

#[test]
fn p9_a_failed_write_leaves_no_trace_and_can_be_retried() {
    let world = World::new();
    world.demo("one");
    fs::create_dir_all(world.path("x/config/herdr-curator")).unwrap();
    // The receipt is written last, so the other two must be rolled back.
    for blocked in ["a/mods", "x/config/herdr-curator", "x/data/herdr-curator/receipts"] {
        let dir = world.path(blocked);
        fs::create_dir_all(&dir).unwrap();
        let before = world.state();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        world.run("y\n", &["add", &world.repo()]).fails("cannot write");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(world.state(), before, "{blocked}");
    }
    world.run("y\n", &["add", &world.repo()]).ok();

    // Removal rolls back too, including the layout.
    write(&world.path("a/layouts/mine.json"), r#"{"children": [{"content": {"mod": "demo"}}]}"#);
    let before = world.state();
    let dir = world.path("x/data/herdr-curator/receipts");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    world.run("y\n", &["remove", "demo"]).fails("was not removed");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(world.state(), before);
}

#[test]
fn p10_removal_takes_the_mod_out_of_personal_layouts() {
    let world = World::new();
    world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    let original: Value = serde_json::from_str(&world.read("a/layouts/mine.json")).unwrap();
    let mut docked = original.clone();
    let block = json!({"id": "b1", "type": "block", "content": {"mod": "demo"}, "size": {"px": 240}});
    docked["children"].as_array_mut().unwrap().push(block);
    write(&world.path("a/layouts/mine.json"), &docked.to_string());
    write(&world.path("a/layouts/main.json"), &docked.to_string());

    assert!(world.run("y\n", &["remove", "demo"]).ok().contains("mine: takes out 1 reference"));
    let after: Value = serde_json::from_str(&world.read("a/layouts/mine.json")).unwrap();
    assert_eq!(after, original);
    assert_eq!(world.read("a/layouts/main.json"), docked.to_string(), "shipped layouts are Herdr's");
}

#[test]
fn p11_takes_over_a_matching_older_copy_without_rewriting_it() {
    let world = World::new();
    let old = world.demo("one");
    world.demo("two");
    for (path, text) in [("main.js", "one"), ("mod.json", r#"{"place": "right"}"#), ("art/logo.svg", "<svg/>")] {
        write(&world.path("a/mods/demo").join(path), text);
    }
    write(&world.path("a/mods/demo/local.json"), "mine");
    let written = |path: &str| fs::metadata(world.path(path)).unwrap().modified().unwrap();
    let before = written("a/mods/demo/main.js");

    let text = world.run("y\n", &["add", &world.repo()]).ok();
    assert!(text.contains(&old) && text.contains("Yours        local.json"), "{text}");
    assert_eq!(written("a/mods/demo/main.js"), before);
    assert_eq!(world.list("a", "x")["demo"]["commit"], json!(old));
    world.run("y\n", &["remove", "demo"]).ok();
    assert_eq!(world.read("a/mods/demo/local.json"), "mine");

    // Installers often leave tests out. The closest commit wins, and only what is there gets owned.
    fs::remove_dir_all(world.path("a/mods/demo")).unwrap();
    let tested = world.commit(&[("mods/demo/a.test.mjs", "")]);
    world.commit(&[("mods/demo/b.test.mjs", "")]);
    write(&world.path("a/mods/demo/main.js"), "two");
    write(&world.path("a/mods/demo/mod.json"), r#"{"place": "right"}"#);
    write(&world.path("a/mods/demo/a.test.mjs"), "");
    let text = world.run("y\n", &["add", &world.repo()]).ok();
    assert!(text.contains(&tested) && text.contains("Not here     art/logo.svg (stays that way)"), "{text}");
    assert_eq!(world.list("a", "x")["demo"]["state"], json!("managed"));
    assert!(world.run("", &["sync"]).ok().contains("Every mod"));
}

#[test]
fn p12_sync_restores_locked_commits_into_an_empty_profile() {
    let world = World::new();
    let locked = world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    world.demo("two");
    world.profile("b");
    for name in ["plugins.toml", "plugins.lock"] {
        let text = world.read(&format!("x/config/herdr-curator/{name}"));
        write(&world.path("y/config/herdr-curator").join(name), &text);
    }
    world.run_in("b", "y", "y\n", &["sync"]).ok();
    assert_eq!(world.read("b/mods/demo/main.js"), "one");
    assert_eq!(world.list("b", "y")["demo"]["commit"], json!(locked));

    let checks = world.read("checks");
    let config = world.read("y/config/herdr-curator/plugins.toml");
    assert!(world.run_in("b", "y", "", &["sync"]).ok().contains("Every mod in plugins.toml is installed"));
    assert_eq!((world.read("checks"), world.read("y/config/herdr-curator/plugins.toml")), (checks, config));

    // Basic sync reports a local edit and leaves it alone.
    write(&world.path("b/mods/demo/main.js"), "edit");
    world.run_in("b", "y", "y\n", &["sync"]).fails("local edits: main.js");
    assert_eq!(world.read("b/mods/demo/main.js"), "edit");
}

#[test]
fn p12_sync_installs_the_good_mods_when_one_fails() {
    let world = World::new();
    world.demo("one");
    let bad = [("mods/bad/main.js", "BROKEN"), ("mods/bad/mod.json", "{}")];
    world.commit(&bad);
    let text = format!("[[plugin]]\nsource = \"{}\"\nmods = [\"bad\", \"demo\"]\n", world.repo());
    write(&world.path("x/config/herdr-curator/plugins.toml"), &text);
    world.run("y\n", &["sync"]).fails("1 not in sync");
    assert!(world.path("a/mods/demo/main.js").exists() && !world.path("a/mods/bad").exists());
    let lock = world.read("x/config/herdr-curator/plugins.lock");
    assert!(lock.contains("demo") && !lock.contains("bad"));
    assert_eq!(world.read("x/config/herdr-curator/plugins.toml"), text);
}

#[test]
fn p13_installs_link_only_mods_and_clears_their_handler() {
    let world = World::new();
    world.commit(&[("deep/mods/linky/link.js", "x"), ("deep/mods/linky/mod.json", r#"{"link_handlers": []}"#)]);
    let text = world.run("y\n", &["add", &world.repo()]).ok();
    assert!(text.contains("link handlers of mine") && text.contains("nothing to open"), "{text}");
    write(&world.path("a/layouts/mine.json"), r#"{"link_handlers": ["other", "linky"]}"#);
    world.run("y\n", &["remove", "linky"]).ok();
    let layout: Value = serde_json::from_str(&world.read("a/layouts/mine.json")).unwrap();
    assert_eq!(layout, json!({"link_handlers": ["other"]}));
}

#[test]
fn update_changes_one_mod_and_keeps_personal_files() {
    let world = World::new();
    let old = world.demo("one");
    world.commit(&[("mods/other/main.js", "1"), ("mods/other/mod.json", "{}")]);
    world.run("1 2\ny\n", &["add", &world.repo()]).ok();
    assert!(world.run("", &["update"]).ok().contains("demo is up to date."));

    write(&world.path("a/mods/demo/notes/mine.txt"), "personal");
    symlink("/nowhere", world.path("a/mods/demo/link")).unwrap();
    fs::remove_file(world.path("repo/mods/demo/art/logo.svg")).unwrap();
    let new = world.commit(&[("mods/demo/main.js", "two"), ("mods/demo/new.js", ""), ("mods/other/main.js", "2")]);
    let before = world.state();
    let text = world.run("n\n", &["update", "demo"]).ok();
    for shown in ["changed      main.js", "added        new.js", "deleted      art/logo.svg", &new] {
        assert!(text.contains(shown), "{shown} missing:\n{text}");
    }
    assert_eq!(world.state(), before);

    // The command shown for comparing works as printed.
    let compare = text.lines().find_map(|l| l.trim().strip_prefix("Compare")).unwrap().trim();
    let out = Command::new("sh").args(["-c", compare]).output().unwrap();
    assert!(String::from_utf8(out.stdout).unwrap().contains("+two"));

    assert!(world.run("y\n", &["update", "demo"]).ok().contains("demo: updated"));
    assert_eq!(world.read("a/mods/demo/main.js"), "two");
    assert!(world.path("a/mods/demo/new.js").exists() && !world.path("a/mods/demo/art").exists());
    assert_eq!(world.read("a/mods/demo/notes/mine.txt"), "personal");
    assert!(world.path("a/mods/demo/link").is_symlink());
    assert_eq!(world.read("a/mods/other/main.js"), "1");
    let list = world.list("a", "x");
    assert_eq!((&list["demo"]["commit"], &list["demo"]["state"]), (&json!(new), &json!("managed")));
    assert_ne!(list["other"]["commit"], json!(new));
    assert_ne!(old, new);
    assert_eq!(fs::read_dir(world.path("a/data/herdr-curator")).unwrap().count(), 0, "scratch files left");
    world.run("y\n", &["update", &world.repo()]).ok();
    assert_eq!(world.read("a/mods/other/main.js"), "2");
    world.run("", &["update", "nope"]).fails("does not manage nope");
}

#[test]
fn a_failed_update_keeps_the_working_version() {
    let world = World::new();
    world.commit(&[("mods/other/main.js", "1"), ("mods/other/mod.json", "{}")]);
    world.demo("one");
    world.run("1 2\ny\n", &["add", &world.repo()]).ok();
    world.demo("BROKEN");
    let before = world.state();
    world.run("y\n", &["update"]).fails("missing formal parameter");
    assert_eq!(world.state(), before);

    world.commit(&[("mods/demo/main.js", "two"), ("mods/demo/keys.js", "theirs")]);
    for blocked in ["a/mods", "x/config/herdr-curator", "x/data/herdr-curator/receipts"] {
        let dir = world.path(blocked);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        world.run("y\n", &["update"]).fails("cannot write");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(world.state(), before, "{blocked}");
    }

    // Edits and personal files in the way stop only that mod.
    world.commit(&[("mods/other/main.js", "2")]);
    write(&world.path("a/mods/demo/keys.js"), "mine");
    world.run("y\n", &["update"]).fails("the place of your own keys.js");
    assert_eq!(world.read("a/mods/demo/keys.js"), "mine");
    assert_eq!((world.read("a/mods/demo/main.js"), world.read("a/mods/other/main.js")), ("one".into(), "2".into()));
    fs::remove_file(world.path("a/mods/demo/keys.js")).unwrap();
    write(&world.path("a/mods/demo/main.js"), "edit");
    world.run("y\n", &["update"]).fails("local edits: main.js");
    assert_eq!(world.read("a/mods/demo/main.js"), "edit");
}

#[test]
fn only_free_shortcuts_are_added_and_only_those_are_removed() {
    let world = World::new();
    world.demo("one");
    let keys = r#"{"global": {"alt-d": "mod.open:demo", "alt-t": "mod.open:demo", "alt-s": "tab.close"}, "mod:demo": {"alt-t": "demo.x"}}"#;
    world.commit(&[("keys.json", keys)]);

    let text = world.run("y\nn\n", &["add", &world.repo()]).ok();
    assert!(text.contains("alt-t → mod.open:demo (global), not added: already runs tab.new"), "{text}");
    assert!(!text.contains("alt-s"), "{text}");
    assert_eq!(world.read("a/keys.json"), KEYS);
    world.run("y\n", &["remove", "demo"]).ok();

    world.run("y\ny\n", &["add", &world.repo()]).ok();
    let bound: Value = serde_json::from_str(&world.read("a/keys.json")).unwrap();
    assert_eq!(bound["global"], json!({"alt-t": "tab.new", "alt-a": "tab.next", "alt-d": "mod.open:demo"}));
    assert_eq!(bound["mod:demo"], json!({"alt-t": "demo.x"}));

    // An update offers only shortcuts that are new, and remembers the old ones.
    world.commit(&[("mods/demo/main.js", "two"), ("keys.json", &keys.replace("\"alt-s\"", "\"alt-n\": \"demo.n\", \"alt-s\""))]);
    let text = world.run("y\ny\n", &["update"]).ok();
    assert!(text.contains("alt-n → demo.n (global), free") && !text.contains("alt-d"), "{text}");

    // The user's own shortcut for the mod stays, and so does one they changed.
    let mine = world.read("a/keys.json").replace("\"alt-a\"", "\"alt-m\": \"mod.open:demo\",\n    \"alt-a\"");
    write(&world.path("a/keys.json"), &mine.replace("\"demo.n\"", "\"tab.close\""));
    let text = world.run("y\n", &["remove", "demo"]).ok();
    assert!(text.contains("Keeps        shortcut alt-m"), "{text}");
    let left: Value = serde_json::from_str(&world.read("a/keys.json")).unwrap();
    let global = json!({"alt-t": "tab.new", "alt-m": "mod.open:demo", "alt-a": "tab.next", "alt-n": "tab.close"});
    assert_eq!(left, json!({"terminal": {"ctrl-1": "terminal"}, "global": global}));

    // Adding and removing leaves the file as it was, and a failure undoes the shortcuts.
    write(&world.path("a/keys.json"), KEYS);
    let receipts = world.path("x/data/herdr-curator/receipts");
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o555)).unwrap();
    world.run("y\ny\n", &["add", &world.repo()]).fails("nothing was changed");
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(world.read("a/keys.json"), KEYS);
    world.run("y\ny\n", &["add", &world.repo()]).ok();
    assert_ne!(world.read("a/keys.json"), KEYS);
    world.run("y\n", &["remove", "demo"]).ok();
    assert_eq!(world.read("a/keys.json"), KEYS);
}

#[test]
fn local_folders_refresh_on_sync_and_are_never_changed() {
    let world = World::new();
    let folder = world.path("home/src/mine");
    write(&folder.join(".gitignore"), "*.log\n");
    write(&folder.join(".gitattributes"), "* text eol=crlf\n");
    write(&folder.join("mods/demo/main.js"), "one\r\n");
    write(&folder.join("mods/demo/mod.json"), "{}");
    write(&folder.join("mods/demo/debug.log"), "noise");
    let mut before = BTreeMap::new();
    snapshot(&folder, &mut before);

    world.run("y\n", &["add", folder.to_str().unwrap()]).ok();
    let mut after = BTreeMap::new();
    snapshot(&folder, &mut after);
    assert_eq!(after, before);
    assert_eq!(world.read("a/mods/demo/main.js"), "one\r\n");
    assert!(!world.path("a/mods/demo/debug.log").exists());
    let config = world.read("x/config/herdr-curator/plugins.toml");
    assert_eq!(config, "[[plugin]]\npath = \"~/src/mine\"\nmods = [\"demo\"]\n");
    assert!(!world.path("x/config/herdr-curator/plugins.lock").exists() || !world.read("x/config/herdr-curator/plugins.lock").contains("demo"));

    assert!(world.run("", &["sync"]).ok().contains("Every mod"));
    for (command, label) in [("sync", "two"), ("update", "three")] {
        write(&folder.join("mods/demo/main.js"), label);
        assert!(world.run("y\n", &[command]).ok().contains("demo: updated"));
        assert_eq!(world.read("a/mods/demo/main.js"), label);
    }

    // The cache is disposable.
    fs::remove_dir_all(world.path("x/cache")).unwrap();
    write(&folder.join("mods/demo/main.js"), "four");
    world.run("y\n", &["sync"]).ok();
    assert_eq!(world.read("a/mods/demo/main.js"), "four");

    // A folder this machine does not have is an error, not a reason to remove the mod.
    fs::rename(&folder, world.path("home/src/moved")).unwrap();
    let text = world.run("y\n", &["sync"]).fails("is not a folder on this machine");
    assert!(!text.contains("Remove"), "{text}");
    assert!(world.path("a/mods/demo/main.js").exists());
}

#[test]
fn sync_follows_the_lock_and_offers_to_remove_undeclared_mods() {
    let world = World::new();
    world.demo("one");
    world.commit(&[("mods/other/main.js", "1"), ("mods/other/mod.json", "{}")]);
    world.run("1 2\ny\n", &["add", &world.repo()]).ok();
    let copy = |from: &str, to: &str| {
        for name in ["plugins.toml", "plugins.lock"] {
            let text = world.read(&format!("{from}/config/herdr-curator/{name}"));
            write(&world.path(&format!("{to}/config/herdr-curator")).join(name), &text);
        }
    };
    world.profile("b");
    copy("x", "y");
    world.run_in("b", "y", "y\n", &["sync"]).ok();

    // Machine A updates one mod and drops the other; machine B gets both from the files alone.
    world.demo("two");
    world.run("y\n", &["update", "demo"]).ok();
    world.run("y\n", &["remove", "other"]).ok();
    world.demo("three");
    copy("x", "y");
    let text = world.run_in("b", "y", "n\nn\n", &["sync"]).fails("you said no");
    assert!(text.contains("other is installed but no longer in plugins.toml") && text.contains("Update demo"), "{text}");
    assert!(world.path("b/mods/other/main.js").exists());
    assert_eq!(world.read("b/mods/demo/main.js"), "one");
    world.run_in("b", "y", "y\ny\n", &["sync"]).ok();
    assert!(!world.path("b/mods/other").exists());
    assert_eq!(world.read("b/mods/demo/main.js"), "two");
    let lock = |xdg: &str| world.read(&format!("{xdg}/config/herdr-curator/plugins.lock"));
    assert_eq!(lock("x"), lock("y"));
    assert!(world.run_in("b", "y", "", &["sync"]).ok().contains("Every mod"));
}

#[test]
fn a_mod_can_move_to_another_source() {
    let world = World::new();
    world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    write(&world.path("fork/mods/demo/main.js"), "fork");
    write(&world.path("fork/mods/demo/mod.json"), "{}");
    let text = format!("[[plugin]]\npath = \"{}\"\nmods = [\"demo\"]\n", world.path("fork").display());
    write(&world.path("x/config/herdr-curator/plugins.toml"), &text);
    world.run("y\ny\n", &["sync"]).ok();
    assert_eq!(world.read("a/mods/demo/main.js"), "fork");
    assert_eq!(world.read("x/config/herdr-curator/plugins.toml"), text);

    for (bad, why) in [("source = \"~/x\"", "path = "), ("path = \"x\"", "absolute"), ("mods = []", "either source or path")] {
        write(&world.path("x/config/herdr-curator/plugins.toml"), &format!("[[plugin]]\n{bad}\n"));
        world.run("y\n", &["sync"]).fails(why);
    }
    assert!(world.path("a/mods/demo/main.js").exists());
}

fn digest(reply: &Value) -> &str {
    reply["review"]["digest"].as_str().unwrap_or_else(|| panic!("no review: {reply:#}"))
}

#[test]
fn json_installs_only_the_review_that_was_approved() {
    let world = World::new();
    let commit = world.demo("one");
    world.commit(&[("keys.json", r#"{"global": {"alt-d": "mod.open:demo"}}"#)]);
    let before = world.state();
    let add = ["add", &world.repo()];
    let reply = world.json(&add);
    assert_eq!((world.state(), &reply["errors"]), (before.clone(), &json!([])));
    assert!(!world.path("checks").exists(), "the mod's code ran before approval");
    let review = &reply["review"];
    assert_eq!(review["shortcuts"], json!(["alt-d → mod.open:demo (global)"]));
    let file = review["mods"][0]["files"][1].clone();
    assert_eq!(file, json!(["", "main.js"]));
    let staged = Path::new(review["mods"][0]["inspect"].as_str().unwrap()).join("main.js");
    assert_eq!(fs::read_to_string(staged).unwrap(), "one");

    // The branch moves after the review, so the old approval does not count.
    let old = digest(&reply).to_owned();
    world.demo("two");
    let reply = world.json(&["add", &world.repo(), "--approve", &old]);
    assert!(reply["messages"][0].as_str().unwrap().contains("changed since you looked"), "{reply:#}");
    assert_ne!(digest(&reply), old);
    assert_eq!(world.state(), before);

    let reply = world.json(&["add", &world.repo(), "--approve", digest(&reply)]);
    assert_eq!((&reply["review"], &reply["messages"]), (&Value::Null, &json!(["demo: installed."])));
    assert_eq!((world.read("a/mods/demo/main.js"), world.read("a/keys.json")), ("two".into(), KEYS.into()));
    let row = &world.list("a", "x")["demo"];
    assert_eq!(row["open"], false);
    assert_ne!(row["commit"], json!(commit));

    let reply = world.json(&["remove", "demo"]);
    world.json(&["remove", "demo", "--approve", digest(&reply)]);
    let reply = world.json(&add);
    world.json(&["add", "--approve", digest(&reply), "--keys", "--", &world.repo()]);
    assert!(world.read("a/keys.json").contains("alt-d"));

    let reply = world.json(&["remove", "nope"]);
    assert_eq!(reply["errors"], json!(["Curator does not manage nope"]));
}

#[test]
fn json_asks_one_question_at_a_time() {
    let world = World::new();
    world.demo("one");
    world.commit(&[("mods/other/main.js", "1"), ("mods/other/mod.json", "{}")]);
    let reply = world.json(&["add", &world.repo()]);
    assert_eq!(reply["choose"][1], json!({"id": "other", "path": "mods/other"}));
    let add = ["add", &world.repo(), "--mod", "demo", "--mod", "other"];
    let reply = world.json(&add);
    world.json(&[&add[..], &["--approve", digest(&reply)]].concat());

    // Sync wants to remove one mod and install the other again.
    let config = world.read("x/config/herdr-curator/plugins.toml").replace(", \"other\"", "");
    write(&world.path("x/config/herdr-curator/plugins.toml"), &config);
    fs::remove_dir_all(world.path("a/mods/demo")).unwrap();
    let removal = world.json(&["sync"]);
    assert_eq!(removal["review"]["mods"][0]["title"], json!("Remove other"));
    let install = world.json(&["sync", "--decline", digest(&removal)]);
    assert_eq!(install["review"]["mods"][0]["title"], json!("Install demo"));
    assert!(!install.to_string().contains("changed since"));
    world.json(&["sync", "--decline", digest(&removal), "--approve", digest(&install)]);
    assert!(world.path("a/mods/demo").exists() && world.path("a/mods/other").exists());
    let last = world.json(&["sync", "--approve", digest(&removal)]);
    assert!(last["review"].is_null() && !world.path("a/mods/other").exists(), "{last:#}");
}

#[test]
fn init_installs_the_panel_and_another_machine_restores_it() {
    let world = World::new();
    let text = world.run("y\n", &["init"]).ok();
    assert!(text.contains("mod.open --name curator") && text.contains("curator  managed"), "{text}");
    assert_eq!(world.read("a/mods/curator/main.js"), include_str!("../mods/curator/main.js"));
    let config = world.read("x/config/herdr-curator/plugins.toml");
    assert_eq!(config, "[[plugin]]\nsource = \"builtin\"\nmods = [\"curator\"]\n");
    assert!(world.run("", &["init"]).ok().contains("already installed"));
    assert!(world.run("", &["update"]).ok().contains("curator is up to date"));

    world.profile("b");
    write(&world.path("y/config/herdr-curator/plugins.toml"), &config);
    world.run_in("b", "y", "y\n", &["sync"]).ok();
    assert!(world.path("b/mods/curator/main.js").exists());
}

#[test]
fn hand_written_config_keeps_its_comments_order_and_symlink() {
    let world = World::new();
    world.demo("one");
    world.commit(&[("mods/second/main.js", "2"), ("mods/second/mod.json", "{}")]);
    let text = format!(
        "# My plugins\n\n# the demo\n[[plugin]]\nmods = [\"demo\"] # keep\nsource = \"{}\"\n\n# later\n[[plugin]]\nsource = \"o/r\"\n",
        world.repo()
    );
    write(&world.path("dotfiles/plugins.toml"), &text);
    fs::create_dir_all(world.path("x/config/herdr-curator")).unwrap();
    symlink(world.path("dotfiles/plugins.toml"), world.path("x/config/herdr-curator/plugins.toml")).unwrap();

    world.run("y\n", &["add", &world.repo(), "--mod", "demo", "--mod", "second"]).ok();
    let with_both = text.replace("[\"demo\"]", "[\"demo\", \"second\"]");
    assert_eq!(world.read("dotfiles/plugins.toml"), with_both);
    world.run("y\n", &["remove", "second"]).ok();
    assert_eq!(world.read("dotfiles/plugins.toml"), text);
    world.run("y\n", &["remove", "demo"]).ok();
    let left = world.read("dotfiles/plugins.toml");
    assert!(left.starts_with("# My plugins\n") && !left.contains("# the demo"), "{left}");
    assert!(left.ends_with("\n# later\n[[plugin]]\nsource = \"o/r\"\n"), "{left}");
    assert!(world.path("x/config/herdr-curator/plugins.toml").is_symlink());
}

#[test]
fn an_update_shows_the_commit_messages_for_that_mod() {
    let world = World::new();
    world.demo("one");
    world.run("y\n", &["add", &world.repo()]).ok();
    let write_as = |path: &str, text: &str, message: &str| {
        write(&world.path("repo").join(path), text);
        world.git(&["add", "-A"]);
        world.git(&["commit", "-q", "-m", message]);
    };
    write_as("README.md", "two", "docs: not about the mod");
    write_as("mods/demo/main.js", "two", "fix: a \u{1b}[31mreal reason\n\nWith a body.");
    let text = world.run("n\n", &["update"]).ok();
    assert!(text.contains("News         fix: a [31mreal reason\n"), "{text}");
    assert!(!text.contains("not about the mod") && !text.contains("With a body"), "{text}");

    (0..12).for_each(|i| write_as("mods/demo/main.js", &format!("v{i}"), &format!("change {i}")));
    let text = world.run("n\n", &["update"]).ok();
    assert!(text.contains("change 11\n") && !text.contains("change 1\n") && text.contains("and 3 older"), "{text}");
}

impl World {
    fn release(&self, version: &str, program: &str) {
        self.demo(version);
        self.git(&["tag", version]);
        write(&self.path("dist").join(version).join("tool"), program);
    }

    fn follow_releases(&self) {
        let (source, dist) = (self.repo(), self.path("dist"));
        let toml = format!(
            "[[plugin]]\nsource = \"{source}\"\nref = \"v*\"\nmods = [\"demo\"]\ndownload = {{ tool = \"file://{}/{{ref}}/tool\" }}\n",
            dist.display()
        );
        write(&self.path("x/config/herdr-curator/plugins.toml"), &toml);
    }
}

#[test]
fn a_mod_and_its_program_follow_releases_together() {
    let world = World::new();
    world.release("v1.9.0", "nine");
    world.release("v1.10.0", "ten");
    world.release("v2.0.0-rc1", "preview");
    world.demo("unreleased");
    world.follow_releases();
    let text = world.run("y\n", &["sync"]).ok();
    let sum = "e4432baa90819aaef51d2a7f8e148bf7e679610f3173752fabb4dcb2d0f418d3";
    assert!(text.contains("v1.10.0/tool") && text.contains(sum), "{text}");
    assert_eq!((world.read("a/mods/demo/main.js"), world.read("a/mods/demo/tool")), ("v1.10.0".into(), "ten".into()));
    assert_eq!(fs::metadata(world.path("a/mods/demo/tool")).unwrap().permissions().mode() & 0o111, 0o111);
    assert_eq!(world.list("a", "x")["demo"]["state"], "managed");
    assert!(world.run("", &["sync"]).ok().contains("Every mod in plugins.toml is installed."));
    assert!(world.run("", &["update"]).ok().contains("demo is up to date."));

    // The program alone can change in a release.
    world.git(&["commit", "-q", "--allow-empty", "-m", "release"]);
    world.git(&["tag", "v1.11.0", "v1.10.0^{}"]);
    world.git(&["tag", "-d", "v1.10.0"]);
    write(&world.path("dist/v1.11.0/tool"), "eleven");
    world.run("y\n", &["update"]).ok();
    assert_eq!(world.read("a/mods/demo/tool"), "eleven");

    world.run("y\n", &["remove", "demo"]).ok();
    assert!(!world.path("a/mods/demo").exists());
}

#[test]
fn a_download_must_match_the_lock() {
    let world = World::new();
    world.release("v1.0.0", "good");
    world.follow_releases();
    world.run("y\n", &["sync"]).ok();
    fs::remove_dir_all(world.path("x/cache")).unwrap();
    write(&world.path("dist/v1.0.0/tool"), "swapped");
    world.profile("b");
    world.run_in("b", "x", "y\n", &["sync"]).fails("is not the file in plugins.lock");
    assert!(!world.path("b/mods/demo").exists());

    let toml = world.read("x/config/herdr-curator/plugins.toml").replace("/tool\"", "/absent\"");
    write(&world.path("x/config/herdr-curator/plugins.toml"), &toml);
    world.run("y\n", &["update"]).fails("cannot download");
}

#[test]
fn a_download_can_be_added_to_an_installed_mod() {
    let world = World::new();
    world.release("v1.0.0", "good");
    world.run("y\n", &["add", &world.repo()]).ok();
    // As a setup script would have put it there.
    write(&world.path("a/mods/demo/tool"), "good");
    world.follow_releases();
    world.run("y\n", &["sync"]).ok();
    assert!(world.read("x/config/herdr-curator/plugins.lock").contains("[mod.download]\ntool = "));
    write(&world.path("a/mods/demo/tool"), "edited");
    assert_eq!(world.list("a", "x")["demo"]["edits"], "tool");
}

#[test]
fn a_release_name_cannot_add_to_the_command() {
    let world = World::new();
    world.commit(&[("setup.sh", INSTALLER), ("README.md", "one")]);
    world.git(&["tag", "v1;touch$IFS$HOME"]);
    world.installer("{ref}", "ref = \"v*\"\n");
    world.run("y\n", &["sync"]).fails("is not a plain version name");
    world.git(&["tag", "v2"]);
    world.run("y\n", &["sync"]).ok();
    assert_eq!(world.read("checks"), "v2\n");
    assert!(world.run("", &["update", "--check"]).ok().contains("native is up to date."));
}

const INSTALLER: &str = r#"#!/bin/sh
echo "noise from the installer"
[ "$1" = --fail ] && { echo "no network" >&2; exit 3; }
[ -f README.md ] || exit 9
echo "$1" >> "$CHECK_LOG"
mkdir -p "$HERDR_APP_HOME/mods/native/bin"
echo built > "$HERDR_APP_HOME/mods/native/bin/program"
[ "$1" = --partial ] || echo "generated $1" > "$HERDR_APP_HOME/mods/native/main.js"
echo '{"edited": true}' > "$HERDR_APP_HOME/layouts/mine.json"
"#;

impl World {
    fn installer(&self, args: &str, more: &str) {
        let source = self.repo();
        let toml = format!("[[plugin]]\nsource = \"{source}\"\nmods = [\"native\"]\ninstall = \"sh setup.sh {args}\"\n{more}");
        write(&self.path("x/config/herdr-curator/plugins.toml"), &toml);
    }
}

#[test]
fn an_installer_runs_only_after_approval_and_only_when_needed() {
    let world = World::new();
    let first = world.commit(&[("setup.sh", INSTALLER), ("README.md", "one")]);
    world.installer("v1", "");
    let before = world.state();
    let text = world.run("n\n", &["sync"]).fails("you said no");
    for shown in ["sh setup.sh v1", &first, "cannot undo it", "setup.sh"] {
        assert!(text.contains(shown), "{shown}:\n{text}");
    }
    assert_eq!(world.state(), before);

    let text = world.run("y\n", &["sync"]).ok();
    assert!(text.contains("The installer changed layouts/mine.json."), "{text}");
    assert_eq!(world.list("a", "x")["native"]["state"], "installer");
    assert!(world.run("", &["sync"]).ok().contains("Every mod in plugins.toml is installed."));

    // Another commit alone changes nothing until the user updates; then the review compares.
    let second = world.commit(&[("setup.sh", &format!("{INSTALLER}# newer\n"))]);
    world.run("", &["sync"]).ok();
    assert_eq!(world.read("checks"), "v1\n");
    let text = world.run("y\n", &["update"]).ok();
    assert!(text.contains(&format!("diff {first} {second}")) && text.contains("changed      setup.sh"), "{text}");
    assert!(world.run("", &["update", "native"]).ok().contains("native is up to date."));

    // A changed command, or a missing mod, runs it again.
    world.installer("v2", "");
    world.run("y\n", &["sync"]).ok();
    fs::remove_dir_all(world.path("a/mods/native")).unwrap();
    world.run("y\n", &["sync"]).ok();
    assert_eq!(world.read("checks"), "v1\nv1\nv2\nv2\n");

    // Another profile gets the locked commit, not the newest.
    world.commit(&[("setup.sh", "exit 1\n")]);
    world.profile("b");
    world.run_in("b", "x", "y\n", &["sync"]).ok();
    assert!(world.path("b/mods/native/bin/program").exists());
}

#[test]
fn a_failed_installer_is_not_recorded() {
    let world = World::new();
    world.commit(&[("setup.sh", INSTALLER), ("README.md", "one")]);
    for (args, why) in [("--fail", "exit status: 3"), ("--partial", "there is no mods/native")] {
        world.installer(args, "");
        world.run("y\n", &["sync"]).fails(why);
        assert!(!world.path("x/config/herdr-curator/plugins.lock").exists());
    }
}

#[test]
fn an_installer_keeps_the_panels_json_clean() {
    let world = World::new();
    world.commit(&[("setup.sh", INSTALLER), ("README.md", "one")]);
    world.installer("--fail", "");
    let digest = world.json(&["sync"])["review"]["digest"].as_str().unwrap().to_owned();
    assert!(!world.path("checks").exists());
    let report = world.json(&["sync", "--approve", &digest]);
    assert!(report["errors"][0].as_str().unwrap().contains("no network"), "{report}");
}

#[test]
fn removing_forgets_an_installer_and_deletes_nothing() {
    let world = World::new();
    world.commit(&[("setup.sh", INSTALLER), ("README.md", "one")]);
    world.installer("v1", "");
    world.run("y\n", &["sync"]).ok();
    world.run("y\n", &["remove", "native"]).ok();
    assert!(world.path("a/mods/native/main.js").exists());
    assert_eq!(world.list("a", "x")["native"]["state"], "unmanaged");
    assert!(!world.read("x/config/herdr-curator/plugins.toml").contains("native"));
}

#[test]
fn an_installer_and_curator_do_not_share_a_mod() {
    let world = World::new();
    world.demo("one");
    world.commit(&[("setup.sh", INSTALLER)]);
    world.run("y\n", &["add", &world.repo()]).ok();
    let before = world.state();
    let toml = world.read("x/config/herdr-curator/plugins.toml") + "install = \"sh setup.sh v1\"\n";
    write(&world.path("x/config/herdr-curator/plugins.toml"), &toml);
    world.run("y\n", &["sync"]).fails("Curator installed demo itself");
    write(&world.path("x/config/herdr-curator/plugins.toml"), &before[&world.path("x/config/herdr-curator/plugins.toml")]);
    assert_eq!(world.state(), before);

    world.installer("v1", "subdir = \"mods\"\n");
    world.run("", &["list"]).fails("needs source and mods, and has no subdir");
}

#[test]
fn checking_for_updates_changes_nothing() {
    let world = World::new();
    let first = world.demo("one");
    world.commit(&[("setup.sh", INSTALLER)]);
    world.installer("v1", "");
    world.run("y\n", &["sync"]).ok();
    world.run("y\n", &["add", &world.repo(), "--mod", "demo"]).ok();
    let locked = world.read("x/config/herdr-curator/plugins.lock");
    assert!(!locked.contains(&first));
    assert!(world.run("", &["update", "--check"]).ok().contains("demo is up to date."));

    // A commit that does not touch the mod is no update for it, but an installer may use any file.
    let other = world.commit(&[("README.md", "two")]);
    let report = world.json(&["update", "--check"]);
    let expected = json!([{"id": "demo", "commit": null, "error": null}, {"id": "native", "commit": other, "error": null}]);
    assert_eq!(report["updates"], expected);

    let newest = world.demo("two");
    let before = world.state();
    let report = world.json(&["update", "--check", "demo"]);
    assert_eq!(report["updates"], json!([{"id": "demo", "commit": newest, "error": null}]));
    assert!(world.run("", &["update", "--check"]).ok().contains(&format!("→ {}", &newest[..7])));

    // One mod that cannot be checked does not hide the others.
    write(&world.path("a/mods/demo/main.js"), "mine");
    let report = world.json(&["update", "--check"]);
    assert!(report["updates"][0]["error"].as_str().unwrap().contains("local edits: main.js"), "{report}");
    assert_eq!(report["updates"][1]["commit"], json!(newest));
    write(&world.path("a/mods/demo/main.js"), "one");
    assert_eq!(world.state(), before);
}
