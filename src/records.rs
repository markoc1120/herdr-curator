//! What Curator remembers: the portable plugins.toml and plugins.lock, and this profile's receipt.

use crate::keys::Key;
use crate::source::{Source, is_snapshot, is_under};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    plugin: Vec<Entry>,
}

/// One `[[plugin]]` in plugins.toml.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    source: Option<String>,
    /// A folder on this machine instead of a Git source.
    path: Option<String>,
    #[serde(default)]
    pub subdir: String,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub mods: Option<Vec<String>>,
    /// The author's own installer: a shell command, run in a copy of the repository.
    pub install: Option<String>,
    /// Files the repository lacks, such as a built program, and where to download them.
    #[serde(default)]
    pub download: BTreeMap<String, String>,
}

impl Entry {
    pub fn origin(&self) -> Result<Source> {
        if self.install.is_some() {
            let plain = self.source.is_some() && self.subdir.is_empty();
            let named = self.mods.as_ref().is_some_and(|mods| !mods.is_empty());
            ensure!(plain && named, "a [[plugin]] with install needs source and mods, and has no subdir");
        }
        if !self.download.is_empty() {
            let one = self.source.is_some() && self.mods.as_ref().is_some_and(|mods| mods.len() == 1);
            ensure!(one && self.install.is_none(), "a [[plugin]] with download needs source and one mod, and no install");
        }
        match (&self.source, &self.path) {
            (Some(source), None) => {
                ensure!(!source.starts_with(['/', '.', '~']), "{source}: write a local folder as path = \"...\"");
                let (source, tree) = Source::parse(source)?;
                ensure!(tree.is_none(), "{}: use subdir and ref instead of a /tree/ URL", source.name);
                Ok(source)
            }
            (None, Some(path)) => {
                ensure!(self.reference.is_none(), "{path}: a local folder has no ref");
                Source::folder(path)
            }
            _ => bail!("each [[plugin]] needs either source or path"),
        }
    }

