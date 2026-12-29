mod profile;
mod records;
mod source;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use profile::{Profile, diff, scan};
use records::{Entry, Installed, Records};
use source::{Mod, Repo, Source, clean_subdir, is_under};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// A plugin manager for Herdr App
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Review and install mods from a Git repository
    Add {
        /// owner/repo, a GitHub URL (also /tree/REF/PATH), or a path to a local Git repository
        source: String,
        /// Only look for mods in this folder of the repository
        #[arg(long)]
        subdir: Option<String>,
        /// Which mod to install, when the source has several (repeatable)
        #[arg(long = "mod", value_name = "ID")]
        mods: Vec<String>,
    },
    /// Show installed mods, where they came from and whether they were edited
    List {
        #[arg(long)]
        json: bool,
    },
    /// Remove a mod Curator installed
    Remove { id: String },
    /// Install the mods in plugins.toml that are missing here, at their locked commits
    Sync,
}

fn main() {
    let result = match Cli::parse().command {
        Commands::Add { source, subdir, mods } => App::open().and_then(|mut app| app.add(&source, subdir, &mods)),
        Commands::List { json } => App::open().and_then(|app| app.list(json)),
        Commands::Remove { id } => App::open().and_then(|mut app| app.remove(&id)),
        Commands::Sync => App::open().and_then(|mut app| app.sync()),
    };
    if let Err(error) = result {
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
}

struct App {
    profile: Profile,
    records: Records,
    cache: PathBuf,
    /// Held until exit, so two runs cannot overwrite each other's records.
    _running: fs::File,
}

/// One approved change to the profile.
struct Item<'a> {
    repo: &'a Repo,
    found: Mod,
    commit: String,
    takeover: bool,
    subdir: String,
    reference: Option<String>,
}

enum State {
    Current,
    Install,
    /// The folder already holds this commit's files.
    TakeOver(String, Mod),
}

