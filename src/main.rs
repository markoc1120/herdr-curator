mod keys;
mod profile;
mod records;
mod source;
mod ui;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use keys::Key;
use profile::{Edit, Profile, diff, scan};
use records::{Entry, Installed, Records};
use serde_json::{Value, json};
use source::{BUILTIN, Mod, Repo, Source, clean_subdir, is_snapshot, is_under, valid_name};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use ui::{Choice, Details, Review, Ui, Unanswered};

/// A plugin manager for Herdr App
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Print one JSON object and never prompt. A command that needs an answer changes nothing and
    /// returns a review; run it again with --approve and the review's digest
    #[arg(long, global = true)]
    json: bool,
    /// With --json: approve the review with this digest (repeatable)
    #[arg(long, global = true, value_name = "DIGEST")]
    approve: Vec<String>,
    /// With --json: say no to the review with this digest and go on (repeatable)
    #[arg(long, global = true, value_name = "DIGEST")]
    decline: Vec<String>,
    /// With --json: also add the review's free shortcuts
    #[arg(long, global = true)]
    keys: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Install Curator's panel in Herdr, and list the mods you have
    Init,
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
    List,
    /// Remove a mod Curator installed
    Remove { id: String },
    /// Review and install newer versions, or copy local folders again
    Update {
        /// Mods or sources to update; everything if you name none
        targets: Vec<String>,
        /// Only show which mods have a newer version
        #[arg(long)]
        check: bool,
    },
    /// Make this profile match plugins.toml and plugins.lock
    Sync,
}