    /// Whether this entry is the one that asked for a mod.
    fn covers(&self, id: &str, source: &str, path: &str) -> bool {
        self.origin().is_ok_and(|s| s.name == source)
            && is_under(path, self.subdir.trim_matches('/'))
            && self.mods.as_ref().is_none_or(|mods| mods.iter().any(|m| m == id))
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Lock {
    #[serde(default, rename = "mod")]
    mods: Vec<Locked>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Locked {
    pub id: String,
    pub source: String,
    pub path: String,
    pub commit: String,
    /// The SHA-256 of each downloaded file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub download: BTreeMap<String, String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Receipt {
    mods: BTreeMap<String, Installed>,
}

/// A mod Curator owns in this profile, with the Git blob id of every file it wrote.
#[derive(Clone, Deserialize, Serialize)]
pub struct Installed {
    pub source: String,
    pub path: String,
    pub commit: String,
    pub files: BTreeMap<String, String>,
    /// The installer that made this mod. Its files are not Curator's: `path` and `files` are empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// The SHA-256 of each downloaded file. `files` has them too.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub download: BTreeMap<String, String>,
    /// Shortcuts Curator added to keys.json.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<Key>,
}

struct Document {
    path: PathBuf,
    saved: Option<String>,
}

impl Document {
    fn load(path: PathBuf) -> Result<Document> {
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Document { path, saved: Some(text) }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Document { path, saved: None }),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    fn text(&self) -> &str {
        self.saved.as_deref().unwrap_or_default()
    }
}

pub struct Records {
    config_doc: DocumentMut,
    config: Config,
    lock: Lock,
    receipt: Receipt,
    /// plugins.toml, plugins.lock, receipt
    documents: [Document; 3],
}

impl Records {
    pub fn load(config_dir: &Path, receipt: PathBuf) -> Result<Records> {
        let documents = [
            Document::load(config_dir.join("plugins.toml"))?,
            Document::load(config_dir.join("plugins.lock"))?,
            Document::load(receipt)?,
        ];
        let at = |i: usize| format!("cannot read {}", documents[i].path.display());
        let config_doc: DocumentMut = documents[0].text().parse().with_context(|| at(0))?;
        let config: Config = toml_edit::de::from_str(documents[0].text()).with_context(|| at(0))?;
        for entry in &config.plugin {
            entry.origin().with_context(|| at(0))?;
        }
        let lock = toml_edit::de::from_str(documents[1].text()).with_context(|| at(1))?;
        let receipt = match &documents[2].saved {
            Some(text) => serde_json::from_str(text).with_context(|| at(2))?,
            None => Receipt::default(),
        };
        Ok(Records { config_doc, config, lock, receipt, documents })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.config.plugin
    }

    pub fn locked(&self) -> &[Locked] {
        &self.lock.mods
    }

    pub fn installed(&self) -> &BTreeMap<String, Installed> {
        &self.receipt.mods
    }

    /// The entry in plugins.toml that asks for this mod.
    pub fn entry(&self, id: &str, source: &str, path: &str) -> Option<&Entry> {
        self.config.plugin.iter().find(|e| e.covers(id, source, path))
    }

    /// The source plugins.toml or plugins.lock already uses for this id, if it is another one.
    pub fn other_source(&self, id: &str, source: &str) -> Option<&str> {
        self.lock.mods.iter().find(|l| l.id == id && l.source != source).map(|l| l.source.as_str())
    }

    /// Records an installed mod everywhere, adding it to plugins.toml unless an entry covers it.
    pub fn add(&mut self, id: &str, mod_: Installed, subdir: &str, reference: Option<&str>) -> Result<()> {
        if self.entry(id, &mod_.source, &mod_.path).is_none() {
            self.declare(id, &mod_.source, subdir, reference)?;
        }
        self.lock.mods.retain(|l| l.id != id);
        // Another machine cannot fetch a snapshot, so there is nothing to lock.
        if !is_snapshot(&mod_.source) {
            self.lock.mods.push(Locked {
                id: id.to_owned(),
                source: mod_.source.clone(),
                path: mod_.path.clone(),
                commit: mod_.commit.clone(),
                download: mod_.download.clone(),
            });
            self.lock.mods.sort_by(|a, b| a.id.cmp(&b.id));
        }
        self.receipt.mods.insert(id.to_owned(), mod_);
        self.save()
    }

    fn declare(&mut self, id: &str, source: &str, subdir: &str, reference: Option<&str>) -> Result<()> {
        let same = |e: &Entry| {
            e.origin().is_ok_and(|s| s.name == source)
                && e.subdir.trim_matches('/') == subdir
                && e.reference.as_deref() == reference
                && e.mods.is_some()
        };
        let index = self.config.plugin.iter().position(same);
        let tables = self.tables()?;
        if let Some(index) = index {
            let mods = tables.get_mut(index).and_then(|t| t["mods"].as_array_mut());
            mods.context("plugins.toml: mods is not a list")?.push(id);
        } else {
            let mut table = Table::new();
            if source.starts_with('/') {
                let home = std::env::home_dir().and_then(|h| Some(Path::new(source).strip_prefix(h).ok()?.to_owned()));
                table["path"] = value(home.map_or(source.to_owned(), |rest| format!("~/{}", rest.display())));
            } else {
                table["source"] = value(source);
            }
            if !subdir.is_empty() {
                table["subdir"] = value(subdir);
            }
            if let Some(reference) = reference {
                table["ref"] = value(reference);
            }
            table["mods"] = value(Array::from_iter([id]));
            tables.push(table);
        }
        self.reparse()
    }

    /// Forgets a mod. Only the entry that asked for it changes in plugins.toml.
    pub fn remove(&mut self, id: &str) -> Result<()> {
        let Some(installed) = self.receipt.mods.remove(id) else { bail!("{id} is not managed") };
        // The lock may already name the source that replaces this one.
        self.lock.mods.retain(|l| l.id != id || l.source != installed.source);
        let covering = |e: &Entry| e.covers(id, &installed.source, &installed.path);
        while let Some(index) = self.config.plugin.iter().position(covering) {
            let last = self.config.plugin[index].mods.as_ref().is_none_or(|m| m.iter().all(|m| m == id));
            let tables = self.tables()?;
            if last {
                remove_table(&mut self.config_doc, index);
            } else if let Some(mods) = tables.get_mut(index).and_then(|t| t["mods"].as_array_mut()) {
                mods.retain(|m| m.as_str() != Some(id));
            }
            self.reparse()?;
        }
        self.save()
    }

    fn tables(&mut self) -> Result<&mut ArrayOfTables> {
        let item = self.config_doc.entry("plugin").or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
        item.as_array_of_tables_mut().context("plugins.toml: write plugins as [[plugin]] tables")
    }

    fn reparse(&mut self) -> Result<()> {
        // Positions and comments only settle once the document is printed.
        self.config_doc = self.config_doc.to_string().parse()?;
        self.config = toml_edit::de::from_str(&self.config_doc.to_string())?;
        Ok(())
    }

    /// Writes what changed. If one file fails, the ones already written go back.
    fn save(&mut self) -> Result<()> {
        let texts = [
            self.config_doc.to_string(),
            toml_edit::ser::to_string_pretty(&self.lock)?,
            serde_json::to_string_pretty(&self.receipt)? + "\n",
        ];
        for (i, text) in texts.iter().enumerate() {
            if self.documents[i].text() == text {
                continue;
            }
            if let Err(error) = write_atomic(&self.documents[i].path, text) {
                for document in &self.documents[..i] {
                    let restored = match &document.saved {
                        Some(text) => write_atomic(&document.path, text),
                        None => fs::remove_file(&document.path).or_else(ignore_missing).map_err(Into::into),
                    };
                    if let Err(e) = restored {
                        eprintln!("Restore {} by hand: {e:#}", document.path.display());
                    }
                }
                return Err(error);
            }
        }
        for (document, text) in self.documents.iter_mut().zip(texts) {
            document.saved = Some(text);
        }
        Ok(())
    }
}

/// Removes a table and the comment attached to it, but keeps comments set apart by a blank line.
fn remove_table(doc: &mut DocumentMut, index: usize) {
    let Some(tables) = doc.get_mut("plugin").and_then(Item::as_array_of_tables_mut) else { return };
    let removed = tables.remove(index);
    let prefix = removed.decor().prefix().and_then(|p| p.as_str()).unwrap_or_default();
    let kept = prefix.rfind("\n\n").map_or("", |end| &prefix[..end + 1]).to_owned();
    if kept.trim().is_empty() {
        return;
    }
    if let Some(next) = tables.get_mut(index) {
        let own = next.decor().prefix().and_then(|p| p.as_str()).unwrap_or_default().to_owned();
        next.decor_mut().set_prefix(kept + &own);
    } else {
        let trailing = doc.trailing().as_str().unwrap_or_default().to_owned();
        doc.set_trailing(kept + &trailing);
    }
}

pub fn ignore_missing(error: std::io::Error) -> std::io::Result<()> {
    if error.kind() == ErrorKind::NotFound { Ok(()) } else { Err(error) }
}

/// Replaces a file in one step. A symlink into dotfiles stays a symlink.
pub fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let target = if path.is_symlink() { fs::canonicalize(path)? } else { path.to_owned() };
    let dir = target.parent().context("no parent folder")?;
    let name = target.file_name().context("no file name")?.to_string_lossy();
    let temp = dir.join(format!(".{name}.curator-tmp"));
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = fs::File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &target)
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}
