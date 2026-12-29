//! One Herdr home: its mods, layouts, shortcuts and what Herdr itself owns.

use crate::keys::{self, Key};
use crate::records::write_atomic;
use crate::source::{GENERATED, Mod, hash_files};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Profile {
    pub home: PathBuf,
    shipped: BTreeSet<String>,
}

/// How a folder on disk differs from the files it should hold.
#[derive(Default)]
pub struct Diff {
    pub changed: Vec<String>,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
}

impl Diff {
    pub fn matches(&self) -> bool {
        self.changed.is_empty() && self.missing.is_empty()
    }

    pub fn edits(&self) -> String {
        let missing = self.missing.iter().map(|f| format!("{f} (missing)"));
        self.changed.iter().cloned().chain(missing).collect::<Vec<_>>().join(", ")
    }
}

/// Blob ids of every file under `dir`, except the ones Herdr generates.
pub fn scan(dir: &Path) -> Result<BTreeMap<String, String>> {
    fn walk(root: &Path, dir: &Path, files: &mut Vec<String>, links: &mut Vec<String>) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let name = path.strip_prefix(root)?.to_str().context("a file name is not UTF-8")?.to_owned();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(root, &path, files, links)?;
            } else if kind.is_file() && !name.contains('\n') {
                files.push(name);
            } else {
                links.push(name);
            }
        }
        Ok(())
    }
    let (mut files, mut links) = (vec![], vec![]);
    walk(dir, dir, &mut files, &mut links)?;
    files.retain(|f| !GENERATED.contains(&f.as_str()));
    let hashes = hash_files(dir, &files)?;
    // A link never equals an upstream file, so it counts as a local edit or an extra file.
    Ok(files.into_iter().zip(hashes).chain(links.into_iter().map(|l| (l, "link".into()))).collect())
}

pub fn diff(local: &BTreeMap<String, String>, wanted: &BTreeMap<String, String>) -> Diff {
    let mut diff = Diff::default();
    for (file, blob) in wanted {
        match local.get(file) {
            None => diff.missing.push(file.clone()),
            Some(have) if have != blob => diff.changed.push(file.clone()),
            Some(_) => {}
        }
    }
    diff.extra = local.keys().filter(|f| !wanted.contains_key(*f)).cloned().collect();
    diff
}

impl Profile {
    pub fn open() -> Result<Profile> {
        let home = match std::env::var_os("HERDR_APP_HOME").filter(|h| !h.is_empty()) {
            Some(home) => PathBuf::from(home),
            None => std::env::home_dir().context("HOME is not set")?.join(".config/herdr-app"),
        };
        let home = fs::canonicalize(&home)
            .with_context(|| format!("no Herdr profile at {}. Open Herdr App once first", home.display()))?;
        let shipped = read_json(&home.join("installed.json"))?;
        let shipped = shipped.as_object().context("installed.json is not an object")?.keys().cloned().collect();
        Ok(Profile { home, shipped })
    }

    pub fn is_shipped(&self, id: &str) -> bool {
        self.shipped.contains(id)
    }

    pub fn mod_dir(&self, id: &str) -> PathBuf {
        self.home.join("mods").join(id)
    }

    /// The text of the settings an installer may edit: shortcuts, layouts and settings.json.
    pub fn settings(&self) -> Result<BTreeMap<String, String>> {
        let mut names = vec!["keys.json".to_owned(), "settings.json".to_owned()];
        for entry in fs::read_dir(self.home.join("layouts"))? {
            names.push(format!("layouts/{}", entry?.file_name().to_string_lossy()));
        }
        Ok(names.into_iter().filter_map(|n| Some((n.clone(), fs::read_to_string(self.home.join(n)).ok()?))).collect())
    }

    /// Whether an installed mod has a view, and its mod.json.
    pub fn entry_point(&self, id: &str) -> (bool, Value) {
        let dir = self.mod_dir(id);
        (dir.join("main.js").is_file(), read_json(&dir.join("mod.json")).unwrap_or_default())
    }

    /// Curator's scratch space on the profile's own filesystem, so a rename is one step.
    pub fn scratch(&self) -> PathBuf {
        self.home.join("data/herdr-curator")
    }

