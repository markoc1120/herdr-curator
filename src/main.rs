mod keys;
mod profile;
mod records;
mod source;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use keys::Key;
use profile::{Edit, Profile, diff, scan};
use records::{Entry, Installed, Records};
use source::{Mod, Repo, Source, clean_subdir, is_under};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// A plugin manager for Herdr App
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Review and install mods from GitHub or a local folder
    Add {
        /// owner/repo, a GitHub URL (also /tree/REF/PATH), or a path to a local folder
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
    /// Review and install newer versions, or copy local folders again
    Update {
        /// Mods or sources to update; everything if you name none
        targets: Vec<String>,
    },
    /// Make this profile match plugins.toml and plugins.lock
    Sync,
}

fn main() {
    let result = match Cli::parse().command {
        Commands::Add { source, subdir, mods } => App::open().and_then(|mut app| app.add(&source, subdir, &mods)),
        Commands::List { json } => App::open().and_then(|app| app.list(json)),
        Commands::Remove { id } => App::open().and_then(|mut app| app.remove(&id)),
        Commands::Update { targets } => App::open().and_then(|mut app| app.update(&targets)),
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

/// One change to the profile, ready for review.
struct Item<'a> {
    repo: &'a Repo,
    change: Change,
    subdir: String,
    reference: Option<String>,
    /// Suggested shortcuts that are free. Added only if the user says yes to them too.
    keys: Vec<Key>,
}

struct Change {
    action: Action,
    commit: String,
    found: Mod,
}

enum Action {
    Install,
    /// The folder already holds this commit's files.
    TakeOver,
    /// Replaces this version.
    Update(Installed),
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

fn ask(question: &str) -> Result<String> {
    print!("\n{question} ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(answer.trim().to_owned())
}

fn confirm(question: &str) -> Result<bool> {
    let answer = ask(&format!("{question} [y/N]"))?;
    Ok(matches!(answer.to_lowercase().as_str(), "y" | "yes"))
}

/// Asks which mods of a collection to install.
fn choose(mods: &[Mod]) -> Result<Vec<String>> {
    println!("Found several mods:\n");
    for (i, found) in mods.iter().enumerate() {
        println!("  {:>3}  {}  ({})", i + 1, found.id, found.path);
    }
    let answer = ask("Which ones? Numbers or names, separated by spaces:")?;
    let words = answer.split([' ', ',']).filter(|w| !w.is_empty());
    let number = |word: &str| mods.get(word.parse::<usize>().ok()?.checked_sub(1)?);
    let ids: Vec<_> = words.map(|w| number(w).map_or(w, |found| &found.id).to_owned()).collect();
    ensure!(!ids.is_empty(), "nothing chosen; pick here or with --mod ID");
    Ok(ids)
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

/// The user's own files in a mod folder. Fails if an update would lose an edit or one of those files.
fn personal(local: &BTreeMap<String, String>, installed: &Installed, new: &Mod) -> Result<Vec<String>> {
    let now = diff(local, &installed.files);
    ensure!(now.matches(), "{} is installed, but has local edits: {}", new.id, now.edits());
    let replaced = |file: &String| new.files.iter().any(|f| f.path == *file && f.blob == local[file]);
    let mine: Vec<_> = now.extra.into_iter().filter(|file| !replaced(file)).collect();
    let blocks = |file: &&String| new.files.iter().any(|f| is_under(file, &f.path) || is_under(&f.path, file));
    let blocking: Vec<_> = mine.iter().filter(blocks).cloned().collect();
    ensure!(blocking.is_empty(), "{}: the new version needs the place of your own {}", new.id, blocking.join(", "));
    Ok(mine)
}

fn copy_personal(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to.parent().context("no parent folder")?)?;
    if from.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    } else {
        ensure!(from.is_file(), "{} is not a regular file", from.display());
        fs::copy(from, to)?;
    }
    Ok(())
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
        let chosen = if ids.is_empty() && mods.len() > 1 { choose(&mods)? } else { ids.to_vec() };
        let mut items = vec![];
        for found in select(mods, &skipped, &chosen)? {
            let id = found.id.clone();
            let Some(change) = self.plan(&repo, &at.commit, found, true)? else {
                let installed = self.records.installed()[&id].clone();
                println!("{id} is already installed at {}.", short(&installed.commit));
                self.records.add(&id, installed, &at.subdir, at.reference.as_deref())?;
                continue;
            };
            if let Action::Update(old) = &change.action {
                bail!("{id} is installed at {}; run `herdr-curator update {id}`", short(&old.commit));
            }
            let (subdir, reference) = (at.subdir.clone(), at.reference.clone());
            items.push(Item { repo: &repo, change, subdir, reference, keys: vec![] });
        }
        let failed = self.review_and_apply(items)?;
        ensure!(failed == 0, "{failed} not installed");
        Ok(())
    }

    /// What it takes to have `found` here, or None if it already is. Refuses anything that is not
    /// Curator's to change.
    fn plan(&self, repo: &Repo, commit: &str, found: Mod, search_history: bool) -> Result<Option<Change>> {
        let change = |action, commit: &str, found| Ok(Some(Change { action, commit: commit.to_owned(), found }));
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
                return change(Action::Install, commit, found);
            }
            ensure!(!dir.is_symlink(), "{} is a link; Curator leaves it alone", dir.display());
            let local = scan(&dir)?;
            let edits = diff(&local, &installed.files);
            ensure!(edits.matches(), "{id} is installed, but has local edits: {}", edits.edits());
            // A mod that was taken over can lack files, so compare with its whole commit too.
            let same = installed.commit == commit
                || installed.files == found.blobs()
                || (repo.require(&installed.commit).is_ok()
                    && repo.files(&installed.commit, &installed.path)?.blobs() == found.blobs());
            if same {
                return Ok(None);
            }
            personal(&local, installed, &found)?;
            return change(Action::Update(installed.clone()), commit, found);
        }
        if !exists {
            return change(Action::Install, commit, found);
        }
        ensure!(!self.profile.herdr_pkg_tracks(id), "herdr-pkg already manages {id}");
        ensure!(!dir.is_symlink(), "{} is a link; Curator leaves it alone", dir.display());
        let local = scan(&dir)?;
        let differences = diff(&local, &found.blobs());
        if search_history {
            if let Some((commit, old)) = repo.closest_in_history(commit, &found.path, |old| absent(&local, old))? {
                return change(Action::TakeOver, &commit, present(old, &local));
            }
        } else if absent(&local, &found).is_some() {
            return change(Action::TakeOver, commit, present(found, &local));
        }
        bail!("mods/{id} already exists and differs from {source}: {}", differences.edits())
    }

    /// Finds the free shortcuts among the package's suggestions, and describes every suggestion.
    fn suggest(&self, item: &mut Item, bound: &mut Result<serde_json::Value>) -> Result<Vec<String>> {
        let Change { action, commit, found } = &item.change;
        let known = match action {
            Action::Install => vec![],
            Action::TakeOver => return Ok(vec![]),
            // Offered before, so the user has decided.
            Action::Update(old) => item.repo.suggested_keys(&old.commit, found.package()).unwrap_or_default(),
        };
        let mut lines = vec![];
        for key in item.repo.suggested_keys(commit, found.package())? {
            if known.contains(&key) {
                continue;
            }
            let bound = match bound {
                Ok(bound) => bound,
                Err(error) => {
                    lines.push(format!("{key}, not added: {error:#}"));
                    continue;
                }
            };
            if let Some(why) = keys::refusal(bound, &found.id, &key) {
                lines.push(format!("{key}, not added: {why}"));
                continue;
            }
            lines.push(format!("{key}, free"));
            // Two mods in one review cannot both get it.
            bound[&key.section][&key.key] = key.action.clone();
            item.keys.push(key);
        }
        Ok(lines)
    }

    /// Shows one plan, asks once, then applies each mod on its own. Returns how many failed.
    fn review_and_apply(&mut self, mut items: Vec<Item>) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let stage = self.cache.join("stage");
        let _ = fs::remove_dir_all(&stage);
        let mut bound = self.profile.keys();
        for item in &mut items {
            let dir = stage.join(&item.change.found.id);
            item.repo.extract(&item.change.found, &dir)?;
            let suggestions = self.suggest(item, &mut bound)?;
            self.show(item, &dir, &suggestions)?;
        }
        println!("\nMods run with your user permissions.");
        let question = if items.iter().all(|i| matches!(i.change.action, Action::TakeOver)) {
            "Manage with Curator?"
        } else if items.iter().all(|i| matches!(i.change.action, Action::Update(_))) {
            "Approve, check and update?"
        } else {
            "Approve, check and install?"
        };
        if !confirm(question)? {
            fs::remove_dir_all(&stage)?;
            println!("Cancelled. Nothing changed.");
            return Ok(0);
        }
        let free: Vec<_> = items.iter().flat_map(|i| &i.keys).map(|k| format!("\n  {k}")).collect();
        if !free.is_empty() {
            println!("\nFree shortcuts:{}", free.concat());
            println!("Once keys.json is edited, Herdr no longer adds its own new shortcuts to it.");
            if !confirm("Add them to keys.json?")? {
                items.iter_mut().for_each(|i| i.keys.clear());
            }
        }
        let mut failed = 0;
        for item in &items {
            let Change { action, commit, found } = &item.change;
            let id = &found.id;
            match self.apply(item, &stage.join(id)) {
                Ok(()) => match action {
                    Action::TakeOver => println!("{id}: now managed at {}.", short(commit)),
                    Action::Update(old) => println!("{id}: updated {} → {}.", short(&old.commit), short(commit)),
                    Action::Install => println!("{id}: installed. {}", how_to_open(found, &found.validate(item.repo)?)),
                },
                Err(error) => {
                    failed += 1;
                    eprintln!("{id}: {error:#}");
                }
            }
        }
        fs::remove_dir_all(&stage)?;
        Ok(failed)
    }

    fn show(&self, item: &Item, stage: &Path, suggestions: &[String]) -> Result<()> {
        let repo = item.repo;
        let Change { action, commit, found } = &item.change;
        let title = match action {
            Action::Install => "Install",
            Action::TakeOver => "Take over",
            Action::Update(_) => "Update",
        };
        println!("\n{title} {}\n", found.id);
        println!("  Source       {} · {}", repo.source.name, found.path);
        println!("  {:11}  {commit}", if repo.source.is_folder() { "Snapshot" } else { "Commit" });
        println!("  Destination  {}", self.profile.mod_dir(&found.id).display());
        if let Action::TakeOver = action {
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
        let entry_points = |has: &dyn Fn(&str) -> bool| ["main.js", "link.js"].map(has);
        let docks = match action {
            Action::Update(old) => {
                entry_points(&|f| found.has(f)) != entry_points(&|f| old.files.contains_key(f))
            }
            _ => true,
        };
        if docks {
            println!("  Layout       {}", self.profile.placement(found, &found.validate(repo)?));
        }
        for suggestion in suggestions {
            println!("  Shortcut     {suggestion}");
        }
        if let Some(page) = repo.source.page(commit, found.package()) {
            println!("  Instructions {page}");
        }
        println!("  Inspect      {}", stage.display());
        if let Action::Update(old) = action {
            println!("  Replaces     {}", old.commit);
            println!("  Compare      {}", repo.diff_command(&old.commit, commit, &found.path));
            let changes = diff(&found.blobs(), &old.files);
            for (mark, files) in [("changed", changes.changed), ("added", changes.extra), ("deleted", changes.missing)] {
                for file in files {
                    println!("  {mark:11}  {file}");
                }
            }
            return Ok(());
        }
        println!("  Files        {}", found.files.len());
        for file in &found.files {
            println!("               {}", file.path);
        }
        Ok(())
    }

    fn apply(&mut self, item: &Item, stage: &Path) -> Result<()> {
        let Change { action, commit, found } = &item.change;
        let id = &found.id;
        let dir = self.profile.mod_dir(id);
        let mut installed = Installed {
            source: item.repo.source.name.clone(),
            path: found.path.clone(),
            commit: commit.clone(),
            files: found.blobs(),
            keys: self.records.installed().get(id).map(|m| m.keys.clone()).unwrap_or_default(),
        };
        if let Action::TakeOver = action {
            ensure!(diff(&scan(&dir)?, &installed.files).matches(), "the files changed meanwhile; try again");
            return self.records.add(id, installed, &item.subdir, item.reference.as_deref());
        }
        self.profile.check(stage)?;
        // The check ran the mod's code, so install a fresh copy of what was reviewed.
        let ready = self.profile.scratch().join(format!("install-{id}"));
        let aside = self.profile.scratch().join(format!("replaced-{id}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ready);
        let mut published = false;
        let mut bound: Option<Edit> = None;
        let result = (|| {
            item.repo.extract(found, &ready)?;
            if let Action::Update(old) = action {
                for file in personal(&scan(&dir)?, old, found)? {
                    copy_personal(&dir.join(&file), &ready.join(&file)).with_context(|| format!("cannot keep {file}"))?;
                }
                fs::rename(&dir, &aside).with_context(|| format!("cannot write {}", dir.display()))?;
            } else {
                ensure!(dir.symlink_metadata().is_err(), "{} appeared meanwhile", dir.display());
            }
            fs::rename(&ready, &dir).with_context(|| format!("cannot write {}", dir.display()))?;
            published = true;
            if !item.keys.is_empty() {
                let (edit, added) = self.profile.bind(id, &item.keys)?;
                edit.apply()?;
                bound = Some(edit);
                installed.keys.extend(added);
            }
            self.records.add(id, installed, &item.subdir, item.reference.as_deref())
        })();
        if let Err(error) = result {
            let undo = || -> Result<()> {
                if let Some(edit) = &bound {
                    edit.undo()?;
                }
                if published {
                    fs::rename(&dir, &ready)?;
                }
                if aside.exists() {
                    fs::rename(&aside, &dir)?;
                }
                if ready.exists() {
                    fs::remove_dir_all(&ready)?;
                }
                Ok(())
            };
            return Err(match undo() {
                Ok(()) => error.context("nothing was changed"),
                Err(e) => error.context(format!(
                    "could not put everything back ({e:#}); check {} and {}",
                    dir.display(),
                    self.profile.scratch().display()
                )),
            });
        }
        if aside.exists() {
            fs::remove_dir_all(&aside).with_context(|| format!("updated, but cannot delete {}", aside.display()))?;
        }
        Ok(())
    }

    fn update(&mut self, targets: &[String]) -> Result<()> {
        let mut chosen = BTreeMap::new();
        for target in targets {
            let source = Source::parse(target).map(|(source, _)| source.name).unwrap_or_default();
            let matching = self.records.installed().iter().filter(|(id, m)| *id == target || m.source == source);
            let matching: Vec<_> = matching.map(|(id, m)| (id.clone(), m.clone())).collect();
            ensure!(!matching.is_empty(), "Curator does not manage {target}");
            chosen.extend(matching);
        }
        if targets.is_empty() {
            chosen = self.records.installed().clone();
        }
        let mut problems = 0;
        let mut repos: BTreeMap<String, Repo> = BTreeMap::new();
        let mut newest = BTreeMap::new();
        let mut changes = vec![];
        for (id, installed) in &chosen {
            match self.newer(id, installed, &mut repos, &mut newest) {
                Ok(Some((change, reference))) => changes.push((&installed.source, change, reference)),
                Ok(None) => println!("{id} is up to date."),
                Err(error) => {
                    problems += 1;
                    eprintln!("{id}: {error:#}");
                }
            }
        }
        let items = changes.into_iter().map(|(source, change, reference)| {
            // The entry in plugins.toml exists already, so its subdirectory is not needed.
            Item { repo: &repos[source], change, subdir: String::new(), reference, keys: vec![] }
        });
        problems += self.review_and_apply(items.collect())?;
        ensure!(problems == 0, "{problems} not updated");
        Ok(())
    }

    /// The newest version of an installed mod, if it differs. Asks each source only once.
    fn newer(
        &self,
        id: &str,
        installed: &Installed,
        repos: &mut BTreeMap<String, Repo>,
        newest: &mut BTreeMap<(String, Option<String>), String>,
    ) -> Result<Option<(Change, Option<String>)>> {
        let Installed { source, path, .. } = installed;
        let entry = self.records.entry(id, source, path).context("not in plugins.toml; run `herdr-curator sync`")?;
        if !repos.contains_key(source) {
            repos.insert(source.clone(), Repo::open(&entry.origin()?, &self.cache)?);
        }
        let repo = &repos[source];
        let version = (source.clone(), entry.reference.clone());
        if !newest.contains_key(&version) {
            newest.insert(version.clone(), repo.latest(entry.reference.as_deref())?.commit);
        }
        let commit = &newest[&version];
        let (mods, _) = repo.discover(commit, path)?;
        let found = mods.into_iter().find(|m| m.path == *path);
        let found = found.with_context(|| format!("{source} no longer has {path}; remove it, or add its new place"))?;
        Ok(self.plan(repo, commit, found, false)?.map(|change| (change, entry.reference.clone())))
    }

    fn sync(&mut self) -> Result<()> {
        let mut problems = 0;
        // Removals first, so a mod can move to another source.
        let undeclared = self.records.installed().iter();
        let undeclared = undeclared.filter(|(id, m)| self.records.entry(id, &m.source, &m.path).is_none());
        for id in undeclared.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            println!("{id} is installed but no longer in plugins.toml.");
            if let Err(error) = self.remove(&id) {
                problems += 1;
                eprintln!("{error:#}");
            }
        }
        let mut repos: BTreeMap<String, Repo> = BTreeMap::new();
        let mut wanted = vec![];
        let mut declared = BTreeSet::new();
        for entry in self.records.entries().to_vec() {
            let source = entry.origin()?;
            match self.resolve(&entry, &source, &mut repos) {
                Ok(found) => {
                    for (commit, found) in found {
                        if declared.insert(found.id.clone()) {
                            wanted.push((source.name.clone(), commit, found, entry.clone()));
                        } else {
                            problems += 1;
                            eprintln!("{} is declared twice in plugins.toml", found.id);
                        }
                    }
                }
                Err(error) => {
                    problems += 1;
                    eprintln!("{}: {error:#}", source.name);
                }
            }
        }
        let mut items = vec![];
        for (source, commit, found, entry) in wanted {
            let repo = &repos[&source];
            let id = found.id.clone();
            match self.plan(repo, &commit, found, false) {
                Ok(None) => {
                    // Rewrites a lost lock entry and follows a commit that did not touch this mod.
                    let mut installed = self.records.installed()[&id].clone();
                    installed.commit = commit;
                    self.records.add(&id, installed, "", None)?;
                }
                Ok(Some(change)) => {
                    let subdir = clean_subdir(&entry.subdir)?;
                    items.push(Item { repo, change, subdir, reference: entry.reference, keys: vec![] });
                }
                Err(error) => {
                    problems += 1;
                    eprintln!("{error:#}");
                }
            }
        }
        if items.is_empty() && problems == 0 {
            println!("Every mod in plugins.toml is installed.");
        }
        problems += self.review_and_apply(items)?;
        ensure!(problems == 0, "{problems} not in sync");
        Ok(())
    }

    /// The mods an entry asks for, at their locked commits or, for new ones and folders, the newest.
    fn resolve(&self, entry: &Entry, source: &Source, repos: &mut BTreeMap<String, Repo>) -> Result<Vec<(String, Mod)>> {
        let subdir = clean_subdir(&entry.subdir)?;
        let name = &source.name;
        let locked: Vec<_> = self
            .records
            .locked()
            .iter()
            .filter(|l| l.source == *name && is_under(&l.path, &subdir))
            .filter(|l| entry.mods.as_ref().is_none_or(|ids| ids.contains(&l.id)))
            .cloned()
            .collect();
        if !repos.contains_key(name) {
            repos.insert(name.clone(), Repo::open(source, &self.cache)?);
        }
        let repo = &repos[name];
        let mut found = vec![];
        for lock in &locked {
            repo.require(&lock.commit)?;
            let (mods, _) = repo.discover(&lock.commit, &lock.path)?;
            let locked = mods.into_iter().find(|m| m.path == lock.path && m.id == lock.id);
            let locked = locked.with_context(|| format!("{} is not at {} in {}", lock.id, lock.path, short(&lock.commit)))?;
            found.push((lock.commit.clone(), locked));
        }
        let new: Vec<_> = entry.mods.iter().flatten().filter(|id| !locked.iter().any(|l| l.id == **id)).cloned().collect();
        if !new.is_empty() || (entry.mods.is_none() && locked.is_empty()) {
            let at = repo.latest(entry.reference.as_deref())?;
            let (mods, skipped) = repo.discover(&at.commit, &subdir)?;
            found.extend(select(mods, &skipped, &new)?.into_iter().map(|m| (at.commit.clone(), m)));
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
        let bound = if installed.keys.is_empty() { self.profile.keys().unwrap_or_default() } else { self.profile.keys()? };
        let bound = keys::parse(&bound);
        let (ours, theirs): (Vec<_>, Vec<_>) = bound
            .into_iter()
            .filter(|k| installed.keys.contains(k) || keys::runs(&k.action, id))
            .partition(|k| installed.keys.contains(k));
        for key in &ours {
            println!("  Shortcut {key} goes too");
        }
        for key in theirs {
            println!("  Keeps    shortcut {key}, which will do nothing");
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

        // Shortcuts and layouts first: Herdr reports an error for a block whose mod is gone.
        let mut edits = vec![];
        if !ours.is_empty() {
            edits.push(self.profile.unbind(&ours)?);
        }
        edits.extend(layouts.into_iter().filter(|l| l.removed > 0).map(|l| l.edit));
        let mut edited = vec![];
        let aside = self.profile.scratch().join(format!("removed-{id}-{}", std::process::id()));
        let result = (|| {
            for edit in &edits {
                edit.apply()?;
                edited.push(edit);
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
            for edit in edited {
                edit.undo()?;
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