fn xdg(name: &str, fallback: &str) -> Result<PathBuf> {
    let base = std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = match base {
        Some(base) => base,
        None => std::env::home_dir().context("HOME is not set")?.join(fallback),
    };
    Ok(base.join("herdr-curator"))
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn confirm(question: &str) -> Result<bool> {
    print!("\n{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Picks mods by id, or the only one there is.
fn select(mods: Vec<Mod>, skipped: &[String], ids: &[String]) -> Result<Vec<Mod>> {
    let listing = || mods.iter().map(|m| format!("\n  {}  ({})", m.id, m.path)).collect::<String>();
    if mods.is_empty() {
        let near: String = skipped.iter().map(|s| format!("\n  {s}")).collect();
        bail!("no mods found. A mod is a mods/<id>/ folder with mod.json and main.js or link.js{near}");
    }
    if ids.is_empty() {
        ensure!(mods.len() == 1, "found several mods; choose with --mod ID (or mods = [...]):{}", listing());
        return Ok(mods);
    }
    let mut chosen: Vec<Mod> = vec![];
    for id in ids.iter().collect::<BTreeSet<_>>() {
        let matching: Vec<_> = mods.iter().filter(|m| m.id == *id).collect();
        match matching[..] {
            [found] => chosen.push(found.clone()),
            [] => bail!("no mod named {id}; found:{}", listing()),
            _ => bail!("{id} exists more than once; narrow it with a subdirectory:{}", listing()),
        }
    }
    Ok(chosen)
}

/// How many upstream files a folder lacks, or None if it is not a copy of `found`. Installers often
/// leave tests out, so absent files are fine; edited ones, or no entry point, are not.
fn absent(local: &BTreeMap<String, String>, found: &Mod) -> Option<usize> {
    let differences = diff(local, &found.blobs());
    let entry = ["main.js", "link.js"].iter().any(|f| found.has(f) && local.contains_key(*f));
    (entry && differences.changed.is_empty()).then_some(differences.missing.len())
}

/// Only what is really there becomes Curator's.
fn present(mut found: Mod, local: &BTreeMap<String, String>) -> Mod {
    found.files.retain(|f| local.contains_key(&f.path));
    found
}

impl App {
    fn open() -> Result<App> {
        let profile = Profile::open()?;
        let data = xdg("XDG_DATA_HOME", ".local/share")?;
        fs::create_dir_all(&data).with_context(|| format!("cannot create {}", data.display()))?;
        let running = fs::File::create(data.join("running.lock"))?;
        ensure!(running.try_lock().is_ok(), "another herdr-curator is running");
        let home = profile.home.to_str().context("the Herdr profile path is not UTF-8")?;
        let receipt = home.trim_start_matches('/').replace('%', "%25").replace('/', "%2F");
        let receipt = data.join("receipts").join(receipt + ".json");
        let records = Records::load(&xdg("XDG_CONFIG_HOME", ".config")?, receipt)?;
        Ok(App { profile, records, cache: xdg("XDG_CACHE_HOME", ".cache")?, _running: running })
    }

    fn add(&mut self, input: &str, subdir: Option<String>, ids: &[String]) -> Result<()> {
        let (source, tree) = Source::parse(input)?;
        ensure!(tree.is_none() || subdir.is_none(), "use either a /tree/ URL or --subdir, not both");
        let repo = Repo::open(&source, &self.cache)?;
        let mut at = match &tree {
            Some(tree) => repo.resolve_tree(tree)?,
            None => repo.latest(None)?,
        };
        if let Some(subdir) = subdir {
            at.subdir = clean_subdir(&subdir)?;
        }
        let (mods, skipped) = repo.discover(&at.commit, &at.subdir)?;
        let mut items = vec![];
        for found in select(mods, &skipped, ids)? {
            let (takeover, commit, found) = match self.state(&repo, &at.commit, &found, true)? {
                State::Install => (false, at.commit.clone(), found),
                State::TakeOver(commit, found) => (true, commit, found),
                State::Current => {
                    let installed = self.records.installed()[&found.id].clone();
                    println!("{} is already installed at {}.", found.id, short(&installed.commit));
                    self.records.add(&found.id, installed, &at.subdir, at.reference.as_deref())?;
                    continue;
                }
            };
            items.push(Item {
                repo: &repo,
                found,
                commit,
                takeover,
                subdir: at.subdir.clone(),
                reference: at.reference.clone(),
            });
        }
        let failed = self.review_and_apply(&items)?;
        ensure!(failed == 0, "{failed} not installed");
        Ok(())
    }

    /// What installing `found` would mean here. Refuses anything that is not Curator's to change.
    fn state(&self, repo: &Repo, commit: &str, found: &Mod, search_history: bool) -> Result<State> {
        let id = &found.id;
        let source = &repo.source.name;
        found.validate(repo)?;
        ensure!(!self.profile.is_shipped(id), "{id} is one of Herdr's own mods");
        if let Some(other) = self.records.other_source(id, source) {
            bail!("{id} already comes from {other}; remove that one first");
        }
        let dir = self.profile.mod_dir(id);
        let exists = dir.symlink_metadata().is_ok();
        if let Some(installed) = self.records.installed().get(id) {
            ensure!(
                installed.source == *source && installed.path == found.path,
                "{id} is already installed from {} ({})",
                installed.source,
                installed.path
            );
            if !exists {
                return Ok(State::Install);
            }
            let edits = diff(&scan(&dir)?, &installed.files);
            ensure!(edits.matches(), "{id} is installed, but has local edits: {}", edits.edits());
            ensure!(
                installed.commit == commit || installed.files == found.blobs(),
                "{id} is installed at {}, not {}. Updating is not supported yet; remove it and add it again",
                short(&installed.commit),
                short(commit)
            );
            return Ok(State::Current);
        }
        if !exists {
            return Ok(State::Install);
        }
        ensure!(!self.profile.herdr_pkg_tracks(id), "herdr-pkg already manages {id}");
        ensure!(!dir.is_symlink(), "{} is a link; Curator leaves it alone", dir.display());
        let local = scan(&dir)?;
        let differences = diff(&local, &found.blobs());
        if search_history {
            if let Some((commit, old)) = repo.closest_in_history(commit, &found.path, |old| absent(&local, old))? {
                return Ok(State::TakeOver(commit, present(old, &local)));
            }
        } else if absent(&local, found).is_some() {
            return Ok(State::TakeOver(commit.to_owned(), present(found.clone(), &local)));
        }
        bail!("mods/{id} already exists and differs from {source}: {}", differences.edits())
    }

    /// Shows one plan, asks once, then applies each mod on its own. Returns how many failed.
    fn review_and_apply(&mut self, items: &[Item]) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let stage = self.cache.join("stage");
        let _ = fs::remove_dir_all(&stage);
        for item in items {
            let dir = stage.join(&item.found.id);
            item.repo.extract(&item.found, &dir)?;
            self.show(item, &dir)?;
        }
        println!("\nMods run with your user permissions.");
        let question = if items.iter().all(|i| i.takeover) { "Manage with Curator?" } else { "Approve, check and install?" };
        if !confirm(question)? {
            fs::remove_dir_all(&stage)?;
            println!("Cancelled. Nothing changed.");
            return Ok(0);
        }
        let mut failed = 0;
        for item in items {
            let id = &item.found.id;
            match self.apply(item, &stage.join(id)) {
                Ok(()) if item.takeover => println!("{id}: now managed at {}.", short(&item.commit)),
                Ok(()) => println!("{id}: installed. {}", how_to_open(&item.found, &item.found.validate(item.repo)?)),
                Err(error) => {
                    failed += 1;
                    eprintln!("{id}: {error:#}");
                }
            }
        }
        fs::remove_dir_all(&stage)?;
        Ok(failed)
    }

    fn show(&self, item: &Item, stage: &std::path::Path) -> Result<()> {
        let Item { repo, found, commit, .. } = item;
        println!("\n{} {}\n", if item.takeover { "Take over" } else { "Install" }, found.id);
        println!("  Source       {} · {}", repo.source.name, found.path);
        println!("  Commit       {commit}");
        println!("  Destination  {}", self.profile.mod_dir(&found.id).display());
        if item.takeover {
            println!("  Files        {} already match; none will be rewritten", found.files.len());
            let upstream = repo.files(commit, &found.path)?.files;
            let absent: Vec<_> = upstream.into_iter().map(|f| f.path).filter(|f| !found.has(f)).collect();
            if !absent.is_empty() {
                println!("  Not here     {} (stays that way)", absent.join(", ").escape_debug());
            }
            let extra = diff(&scan(&self.profile.mod_dir(&found.id))?, &found.blobs()).extra;
            if !extra.is_empty() {
                println!("  Yours        {}", extra.join(", ").escape_debug());
            }
            return Ok(());
        }
        println!("  Layout       {}", self.profile.placement(found, &found.validate(repo)?));
        for key in repo.suggested_keys(commit, found.package())? {
            println!("  Key          {key}, suggested but not added");
        }
        if let Some(page) = repo.source.page(commit, found.package()) {
            println!("  Instructions {page}");
        }
        println!("  Inspect      {}", stage.display());
        println!("  Files        {}", found.files.len());
        for file in &found.files {
            println!("               {}", file.path);
        }
        Ok(())
    }

    fn apply(&mut self, item: &Item, stage: &std::path::Path) -> Result<()> {
        let id = &item.found.id;
        let dir = self.profile.mod_dir(id);
        let installed = Installed {
            source: item.repo.source.name.clone(),
            path: item.found.path.clone(),
            commit: item.commit.clone(),
            files: item.found.blobs(),
        };
        if item.takeover {
            ensure!(diff(&scan(&dir)?, &installed.files).matches(), "the files changed meanwhile; try again");
            return self.records.add(id, installed, &item.subdir, item.reference.as_deref());
        }
        self.profile.check(stage)?;
        // The check ran the mod's code, so install a fresh copy of what was reviewed.
        let ready = self.profile.scratch().join(format!("install-{id}"));
        let _ = fs::remove_dir_all(&ready);
        let published = item.repo.extract(&item.found, &ready).and_then(|()| {
            ensure!(dir.symlink_metadata().is_err(), "{} appeared meanwhile", dir.display());
            fs::rename(&ready, &dir).with_context(|| format!("cannot write {}", dir.display()))
        });
        if let Err(error) = published {
            let _ = fs::remove_dir_all(&ready);
            return Err(error);
        }
        if let Err(error) = self.records.add(id, installed, &item.subdir, item.reference.as_deref()) {
            let undone = fs::rename(&dir, &ready).and_then(|()| fs::remove_dir_all(&ready));
            return Err(match undone {
                Ok(()) => error.context("not installed"),
                Err(e) => error.context(format!("{} is installed but not recorded ({e}); add it again", dir.display())),
            });
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        let mut problems = 0;
        let mut repos: BTreeMap<String, Repo> = BTreeMap::new();
        let mut wanted = vec![];
        let mut declared = BTreeSet::new();
        for entry in self.records.entries().to_vec() {
            match self.resolve(&entry, &mut repos) {
                Ok(found) => {
                    for (source, commit, found) in found {
                        if declared.insert(found.id.clone()) {
                            wanted.push((source, commit, found, entry.clone()));
                        } else {
                            problems += 1;
                            eprintln!("{} is declared twice in plugins.toml", found.id);
                        }
                    }
                }
                Err(error) => {
                    problems += 1;
                    eprintln!("{}: {error:#}", entry.source);
                }
            }
        }
        let mut items = vec![];
        for (source, commit, found, entry) in wanted {
            let repo = &repos[&source];
            let (takeover, commit, found) = match self.state(repo, &commit, &found, false) {
                Ok(State::Current) => {
                    // Rewrites a lost lock entry; otherwise nothing changes on disk.
                    let installed = self.records.installed()[&found.id].clone();
                    self.records.add(&found.id, installed, "", None)?;
                    continue;
                }
                Ok(State::Install) => (false, commit, found),
                Ok(State::TakeOver(commit, found)) => (true, commit, found),
                Err(error) => {
                    problems += 1;
                    eprintln!("{error:#}");
                    continue;
                }
            };
            let subdir = clean_subdir(&entry.subdir)?;
            items.push(Item { repo, found, commit, takeover, subdir, reference: entry.reference });
        }
        for (id, mod_) in self.records.installed() {
            if !self.records.declares(id, &mod_.source, &mod_.path) {
                println!("{id} is installed but not in plugins.toml. Run `herdr-curator remove {id}` to remove it.");
            }
        }
        if items.is_empty() && problems == 0 {
            println!("Every mod in plugins.toml is installed.");
        }
        problems += self.review_and_apply(&items)?;
        ensure!(problems == 0, "{problems} not in sync");
        Ok(())
    }

    /// The mods an entry asks for, at their locked commits or, for new ones, the newest.
    fn resolve(&self, entry: &Entry, repos: &mut BTreeMap<String, Repo>) -> Result<Vec<(String, String, Mod)>> {
        let (source, tree) = Source::parse(&entry.source)?;
        ensure!(tree.is_none(), "use subdir and ref instead of a /tree/ URL");
        let subdir = clean_subdir(&entry.subdir)?;
        let name = source.name.clone();
        let locked: Vec<_> = self
            .records
            .locked()
            .iter()
            .filter(|l| l.source == name && is_under(&l.path, &subdir))
            .filter(|l| entry.mods.as_ref().is_none_or(|ids| ids.contains(&l.id)))
            .cloned()
            .collect();
        if !repos.contains_key(&name) {
            repos.insert(name.clone(), Repo::open(&source, &self.cache)?);
        }
        let repo = &repos[&name];
        let mut found = vec![];
        for lock in &locked {
            repo.require(&lock.commit)?;
            let (mods, _) = repo.discover(&lock.commit, &lock.path)?;
            let locked = mods.into_iter().find(|m| m.path == lock.path && m.id == lock.id);
            let locked = locked.with_context(|| format!("{} is not at {} in {}", lock.id, lock.path, short(&lock.commit)))?;
            found.push((name.clone(), lock.commit.clone(), locked));
        }
        let new: Vec<_> = entry.mods.iter().flatten().filter(|id| !locked.iter().any(|l| l.id == **id)).cloned().collect();
        if !new.is_empty() || (entry.mods.is_none() && locked.is_empty()) {
            let at = repo.latest(entry.reference.as_deref())?;
            let (mods, skipped) = repo.discover(&at.commit, &subdir)?;
            found.extend(select(mods, &skipped, &new)?.into_iter().map(|m| (name.clone(), at.commit.clone(), m)));
        }
        Ok(found)
    }

    fn list(&self, json: bool) -> Result<()> {
        let mut rows = vec![];
        let ids = self.profile.mod_ids()?.into_iter().chain(self.records.installed().keys().cloned());
        for id in ids.collect::<BTreeSet<_>>() {
            let installed = self.records.installed().get(&id);
            let dir = self.profile.mod_dir(&id);
            let (state, edits) = match installed {
                Some(_) if !dir.exists() => ("missing", String::new()),
                Some(mod_) => match diff(&scan(&dir)?, &mod_.files) {
                    d if d.matches() => ("managed", String::new()),
                    d => ("edited", d.edits()),
                },
                None if self.profile.is_shipped(&id) => ("shipped", String::new()),
                None => ("unmanaged", String::new()),
            };
            rows.push((id, state, installed, edits));
        }
        if json {
            let rows: Vec<_> = rows
                .iter()
                .map(|(id, state, mod_, edits)| {
                    serde_json::json!({
                        "id": id,
                        "state": state,
                        "source": mod_.map(|m| &m.source),
                        "path": mod_.map(|m| &m.path),
                        "commit": mod_.map(|m| &m.commit),
                        "edits": edits,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
            return Ok(());
        }
        let shipped = rows.iter().filter(|r| r.1 == "shipped").count();
        rows.retain(|r| r.1 != "shipped");
        rows.sort_by_key(|r| r.2.is_none());
        let width = rows.iter().map(|r| r.0.len()).max().unwrap_or_default();
        for (id, state, mod_, edits) in &rows {
            let from = mod_.map(|m| format!("{} {}", short(&m.commit), m.source)).unwrap_or_default();
            println!("{}", format!("{id:width$}  {state:9}  {from}  {edits}").trim_end());
        }
        println!("{shipped} shipped with Herdr");
        Ok(())
    }

    fn remove(&mut self, id: &str) -> Result<()> {
        let Some(installed) = self.records.installed().get(id).cloned() else {
            bail!("Curator does not manage {id}");
        };
        let dir = self.profile.mod_dir(id);
        ensure!(!dir.is_symlink(), "{} is a link; Curator leaves it alone", dir.display());
        let look = || -> Result<_> {
            if !dir.exists() {
                return Ok(vec![]);
            }
            let now = diff(&scan(&dir)?, &installed.files);
            ensure!(now.changed.is_empty(), "{id} has local edits: {}. Undo or move them first", now.changed.join(", "));
            Ok(now.extra)
        };
        let extra = look()?;
        let layouts = self.profile.layouts_without(id)?;
        println!("\nRemove {id}\n\n  Deletes  {} files in {}", installed.files.len(), dir.display());
        for layout in &layouts {
            if layout.removed > 0 {
                println!("  Layout   {}: takes out {} reference(s)", layout.name, layout.removed);
            }
            if layout.left > 0 {
                println!("  Layout   {}: {} reference(s) need editing by hand", layout.name, layout.left);
            }
        }
        for file in &extra {
            println!("  Keeps    {}", dir.join(file).display().to_string().escape_debug());
        }
        for key in self.profile.keys_for(id) {
            println!("  Keeps    key {key}, which will do nothing");
        }
        let data = self.profile.home.join("data").join(id);
        if data.exists() {
            println!("  Keeps    {}", data.display());
        }
        if !confirm("Remove?")? {
            println!("Cancelled. Nothing changed.");
            return Ok(());
        }
        ensure!(look()? == extra, "the files changed meanwhile; try again");

        // Layouts first: Herdr reports an error for a block whose mod is gone.
        let mut edited = vec![];
        let aside = self.profile.scratch().join(format!("removed-{id}-{}", std::process::id()));
        let result = (|| {
            for layout in layouts.iter().filter(|l| l.removed > 0) {
                layout.apply()?;
                edited.push(layout);
            }
            if dir.exists() {
                fs::create_dir_all(self.profile.scratch())?;
                fs::rename(&dir, &aside).with_context(|| format!("cannot remove {}", dir.display()))?;
            }
            self.records.remove(id)
        })();
        if let Err(error) = result {
            if aside.exists() {
                fs::rename(&aside, &dir).with_context(|| format!("move {} back by hand", aside.display()))?;
            }
            for layout in edited {
                layout.undo()?;
            }
            return Err(error.context(format!("{id} was not removed")));
        }
        for file in &extra {
            let to = dir.join(file);
            fs::create_dir_all(to.parent().expect("inside the mod folder"))?;
            fs::rename(aside.join(file), &to).with_context(|| format!("your files are in {}", aside.display()))?;
        }
        if aside.exists() {
            fs::remove_dir_all(&aside)?;
        }
        // `herdr-app ls` leaves out mod panes, so Curator cannot check for one.
        println!("{id}: removed. If a pane still shows it, close that pane.");
        Ok(())
    }
}

fn how_to_open(found: &Mod, meta: &serde_json::Value) -> String {
    if !found.has("main.js") {
        "It handles links, so there is nothing to open.".to_owned()
    } else if meta.get("overlay").is_some() {
        format!("Open it with: herdr-app do mod.open --name {}", found.id)
    } else {
        format!("Open it with: herdr-app do pane.split --direction right --mod {}", found.id)
    }
}