    pub fn mod_ids(&self) -> Result<Vec<String>> {
        let mut ids = vec![];
        for entry in fs::read_dir(self.home.join("mods"))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() && !name.starts_with('.') {
                ids.push(name);
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// herdr-pkg keeps its own records; two managers must not own the same folder.
    pub fn herdr_pkg_tracks(&self, id: &str) -> bool {
        read_json(&self.home.join("data/pkg/packages.json"))
            .is_ok_and(|p| p["packages"].get(format!("mod:{id}")).is_some())
    }

    /// Where the mod will show up, following what Herdr does the first time it sees a folder.
    pub fn placement(&self, found: &Mod, meta: &Value) -> String {
        let shared = read_json(&self.home.join("shared.json")).unwrap_or_default();
        let layout = shared["layout"].as_str().unwrap_or("main");
        let personal = !self.shipped.contains(&format!("layout:{layout}"));
        let seen = read_json(&self.home.join("seen.json")).unwrap_or_default();
        let seen = |name: &str| seen.as_array().is_some_and(|s| s.iter().any(|v| v == name));
        let mut notes = vec![];
        if found.has("main.js") {
            // Herdr docks a mod without a place on the right.
            let place = meta["place"].as_str().unwrap_or("right");
            notes.push(if place == "none" {
                "No automatic place; a key, layout or command opens it".to_owned()
            } else if seen(&found.id) {
                "Herdr has seen this mod before and will not dock it again".to_owned()
            } else if personal {
                format!("Herdr will dock it on the {} of {layout}", place.escape_debug())
            } else {
                format!("Herdr does not dock mods into {layout}, a shipped layout")
            });
        }
        if found.has("link.js") {
            notes.push(if personal && !seen(&format!("links:{}", found.id)) {
                format!("Herdr will add it to the link handlers of {layout}")
            } else {
                "Handles links once a personal layout lists it in link_handlers".to_owned()
            });
        }
        notes.join("; ")
    }

    pub fn check(&self, dir: &Path) -> Result<()> {
        let out = Command::new("herdr-app")
            .arg("check")
            .arg(dir)
            .env("HERDR_APP_HOME", &self.home)
            .output()
            .context("cannot run herdr-app check")?;
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<_> = text.lines().filter(|l| !l.is_empty() && !l.contains("zbus::")).collect();
        ensure!(out.status.success(), "herdr-app check failed:\n{}", lines.join("\n"));
        Ok(())
    }

    /// Personal layouts that show the mod or send it links, with that part taken out.
    pub fn layouts_without(&self, id: &str) -> Result<Vec<LayoutEdit>> {
        let mut edits = vec![];
        for entry in fs::read_dir(self.home.join("layouts"))? {
            let path = entry?.path();
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if path.extension().is_none_or(|e| e != "json") || self.shipped.contains(&format!("layout:{name}")) {
                continue;
            }
            let before = fs::read_to_string(&path)?;
            let mut layout: Value =
                serde_json::from_str(&before).with_context(|| format!("cannot read {}", path.display()))?;
            let removed = strip(&mut layout, id);
            let left = count(&layout, id);
            if removed + left > 0 {
                edits.push(LayoutEdit { name, edit: Edit::new(path, before, &layout)?, removed, left });
            }
        }
        edits.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(edits)
    }

    pub fn keys(&self) -> Result<Value> {
        let keys = read_json(&self.home.join("keys.json"))?;
        let sections = keys.as_object().is_some_and(|keys| keys.values().all(Value::is_object));
        ensure!(sections, "keys.json does not hold sections of shortcuts");
        Ok(keys)
    }

    fn edit_keys(&self, change: impl FnOnce(&mut Value)) -> Result<Edit> {
        let path = self.home.join("keys.json");
        let before = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut keys = self.keys()?;
        change(&mut keys);
        Edit::new(path, before, &keys)
    }

    /// Adds the shortcuts that are still free, and says which those were.
    pub fn bind(&self, id: &str, wanted: &[Key]) -> Result<(Edit, Vec<Key>)> {
        let mut added = vec![];
        let edit = self.edit_keys(|keys| {
            for key in wanted {
                if keys::refusal(keys, id, key).is_none() {
                    keys[&key.section][&key.key] = key.action.clone();
                    added.push(key.clone());
                }
            }
        })?;
        Ok((edit, added))
    }

    /// Takes out shortcuts Curator added, unless they do something else by now.
    pub fn unbind(&self, added: &[Key]) -> Result<Edit> {
        self.edit_keys(|keys| {
            for key in added {
                let Some(section) = keys.get_mut(&key.section).and_then(Value::as_object_mut) else { continue };
                if section.get(&key.key) == Some(&key.action) {
                    section.shift_remove(&key.key);
                }
                if section.is_empty()
                    && let Some(keys) = keys.as_object_mut()
                {
                    keys.shift_remove(&key.section);
                }
            }
        })
    }
}

/// A new version of one of the user's JSON files.
pub struct Edit {
    path: PathBuf,
    before: String,
    after: String,
}

pub struct LayoutEdit {
    pub name: String,
    pub edit: Edit,
    pub removed: usize,
    /// References Curator cannot take out without changing the layout's structure.
    pub left: usize,
}

impl Edit {
    fn new(path: PathBuf, before: String, after: &Value) -> Result<Edit> {
        let after = serde_json::to_string_pretty(after)? + if before.ends_with('\n') { "\n" } else { "" };
        Ok(Edit { path, before, after })
    }

    pub fn apply(&self) -> Result<()> {
        ensure!(fs::read_to_string(&self.path)? == self.before, "{} changed meanwhile; try again", self.path.display());
        write_atomic(&self.path, &self.after)
    }

    pub fn undo(&self) -> Result<()> {
        write_atomic(&self.path, &self.before)
    }
}

fn shows(node: &Value, id: &str) -> bool {
    node["content"]["mod"] == id
}

fn strip(node: &mut Value, id: &str) -> usize {
    match node {
        Value::Array(items) => {
            let before = items.len();
            items.retain(|item| !shows(item, id));
            before - items.len() + items.iter_mut().map(|item| strip(item, id)).sum::<usize>()
        }
        Value::Object(fields) => {
            let mut removed = 0;
            for (name, field) in fields {
                if name == "link_handlers" && let Value::Array(handlers) = field {
                    let before = handlers.len();
                    handlers.retain(|h| h != id);
                    removed += before - handlers.len();
                }
                removed += strip(field, id);
            }
            removed
        }
        _ => 0,
    }
}

fn count(node: &Value, id: &str) -> usize {
    match node {
        Value::Array(items) => items.iter().map(|item| count(item, id)).sum(),
        Value::Object(fields) => {
            usize::from(fields.get("mod").is_some_and(|m| m == id)) + fields.values().map(|f| count(f, id)).sum::<usize>()
        }
        _ => 0,
    }
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("cannot read {}", path.display()))
}