fn main() {
    let cli = Cli::parse();
    let mut ui = Ui::new(cli.json, cli.keys, cli.approve, cli.decline);
    let result = App::open().and_then(|mut app| match cli.command {
        Commands::Init => app.add(&mut ui, BUILTIN, None, &[]).and_then(|()| app.list(&mut ui)),
        Commands::Add { source, subdir, mods } => app.add(&mut ui, &source, subdir, &mods),
        Commands::List => app.list(&mut ui),
        Commands::Remove { id } => app.remove(&mut ui, &id),
        Commands::Update { targets, check } => app.update(&mut ui, &targets, check),
        Commands::Sync => app.sync(&mut ui),
    });
    std::process::exit(ui.finish(result));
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

/// Adds the files an entry downloads to its mod.
fn attach(repo: &Repo, entry: &Entry, commit: &str, locked: &BTreeMap<String, String>, mut found: Mod) -> Result<Mod> {
    for (file, url) in &entry.download {
        let url = repo.fill(url, entry.reference.as_deref(), commit)?;
        repo.download(&mut found, file, &url, locked.get(file))?;
    }
    Ok(found)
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

    fn add(&mut self, ui: &mut Ui, input: &str, subdir: Option<String>, ids: &[String]) -> Result<()> {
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
        let chosen = if ids.is_empty() && mods.len() > 1 {
            ui.choose(mods.iter().map(|m| Choice { id: m.id.clone(), path: m.path.clone() }).collect())?
        } else {
            ids.to_vec()
        };
        let mut items = vec![];
        for found in select(mods, &skipped, &chosen)? {
            let id = found.id.clone();
            let Some(change) = self.plan(&repo, &at.commit, found, true)? else {
                let installed = self.records.installed()[&id].clone();
                ui.say(format!("{id} is already installed at {}.", short(&installed.commit)));
                self.records.add(&id, installed, &at.subdir, at.reference.as_deref())?;
                continue;
            };
            if let Action::Update(old) = &change.action {
                bail!("{id} is installed at {}; run `herdr-curator update {id}`", short(&old.commit));
            }
            let (subdir, reference) = (at.subdir.clone(), at.reference.clone());
            items.push(Item { repo: &repo, change, subdir, reference, keys: vec![] });
        }
        let failed = self.review_and_apply(ui, items)?;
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
                    && repo.files(&installed.commit, &installed.path)?.blobs() == found.tracked());
            if same && installed.download == found.checksums() {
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
    fn suggest(&self, item: &mut Item, bound: &mut Result<Value>) -> Result<Vec<String>> {
        let Change { action, commit, found } = &item.change;
        let known = match action {
            Action::Install => vec![],
            Action::TakeOver => return Ok(vec![]),
            // Offered before, so the user has decided.
            Action::Update(old) => item.repo.suggested_keys(&old.commit, found.package()).unwrap_or_default(),
        };
        let mut lines = vec![];
        for key in item.repo.suggested_keys(commit, found.package())? {
            // The package's other mods can have shortcuts of their own.
            if known.contains(&key) || !keys::belongs(&found.id, &key) {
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
    fn review_and_apply(&mut self, ui: &mut Ui, mut items: Vec<Item>) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let stage = self.cache.join("stage");
        let _ = fs::remove_dir_all(&stage);
        let mut bound = self.profile.keys();
        let mut mods = vec![];
        for item in &mut items {
            let dir = stage.join(&item.change.found.id);
            item.repo.extract(&item.change.found, &dir)?;
            let suggestions = self.suggest(item, &mut bound)?;
            mods.push(self.details(item, &dir, suggestions)?);
        }
        let question = if items.iter().all(|i| matches!(i.change.action, Action::TakeOver)) {
            "Manage with Curator?"
        } else if items.iter().all(|i| matches!(i.change.action, Action::Update(_))) {
            "Approve, check and update?"
        } else {
            "Approve, check and install?"
        };
        let shortcuts: Vec<_> = items.iter().flat_map(|i| &i.keys).map(Key::to_string).collect();
        // An unanswered review keeps its staged files, so the panel can show them.
        if !ui.approve(Review { question, mods, shortcuts: shortcuts.clone() })? {
            fs::remove_dir_all(&stage)?;
            return Ok(0);
        }
        if !ui.approve_shortcuts(&shortcuts)? {
            items.iter_mut().for_each(|i| i.keys.clear());
        }
        let mut failed = 0;
        for item in &items {
            let Change { action, commit, found } = &item.change;
            let id = &found.id;
            match self.apply(item, &stage.join(id)) {
                Ok(()) => match action {
                    Action::TakeOver => ui.say(format!("{id}: now managed at {}.", short(commit))),
                    Action::Update(old) if old.commit == *commit => ui.say(format!("{id}: updated.")),
                    Action::Update(old) => {
                        ui.say(format!("{id}: updated {} → {}.", short(&old.commit), short(commit)));
                    }
                    Action::Install => {
                        // Only the author knows whether the mod also needs a program or a service.
                        let page = item.repo.source.page(commit, found.package());
                        let page = page.map(|page| format!(" It may need more than its files, see {page}"));
                        ui.say(format!("{id}: installed.{}", page.unwrap_or_default()));
                        // The panel opens mods itself.
                        if !ui.json {
                            ui.say(how_to_open(id, found.has("main.js"), &found.validate(item.repo)?));
                        }
                    }
                },
                Err(error) => {
                    failed += 1;
                    ui.fail(format!("{id}: {error:#}"));
                }
            }
        }
        fs::remove_dir_all(&stage)?;
        Ok(failed)
    }

    /// What the user needs to know about a change before saying yes.
    fn details(&self, item: &Item, stage: &Path, suggestions: Vec<String>) -> Result<Details> {
        let repo = item.repo;
        let Change { action, commit, found } = &item.change;
        let id = found.id.clone();
        let version = if is_snapshot(&repo.source.name) { "Snapshot" } else { "Commit" };
        let mut facts = vec![
            ("Source", format!("{} · {}", repo.source.name, found.path)),
            (version, commit.clone()),
            ("Destination", self.profile.mod_dir(&found.id).display().to_string()),
        ];
        if let Action::TakeOver = action {
            facts.push(("Files", format!("{} already match; none will be rewritten", found.files.len())));
            let upstream = repo.files(commit, &found.path)?.files;
            let absent: Vec<_> = upstream.into_iter().map(|f| f.path).filter(|f| !found.has(f)).collect();
            if !absent.is_empty() {
                facts.push(("Not here", format!("{} (stays that way)", absent.join(", ").escape_debug())));
            }
            let extra = diff(&scan(&self.profile.mod_dir(&found.id))?, &found.blobs()).extra;
            if !extra.is_empty() {
                facts.push(("Yours", extra.join(", ").escape_debug().to_string()));
            }
            return Ok(Details { title: format!("Take over {id}"), id, facts, ..Details::default() });
        }
        let entry_points = |has: &dyn Fn(&str) -> bool| ["main.js", "link.js"].map(has);
        let docks = match action {
            Action::Update(old) => {
                entry_points(&|f| found.has(f)) != entry_points(&|f| old.files.contains_key(f))
            }
            _ => true,
        };
        if docks {
            facts.push(("Layout", self.profile.placement(found, &found.validate(repo)?)));
        }
        facts.extend(suggestions.into_iter().map(|suggestion| ("Shortcut", suggestion)));
        for download in &found.downloads {
            facts.push(("Downloads", format!("{} from {}", download.file, download.url)));
            facts.push(("SHA-256", download.sha256.clone()));
        }
        if let Some(page) = repo.source.page(commit, found.package()) {
            facts.push(("Instructions", page));
        }
        let inspect = Some(stage.display().to_string());
        if let Action::Update(old) = action {
            facts.push(("Replaces", old.commit.clone()));
            let changes = diff(&found.blobs(), &old.files);
            let marked = [("changed", changes.changed), ("added", changes.extra), ("deleted", changes.missing)];
            let files = marked.into_iter().flat_map(|(mark, files)| files.into_iter().map(move |f| (mark, f)));
            // The old files are in the cache unless it was cleared or upstream dropped them.
            let compare = repo.require(&old.commit).is_ok();
            if compare {
                let messages = repo.messages(&old.commit, commit, &found.path)?;
                facts.extend(messages.into_iter().map(|message| ("News", message)));
            }
            return Ok(Details {
                title: format!("Update {id}"),
                id,
                facts,
                files: files.collect(),
                inspect,
                compare: compare.then(|| repo.diff_command(&old.commit, commit, &found.path)),
            });
        }
        facts.push(("Files", found.files.len().to_string()));
        let files = found.files.iter().map(|f| ("", f.path.clone())).collect();
        Ok(Details { title: format!("Install {id}"), id, facts, files, inspect, compare: None })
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
            install: None,
            download: found.checksums(),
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

    fn update(&mut self, ui: &mut Ui, targets: &[String], check: bool) -> Result<()> {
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
        if check {
            return self.check(ui, &chosen);
        }
        let (theirs, chosen): (BTreeMap<_, _>, BTreeMap<_, _>) = chosen.into_iter().partition(|(_, m)| m.install.is_some());
        let (_, mut problems) = self.run_installers(ui, |id| theirs.contains_key(id), true)?;
        let mut repos: BTreeMap<String, Repo> = BTreeMap::new();
        let mut newest = BTreeMap::new();
        let mut changes = vec![];
        for (id, installed) in &chosen {
            match self.newer(id, installed, &mut repos, &mut newest) {
                Ok(Some((change, reference))) => changes.push((&installed.source, change, reference)),
                Ok(None) => ui.say(format!("{id} is up to date.")),
                Err(error) => {
                    problems += 1;
                    ui.fail(format!("{id}: {error:#}"));
                }
            }
        }
        let items = changes.into_iter().map(|(source, change, reference)| {
            // The entry in plugins.toml exists already, so its subdirectory is not needed.
            Item { repo: &repos[source], change, subdir: String::new(), reference, keys: vec![] }
        });
        problems += self.review_and_apply(ui, items.collect())?;
        ensure!(problems == 0, "{problems} not updated");
        Ok(())
    }

    /// Shows which mods have a newer version, and changes nothing.
    fn check(&self, ui: &mut Ui, chosen: &BTreeMap<String, Installed>) -> Result<()> {
        let (mut repos, mut newest, mut failed) = (BTreeMap::new(), BTreeMap::new(), 0);
        for (id, installed) in chosen {
            let found = if installed.install.is_some() {
                self.newest(id, installed, &mut repos, &mut newest).and_then(|(commit, entry)| {
                    let command = entry.install.as_deref().unwrap_or_default();
                    let command = repos[&installed.source].fill(command, entry.reference.as_deref(), &commit)?;
                    Ok((commit != installed.commit || installed.install != Some(command)).then_some(commit))
                })
            } else {
                let found = self.newer(id, installed, &mut repos, &mut newest);
                found.map(|found| found.map(|(change, _)| change.commit))
            };
            failed += usize::from(found.is_err());
            ui.checked(id, &installed.commit, found);
        }
        ensure!(failed == 0, "{failed} not checked");
        Ok(())
    }

    /// The newest commit of an installed mod's source, and its entry. Asks each source only once.
    fn newest(
        &self,
        id: &str,
        installed: &Installed,
        repos: &mut BTreeMap<String, Repo>,
        newest: &mut BTreeMap<(String, Option<String>), String>,
    ) -> Result<(String, &Entry)> {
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
        Ok((newest[&version].clone(), entry))
    }

    /// The newest version of an installed mod, if it differs.
    fn newer(
        &self,
        id: &str,
        installed: &Installed,
        repos: &mut BTreeMap<String, Repo>,
        newest: &mut BTreeMap<(String, Option<String>), String>,
    ) -> Result<Option<(Change, Option<String>)>> {
        let (commit, entry) = self.newest(id, installed, repos, newest)?;
        let Installed { source, path, .. } = installed;
        let repo = &repos[source];
        let (mods, _) = repo.discover(&commit, path)?;
        let found = mods.into_iter().find(|m| m.path == *path);
        let found = found.with_context(|| format!("{source} no longer has {path}; remove it, or add its new place"))?;
        let found = attach(repo, entry, &commit, &BTreeMap::new(), found)?;
        Ok(self.plan(repo, &commit, found, false)?.map(|change| (change, entry.reference.clone())))
    }

    fn sync(&mut self, ui: &mut Ui) -> Result<()> {
        let mut problems = 0;
        // Removals first, so a mod can move to another source.
        let undeclared = self.records.installed().iter();
        let undeclared = undeclared.filter(|(id, m)| self.records.entry(id, &m.source, &m.path).is_none());
        for id in undeclared.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            ui.say(format!("{id} is installed but no longer in plugins.toml."));
            if let Err(error) = self.remove(ui, &id) {
                if error.is::<Unanswered>() {
                    return Err(error);
                }
                problems += 1;
                ui.fail(format!("{error:#}"));
            }
        }
        let (ran, failed) = self.run_installers(ui, |_| true, false)?;
        problems += failed;
        let mut repos: BTreeMap<String, Repo> = BTreeMap::new();
        let mut wanted = vec![];
        let mut declared = BTreeSet::new();
        for entry in self.records.entries().iter().filter(|e| e.install.is_none()).cloned().collect::<Vec<_>>() {
            let source = entry.origin()?;
            match self.resolve(&entry, &source, &mut repos) {
                Ok(found) => {
                    for (commit, found) in found {
                        if declared.insert(found.id.clone()) {
                            wanted.push((source.name.clone(), commit, found, entry.clone()));
                        } else {
                            problems += 1;
                            ui.fail(format!("{} is declared twice in plugins.toml", found.id));
                        }
                    }
                }
                Err(error) => {
                    problems += 1;
                    ui.fail(format!("{}: {error:#}", source.name));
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
                    ui.fail(format!("{error:#}"));
                }
            }
        }
        if items.is_empty() && problems == 0 && ran == 0 {
            ui.say("Every mod in plugins.toml is installed.".to_owned());
        }
        problems += self.review_and_apply(ui, items)?;
        ensure!(problems == 0, "{problems} not in sync");
        // A script that runs sync must not go on as if the mods were there.
        ensure!(!ui.declined, "not in sync, because you said no");
        Ok(())
    }

    /// Runs the installers in plugins.toml that this profile needs, or with `newest` the ones with a
    /// newer version, each after its own review. Returns how many it reviewed and how many failed.
    fn run_installers(&mut self, ui: &mut Ui, chosen: impl Fn(&str) -> bool, newest: bool) -> Result<(usize, usize)> {
        let (mut reviewed, mut failed) = (0, 0);
        for entry in self.records.entries().to_vec() {
            let (Some(command), Some(ids)) = (&entry.install, &entry.mods) else { continue };
            if !ids.iter().any(|id| chosen(id)) {
                continue;
            }
            match self.run_installer(ui, &entry, command, ids, newest) {
                Ok(true) => reviewed += 1,
                Ok(false) if newest => ui.say(format!("{} is up to date.", ids.join(", "))),
                Ok(false) => {}
                Err(error) if error.is::<Unanswered>() => return Err(error),
                Err(error) => {
                    failed += 1;
                    ui.fail(format!("{}: {error:#}", ids.join(", ")));
                }
            }
        }
        Ok((reviewed, failed))
    }

    /// Runs one installer if its mods are missing, or came from another commit or command. Curator
    /// records only that it ran: what an installer changes is not Curator's to undo.
    fn run_installer(&mut self, ui: &mut Ui, entry: &Entry, command: &str, ids: &[String], newest: bool) -> Result<bool> {
        let source = entry.origin()?;
        for id in ids {
            ensure!(valid_name(id), "{id:?} is not a mod name");
            ensure!(!self.profile.is_shipped(id), "{id} is one of Herdr's own mods");
            if let Some(other) = self.records.other_source(id, &source.name) {
                bail!("{id} already comes from {other}; remove that one first");
            }
            let own = self.records.installed().get(id).is_some_and(|m| m.install.is_none());
            ensure!(!own, "Curator installed {id} itself; remove it before you use an installer");
        }
        let repo = Repo::open(&source, &self.cache)?;
        let lock = self.records.locked().iter().find(|l| ids.contains(&l.id) && l.path.is_empty());
        let commit = match lock {
            Some(lock) if !newest => {
                repo.require(&lock.commit)?;
                lock.commit.clone()
            }
            _ => repo.latest(entry.reference.as_deref())?.commit,
        };
        let command = &repo.fill(command, entry.reference.as_deref(), &commit)?;
        let home = self.profile.home.clone();
        let present = |id: &String| ["main.js", "link.js"].iter().any(|f| home.join("mods").join(id).join(f).is_file());
        let ran = |id: &String| {
            let installed = self.records.installed().get(id);
            installed.is_some_and(|m| m.commit == commit && m.install.as_ref() == Some(command))
        };
        if ids.iter().all(|id| present(id) && ran(id)) {
            return Ok(false);
        }

        let stage = self.cache.join("stage");
        let _ = fs::remove_dir_all(&stage);
        let work = stage.join(&ids[0]);
        repo.extract_all(&commit, &work)?;
        let mut facts = vec![
            ("Source", source.name.clone()),
            ("Commit", commit.clone()),
            ("Runs", command.escape_debug().to_string()),
            ("Mods", ids.join(", ")),
            ("Careful", "it can change anything you can, and Curator cannot undo it".to_owned()),
        ];
        facts.extend(source.page(&commit, "").map(|page| ("Instructions", page)));
        let tree = repo.files(&commit, "")?;
        let scripts = tree.files.iter().filter(|f| command.split_whitespace().any(|w| w.trim_start_matches("./") == f.path));
        let old = ids.iter().find_map(|id| self.records.installed().get(id));
        let old = old.filter(|old| old.commit != commit && repo.require(&old.commit).is_ok());
        let files = match old {
            Some(old) => {
                facts.push(("Replaces", old.commit.clone()));
                facts.extend(repo.messages(&old.commit, &commit, "")?.into_iter().map(|message| ("News", message)));
                let before = repo.files(&old.commit, "")?.blobs();
                scripts.filter(|f| before.get(&f.path) != Some(&f.blob)).map(|f| ("changed", f.path.clone())).collect()
            }
            None => scripts.map(|f| ("", f.path.clone())).collect(),
        };
        let details = Details {
            id: ids[0].clone(),
            title: format!("Run the installer of {}", source.name),
            facts,
            files,
            inspect: Some(work.display().to_string()),
            compare: old.map(|old| repo.diff_command(&old.commit, &commit, ".")),
        };
        // An unanswered review keeps its staged files, so the panel can show them.
        if !ui.approve(Review { question: "Approve and run it?", mods: vec![details], shortcuts: vec![] })? {
            fs::remove_dir_all(&stage)?;
            return Ok(true);
        }

        let before = self.profile.settings()?;
        let mut run = Command::new("sh");
        run.args(["-c", command]).current_dir(&work).env("HERDR_APP_HOME", &home);
        let (status, output) = if ui.json {
            let out = run.stdin(Stdio::null()).output()?;
            (out.status, String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
        } else {
            (run.status()?, String::new())
        };
        let _ = fs::remove_dir_all(&stage);
        let after = self.profile.settings()?;
        let edited: Vec<_> = after.iter().filter(|(name, text)| before.get(*name) != Some(text)).map(|(n, _)| n.as_str()).collect();
        if !edited.is_empty() {
            ui.say(format!("The installer changed {}.", edited.join(", ")));
        }
        let last: Vec<_> = output.trim().lines().rev().take(5).collect();
        let last = last.into_iter().rev().collect::<Vec<_>>().join("\n");
        ensure!(status.success(), "the installer failed ({status}) and may have changed some things. {last}");
        let absent: Vec<_> = ids.iter().filter(|id| !present(id)).cloned().collect();
        ensure!(absent.is_empty(), "the installer finished, but there is no mods/{}. {last}", absent.join(", mods/"));
        for id in ids {
            let installed = Installed {
                source: source.name.clone(),
                path: String::new(),
                commit: commit.clone(),
                files: BTreeMap::new(),
                install: Some(command.clone()),
                download: BTreeMap::new(),
                keys: vec![],
            };
            self.records.add(id, installed, "", entry.reference.as_deref())?;
        }
        ui.say(format!("{}: installed by its own installer at {}.", ids.join(", "), short(&commit)));
        Ok(true)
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
            ensure!(!lock.path.is_empty(), "{} has its own installer; put `install` back, or remove it first", lock.id);
            repo.require(&lock.commit)?;
            let (mods, _) = repo.discover(&lock.commit, &lock.path)?;
            let locked = mods.into_iter().find(|m| m.path == lock.path && m.id == lock.id);
            let locked = locked.with_context(|| format!("{} is not at {} in {}", lock.id, lock.path, short(&lock.commit)))?;
            found.push((lock.commit.clone(), attach(repo, entry, &lock.commit, &lock.download, locked)?));
        }
        let new: Vec<_> = entry.mods.iter().flatten().filter(|id| !locked.iter().any(|l| l.id == **id)).cloned().collect();
        if !new.is_empty() || (entry.mods.is_none() && locked.is_empty()) {
            let at = repo.latest(entry.reference.as_deref())?;
            let (mods, skipped) = repo.discover(&at.commit, &subdir)?;
            for new in select(mods, &skipped, &new)? {
                found.push((at.commit.clone(), attach(repo, entry, &at.commit, &BTreeMap::new(), new)?));
            }
        }
        Ok(found)
    }

    fn list(&self, ui: &mut Ui) -> Result<()> {
        let mut rows = vec![];
        let ids = self.profile.mod_ids()?.into_iter().chain(self.records.installed().keys().cloned());
        for id in ids.collect::<BTreeSet<_>>() {
            let installed = self.records.installed().get(&id);
            let dir = self.profile.mod_dir(&id);
            let (state, edits) = match installed {
                Some(_) if !dir.exists() => ("missing", String::new()),
                Some(mod_) if mod_.install.is_some() => ("installer", String::new()),
                Some(mod_) => match diff(&scan(&dir)?, &mod_.files) {
                    d if d.matches() => ("managed", String::new()),
                    d => ("edited", d.edits()),
                },
                None if self.profile.is_shipped(&id) => ("shipped", String::new()),
                None => ("unmanaged", String::new()),
            };
            rows.push((id, state, installed, edits));
        }
        if ui.json {
            let row = |(id, state, mod_, edits): &(String, &str, Option<&Installed>, String)| {
                let (view, meta) = self.profile.entry_point(id);
                json!({
                    "id": id,
                    "state": state,
                    "source": mod_.map(|m| &m.source),
                    "path": mod_.map(|m| &m.path),
                    "commit": mod_.map(|m| &m.commit),
                    "edits": edits,
                    "open": view && is_window(&meta),
                })
            };
            ui.list(rows.iter().map(row).collect());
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

    fn remove(&mut self, ui: &mut Ui, id: &str) -> Result<()> {
        let Some(installed) = self.records.installed().get(id).cloned() else {
            bail!("Curator does not manage {id}");
        };
        if installed.install.is_some() {
            return self.forget(ui, id, &installed);
        }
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
        let mut facts = vec![("Deletes", format!("{} files in {}", installed.files.len(), dir.display()))];
        for layout in &layouts {
            if layout.removed > 0 {
                facts.push(("Layout", format!("{}: takes out {} reference(s)", layout.name, layout.removed)));
            }
            if layout.left > 0 {
                facts.push(("Layout", format!("{}: {} reference(s) need editing by hand", layout.name, layout.left)));
            }
        }
        for file in &extra {
            facts.push(("Keeps", dir.join(file).display().to_string().escape_debug().to_string()));
        }
        let bound = if installed.keys.is_empty() { self.profile.keys().unwrap_or_default() } else { self.profile.keys()? };
        let bound = keys::parse(&bound);
        let (ours, theirs): (Vec<_>, Vec<_>) = bound
            .into_iter()
            .filter(|k| installed.keys.contains(k) || keys::runs(&k.action, id))
            .partition(|k| installed.keys.contains(k));
        for key in &ours {
            facts.push(("Shortcut", format!("{key} goes too")));
        }
        for key in theirs {
            facts.push(("Keeps", format!("shortcut {key}, which will do nothing")));
        }
        let data = self.profile.home.join("data").join(id);
        if data.exists() {
            facts.push(("Keeps", data.display().to_string()));
        }
        let details = Details { id: id.to_owned(), title: format!("Remove {id}"), facts, ..Details::default() };
        if !ui.approve(Review { question: "Remove?", mods: vec![details], shortcuts: vec![] })? {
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
        ui.say(format!("{id}: removed. If a pane still shows it, close that pane."));
        Ok(())
    }

    /// Stops managing what an installer made. Only that installer knows what it changed.
    fn forget(&mut self, ui: &mut Ui, id: &str, installed: &Installed) -> Result<()> {
        let entry = self.records.entry(id, &installed.source, "").and_then(|e| e.mods.clone());
        let mut ids = entry.unwrap_or_else(|| vec![id.to_owned()]);
        ids.retain(|id| self.records.installed().contains_key(id));
        let mut facts = vec![("Keeps", format!("everything the installer made, also mods/{}", ids.join(", mods/")))];
        let page = Source::parse(&installed.source)?.0.page(&installed.commit, "");
        facts.extend(page.map(|page| ("Uninstall", format!("as its author describes: {page}"))));
        let details = Details { id: id.to_owned(), title: format!("Stop managing {}", ids.join(", ")), facts, ..Details::default() };
        if ui.approve(Review { question: "Forget it?", mods: vec![details], shortcuts: vec![] })? {
            for id in &ids {
                self.records.remove(id)?;
            }
            ui.say(format!("{}: no longer managed. The files are still there.", ids.join(", ")));
        }
        Ok(())
    }
}

/// Whether a mod is a window of its own. Others are parts of a layout, or show something only when
/// another mod or a shortcut opens them.
fn is_window(meta: &Value) -> bool {
    meta["overlay"]["kind"] == "window" && meta["overlay"]["frame"] != "none"
}

fn how_to_open(id: &str, view: bool, meta: &Value) -> String {
    if !view {
        return "It handles links, so there is nothing to open.".to_owned();
    }
    if is_window(meta) {
        return format!("Open it with: herdr-app do mod.open --name {id}");
    }
    format!("If it is a panel, try: herdr-app do pane.split --direction right --mod {id}")
}
