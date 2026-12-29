//! Where a mod comes from, and what one commit of it contains.

use crate::keys::{self, Key};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Herdr writes these into every mod folder, so nobody else can own them.
pub const GENERATED: [&str; 2] = ["gpui-kit.d.ts", "jsconfig.json"];

/// The source that holds Curator's own panel, so the panel always matches this program.
pub const BUILTIN: &str = "builtin";
const PANEL: [(&str, &str); 2] = [
    ("main.js", include_str!("../mods/curator/main.js")),
    ("mod.json", include_str!("../mods/curator/mod.json")),
];

/// Whether a source is copied from this machine, so there is no commit another machine could fetch.
pub fn is_snapshot(source: &str) -> bool {
    source == BUILTIN || source.starts_with('/')
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// `owner/repo`, a `file://` URL, the absolute path of a local folder, or `builtin`.
    pub name: String,
    pub url: String,
}

impl Source {
    /// Also returns the `REF/PATH` part of a GitHub `/tree/` URL.
    pub fn parse(input: &str) -> Result<(Source, Option<String>)> {
        if input.starts_with(['/', '.', '~']) {
            let path = fs::canonicalize(expand(input)?).with_context(|| format!("cannot open {input}"))?;
            return Ok((Source::folder(path.to_str().context("the path is not UTF-8")?)?, None));
        }
        if input.starts_with("file:///") || input == BUILTIN {
            return Ok((Source { name: input.to_owned(), url: input.to_owned() }, None));
        }
        let rest = input
            .strip_prefix("https://")
            .unwrap_or(input)
            .strip_prefix("github.com/")
            .unwrap_or(input);
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let mut parts = rest.trim_end_matches('/').splitn(4, '/');
        let (owner, repo) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        ensure!(
            valid_name(owner) && valid_name(repo),
            "{input:?} is not owner/repo, a GitHub HTTPS URL or a path to a local folder"
        );
        let tree = match (parts.next(), parts.next()) {
            (None, _) => None,
            (Some("tree"), Some(tree)) => Some(tree.to_owned()),
            _ => bail!("{input:?}: use the repository URL or a /tree/REF/PATH URL"),
        };
        let name = format!("{owner}/{repo}");
        Ok((Source { url: format!("https://github.com/{name}"), name }, tree))
    }

    /// A folder on this machine, used as it is now. It does not have to exist yet.
    pub fn folder(path: &str) -> Result<Source> {
        let path: PathBuf = expand(path)?.components().collect();
        ensure!(path.is_absolute(), "{path:?}: use an absolute path or ~/");
        let name = path.to_str().context("the path is not UTF-8")?.to_owned();
        Ok(Source { url: name.clone(), name })
    }

    /// A page with the author's instructions, if there is one.
    pub fn page(&self, commit: &str, path: &str) -> Option<String> {
        self.url.starts_with("https://").then(|| format!("{}/tree/{commit}/{path}", self.url))
    }
}

fn expand(path: &str) -> Result<PathBuf> {
    Ok(match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir().context("HOME is not set")?.join(rest),
        None => PathBuf::from(path),
    })
}

/// Letters, digits, `-`, `_` and `.`, and never a hidden or option-like name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// `a/b` for `/a/b/`; refuses to leave the repository.
pub fn clean_subdir(subdir: &str) -> Result<String> {
    let parts: Vec<_> = subdir.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    ensure!(!parts.contains(&".."), "{subdir:?} leaves the repository");
    Ok(parts.join("/"))
}

pub fn is_under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[derive(Clone)]
pub struct File {
    pub path: String,
    pub blob: String,
    mode: String,
}

/// A file that is not in the repository.
#[derive(Clone)]
pub struct Download {
    pub file: String,
    pub url: String,
    pub sha256: String,
}

/// One `mods/<id>/` folder at one commit.
#[derive(Clone)]
pub struct Mod {
    pub id: String,
    pub path: String,
    pub files: Vec<File>,
    /// Which of the files were downloaded.
    pub downloads: Vec<Download>,
}

impl Mod {
    pub fn has(&self, file: &str) -> bool {
        self.files.iter().any(|f| f.path == file)
    }

    pub fn blobs(&self) -> BTreeMap<String, String> {
        self.files.iter().map(|f| (f.path.clone(), f.blob.clone())).collect()
    }

    /// The SHA-256 of each downloaded file.
    pub fn checksums(&self) -> BTreeMap<String, String> {
        let present = self.downloads.iter().filter(|d| self.has(&d.file));
        present.map(|d| (d.file.clone(), d.sha256.clone())).collect()
    }

    /// The files that are in the repository.
    pub fn tracked(&self) -> BTreeMap<String, String> {
        let mut blobs = self.blobs();
        blobs.retain(|file, _| self.downloads.iter().all(|d| d.file != *file));
        blobs
    }

    /// The folder that holds `mods/`, where a package keeps its keys.json and instructions.
    pub fn package(&self) -> &str {
        self.path.rsplitn(3, '/').nth(2).unwrap_or_default()
    }

    /// Refuses anything that could write outside the mod's folder, and returns its mod.json.
    pub fn validate(&self, repo: &Repo) -> Result<serde_json::Value> {
        for file in &self.files {
            let safe = file.path.split('/').all(|p| !matches!(p, "" | "." | ".." | ".git"))
                && !file.path.contains(|c: char| c.is_control() || c == '\\' || c == '\u{fffd}');
            ensure!(safe, "{}: unsafe file name {:?}", self.id, file.path);
            ensure!(
                file.mode.starts_with("100"),
                "{}: {} is a link or submodule, which Curator does not install",
                self.id,
                file.path
            );
        }
        let json = self.files.iter().find(|f| f.path == "mod.json").context("no mod.json")?;
        let bytes = repo.read(&[&json.blob])?.remove(0);
        let meta: serde_json::Value =
            serde_json::from_slice(&bytes).with_context(|| format!("{}: mod.json is not valid JSON", self.id))?;
        ensure!(meta.is_object(), "{}: mod.json is not an object", self.id);
        Ok(meta)
    }
}

fn git() -> Command {
    let mut git = Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_NAMESPACE"] {
        git.env_remove(name);
    }
    git.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["-c", "core.hooksPath=/dev/null"]);
    git
}

/// A Git blob id for some bytes.
pub fn hash(bytes: &[u8]) -> Result<String> {
    let mut child = git()
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    child.stdin.take().expect("piped").write_all(bytes)?;
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "git hash-object failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let out = command.stdin(Stdio::null()).output().context("cannot run git")?;
    ensure!(out.status.success(), "git: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout)
}

/// Git blob ids of files on disk, comparable with a commit's tree.
pub fn hash_files(dir: &Path, files: &[String]) -> Result<Vec<String>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    let mut child = git()
        .args(["hash-object", "--no-filters", "--stdin-paths"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = files.join("\n") + "\n";
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    ensure!(out.status.success(), "git: {}", String::from_utf8_lossy(&out.stderr).trim());
    let hashes: Vec<_> = String::from_utf8(out.stdout)?.lines().map(str::to_owned).collect();
    ensure!(hashes.len() == files.len(), "could not hash every file in {}", dir.display());
    Ok(hashes)
}

/// A bare clone in the cache, or snapshots of a local folder. Git never checks it out or runs its hooks.
pub struct Repo {
    dir: PathBuf,
    pub source: Source,
}

pub struct Resolved {
    pub commit: String,
    /// Set when the user chose something other than the default branch.
    pub reference: Option<String>,
    pub subdir: String,
}

impl Repo {
    pub fn open(source: &Source, cache: &Path) -> Result<Repo> {
        let mut source = source.clone();
        if source.name == BUILTIN {
            let folder = cache.join("builtin");
            let panel = folder.join("mods/curator");
            fs::create_dir_all(&panel).with_context(|| format!("cannot write {}", panel.display()))?;
            for (file, text) in PANEL {
                fs::write(panel.join(file), text)?;
            }
            source.url = folder.to_str().context("the cache path is not UTF-8")?.to_owned();
        }
        let mut hash = DefaultHasher::new();
        source.url.hash(&mut hash);
        let slug = source.name.rsplit('/').next().unwrap_or_default();
        let dir = cache.join("repos").join(format!("{slug}-{:016x}.git", hash.finish()));
        if !dir.exists() {
            // shortcut: clones full history, use a partial clone if large repositories get slow.
            let partial = dir.with_extension("partial");
            let _ = fs::remove_dir_all(&partial);
            fs::create_dir_all(cache.join("repos"))?;
            if is_snapshot(&source.name) {
                output(git().args(["init", "--quiet", "--bare", "--object-format=sha1"]).arg(&partial))?;
                // Snapshots hold the exact bytes on disk: no line ending changes, no filter programs.
                fs::create_dir_all(partial.join("info"))?;
                fs::write(partial.join("info/attributes"), "* -text -filter -ident -working-tree-encoding\n")?;
            } else {
                output(git().args(["clone", "--quiet", "--bare", "--", &source.url]).arg(&partial))
                    .with_context(|| format!("cannot fetch {}", source.name))?;
            }
            fs::rename(&partial, &dir)?;
        }
        Ok(Repo { dir, source })
    }

    fn git(&self) -> Command {
        let mut git = git();
        git.arg("--git-dir").arg(&self.dir);
        git
    }

    /// A commit of the folder as it is now, leaving out what its .gitignore does. The folder's own
    /// Git repository is not used or changed. The same files always give the same commit.
    fn snapshot(&self) -> Result<String> {
        let folder = &self.source.url;
        ensure!(Path::new(folder).is_dir(), "{folder} is not a folder on this machine");
        // Only a killed run leaves this behind; Curator never runs twice at once.
        let _ = fs::remove_file(self.dir.join("index.lock"));
        let mut add = self.git();
        output(add.args(["--work-tree", folder, "-c", "core.fsmonitor=false", "add", "--all", "--", "."]).current_dir(folder))
            .with_context(|| format!("cannot read {folder}"))?;
        let tree = String::from_utf8(output(self.git().arg("write-tree"))?)?;
        let mut commit = self.git();
        for who in ["AUTHOR", "COMMITTER"] {
            commit.env(format!("GIT_{who}_NAME"), "curator").env(format!("GIT_{who}_EMAIL"), "curator");
            commit.env(format!("GIT_{who}_DATE"), "@0 +0000");
        }
        let commit = output(commit.args(["commit-tree", tree.trim(), "-m", "snapshot"]))?;
        Ok(String::from_utf8(commit)?.trim().to_owned())
    }

    /// What the authors said about the commits an update brings to a folder, newest first.
    pub fn messages(&self, from: &str, to: &str, path: &str) -> Result<Vec<String>> {
        if is_snapshot(&self.source.name) {
            return Ok(vec![]);
        }
        let mut log = self.git();
        log.args(["log", "--no-merges", "--format=%s", &format!("{from}..{to}")]);
        if !path.is_empty() {
            log.args(["--", path]);
        }
        let log = output(&mut log)?;
        let log = String::from_utf8_lossy(&log);
        let mut messages: Vec<_> = log.lines().map(|line| line.replace(char::is_control, "")).collect();
        let more = messages.len().saturating_sub(10);
        if more > 0 {
            messages.truncate(10);
            messages.push(format!("and {more} older"));
        }
        Ok(messages)
    }

    /// A command that prints what changed in one folder between two commits.
    pub fn diff_command(&self, from: &str, to: &str, path: &str) -> Vec<String> {
        let dir = self.dir.to_string_lossy();
        ["git", "--git-dir", &dir, "diff", from, to, "--", path].map(str::to_owned).to_vec()
    }

    fn fetch(&self) -> Result<()> {
        let refs = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];
        output(self.git().args(["fetch", "--quiet", "--prune", "--", &self.source.url]).args(refs))
            .with_context(|| format!("cannot fetch {}", self.source.name))?;
        Ok(())
    }

    fn commit(&self, name: &str) -> Option<String> {
        let spec = format!("{name}^{{commit}}");
        let out = output(self.git().args(["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])).ok()?;
        Some(String::from_utf8(out).ok()?.trim().to_owned())
    }

    fn named(&self, name: &str) -> Option<String> {
        let hex = name.len() >= 7 && name.chars().all(|c| c.is_ascii_hexdigit());
        self.commit(&format!("refs/heads/{name}"))
            .or_else(|| self.commit(&format!("refs/tags/{name}")))
            .or_else(|| hex.then(|| self.commit(name)).flatten())
    }

    /// Makes a locked commit available, fetching only when the cache lacks it.
    pub fn require(&self, commit: &str) -> Result<()> {
        if is_snapshot(&self.source.name) {
            ensure!(self.commit(commit).is_some(), "that snapshot of {} is gone", self.source.name);
            return Ok(());
        }
        if self.commit(commit).is_none() {
            self.fetch()?;
        }
        if self.commit(commit).is_none() {
            // A force-pushed branch leaves the commit unreachable, but the host may still serve it.
            let _ = output(self.git().args(["fetch", "--quiet", "--", &self.source.url, commit]));
        }
        ensure!(self.commit(commit).is_some(), "{} no longer has commit {commit}", self.source.name);
        Ok(())
    }

    /// The newest commit of `reference`, or of the default branch. For a folder, its current files.
    pub fn latest(&self, reference: Option<&str>) -> Result<Resolved> {
        let subdir = String::new();
        if is_snapshot(&self.source.name) {
            return Ok(Resolved { commit: self.snapshot()?, reference: None, subdir });
        }
        self.fetch()?;
        if let Some(name) = reference {
            let release = if name.contains('*') { self.releases(name, None)?.into_iter().next() } else { None };
            let commit = self.named(release.as_deref().unwrap_or(name)).with_context(|| format!("{} has no {name:?}", self.source.name))?;
            return Ok(Resolved { commit, reference: Some(name.to_owned()), subdir });
        }
        let (commit, _) = self.head()?;
        self.require(&commit)?;
        Ok(Resolved { commit, reference: None, subdir })
    }

    /// The tags matching a pattern, newest version first. Previews count only if the pattern has a `-`.
    fn releases(&self, pattern: &str, commit: Option<&str>) -> Result<Vec<String>> {
        let mut tag = self.git();
        tag.args(["-c", "versionsort.suffix=-", "tag", "--sort=-version:refname", "--list", pattern]);
        if let Some(commit) = commit {
            tag.args(["--points-at", commit]);
        }
        let tags = String::from_utf8(output(&mut tag)?)?;
        Ok(tags.lines().filter(|tag| pattern.contains('-') || !tag.contains('-')).map(str::to_owned).collect())
    }

    /// Puts the version that a commit is into a command or URL, in place of `{ref}`.
    pub fn fill(&self, template: &str, reference: Option<&str>, commit: &str) -> Result<String> {
        if !template.contains("{ref}") {
            return Ok(template.to_owned());
        }
        let mut version = reference.context("{ref} needs a ref in plugins.toml")?.to_owned();
        if version.contains('*') {
            let mut releases = self.releases(&version, Some(commit))?;
            if releases.is_empty() {
                // The cache can have the commit from before it was released.
                self.fetch()?;
                releases = self.releases(&version, Some(commit))?;
            }
            let found = releases.into_iter().next();
            version = found.with_context(|| format!("{commit} is not a release that matches {version:?}"))?;
        }
        // The version comes from the author and can end up in a shell command.
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.+/".contains(c);
        ensure!(version.chars().all(plain) && !version.starts_with('-'), "{version:?} is not a plain version name");
        Ok(template.replace("{ref}", &version))
    }

    /// Adds a file from a URL to a mod. The cache keeps it as a Git object, like the mod's other files.
    pub fn download(&self, found: &mut Mod, file: &str, url: &str, locked: Option<&String>) -> Result<()> {
        ensure!(!found.has(file), "{} already has a file {file}", found.id);
        let kept = format!("refs/curator/{}", hash(url.as_bytes())?);
        let find = || -> Result<Option<(String, String)>> {
            let refs = output(self.git().args(["for-each-ref", "--format=%(objectname) %(refname:lstrip=3)", &kept]))?;
            let refs = String::from_utf8(refs)?;
            Ok(refs.lines().next().and_then(|line| line.split_once(' ')).map(|(blob, sum)| (blob.to_owned(), sum.to_owned())))
        };
        if find()?.is_none() {
            let temp = self.dir.join("download");
            let mut curl = Command::new("curl");
            curl.args(["--fail", "--silent", "--show-error", "--location", "--proto", "=https,file", "--connect-timeout", "30"]);
            let done = curl.arg("--output").arg(&temp).args(["--url", url]).output().context("cannot run curl")?;
            ensure!(done.status.success(), "cannot download {url}: {}", String::from_utf8_lossy(&done.stderr).trim());
            let sum = Command::new("sha256sum").stdin(fs::File::open(&temp)?).output().context("cannot run sha256sum")?;
            let sum = String::from_utf8(sum.stdout)?;
            let sum = sum.split(' ').next().filter(|sum| sum.len() == 64).context("sha256sum failed")?;
            let blob = String::from_utf8(output(self.git().args(["hash-object", "-w", "--no-filters", "--"]).arg(&temp))?)?;
            output(self.git().args(["update-ref", &format!("{kept}/{sum}"), blob.trim()]))?;
            fs::remove_file(&temp)?;
        }
        let (blob, sha256) = find()?.context("the download is not in the cache")?;
        ensure!(
            locked.is_none_or(|locked| *locked == sha256),
            "{url} is not the file in plugins.lock; run `herdr-curator update {}` to review it",
            found.id
        );
        found.files.push(File { path: file.to_owned(), blob, mode: "100755".to_owned() });
        found.downloads.push(Download { file: file.to_owned(), url: url.to_owned(), sha256 });
        Ok(())
    }

    /// The default branch's commit and name, as the remote reports them now.
    fn head(&self) -> Result<(String, Option<String>)> {
        let out = output(git().args(["ls-remote", "--symref", "--", &self.source.url, "HEAD"]))?;
        let out = String::from_utf8(out)?;
        let branch = out.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"));
        let commit = out.lines().find_map(|l| l.strip_suffix("\tHEAD").filter(|c| !c.starts_with("ref:")));
        let commit = commit.with_context(|| format!("{} has no commits", self.source.name))?;
        Ok((commit.to_owned(), branch.map(str::to_owned)))
    }

    /// Splits `REF/PATH`. A branch name can contain slashes, so the longest real name wins.
    pub fn resolve_tree(&self, tree: &str) -> Result<Resolved> {
        self.fetch()?;
        let ends = tree.match_indices('/').map(|(i, _)| i).chain([tree.len()]);
        for end in ends.collect::<Vec<_>>().into_iter().rev() {
            let name = &tree[..end];
            let Some(commit) = self.named(name) else { continue };
            let default = self.head()?.1.as_deref() == Some(name);
            return Ok(Resolved {
                commit,
                reference: (!default).then(|| name.to_owned()),
                subdir: clean_subdir(&tree[end..])?,
            });
        }
        bail!("{} has no branch, tag or commit matching {tree:?}", self.source.name)
    }

    fn tree(&self, commit: &str, path: &str) -> Result<Vec<File>> {
        let mut command = self.git();
        command.args(["ls-tree", "-r", "-z", "--full-tree", commit]);
        if !path.is_empty() {
            command.args(["--", path]);
        }
        let out = output(&mut command)?;
        let entries = out.split(|b| *b == 0).filter(|e| !e.is_empty());
        entries
            .map(|entry| {
                let entry = String::from_utf8_lossy(entry);
                let (meta, path) = entry.split_once('\t').context("unexpected ls-tree output")?;
                let mut meta = meta.split(' ');
                let (mode, blob) = (meta.next().unwrap_or_default(), meta.nth(1).unwrap_or_default());
                Ok(File { path: path.to_owned(), blob: blob.to_owned(), mode: mode.to_owned() })
            })
            .collect()
    }

    /// Every installable `mods/<id>/` folder under `subdir`, plus a note on each near miss.
    pub fn discover(&self, commit: &str, subdir: &str) -> Result<(Vec<Mod>, Vec<String>)> {
        let files = self.tree(commit, "")?;
        let mut folders: BTreeMap<&str, Vec<File>> = BTreeMap::new();
        for file in &files {
            let parts: Vec<_> = file.path.split('/').collect();
            for i in 0..parts.len().saturating_sub(2) {
                if parts[i] != "mods" || !valid_name(parts[i + 1]) {
                    continue;
                }
                let len = parts[..i + 2].iter().map(|p| p.len() + 1).sum::<usize>() - 1;
                let folder = &file.path[..len];
                if is_under(folder, subdir) && !folder.contains(char::is_control) {
                    let path = file.path[len + 1..].to_owned();
                    folders.entry(folder).or_default().push(File { path, ..file.clone() });
                }
            }
        }
        let (mut mods, mut skipped) = (vec![], vec![]);
        for (path, mut files) in folders {
            files.retain(|f| !GENERATED.contains(&f.path.as_str()));
            let id = path.rsplit('/').next().unwrap_or_default().to_owned();
            let found = Mod { id, path: path.to_owned(), files, downloads: vec![] };
            if !found.has("mod.json") {
                skipped.push(format!("{path}: no mod.json"));
            } else if !found.has("main.js") && !found.has("link.js") {
                skipped.push(format!("{path}: no main.js or link.js"));
            } else {
                mods.push(found);
            }
        }
        Ok((mods, skipped))
    }

    /// One mod folder at one commit.
    pub fn files(&self, commit: &str, path: &str) -> Result<Mod> {
        let mut files = self.tree(commit, path)?;
        for file in &mut files {
            file.path = file.path[path.len()..].trim_start_matches('/').to_owned();
        }
        files.retain(|f| !GENERATED.contains(&f.path.as_str()));
        let id = path.rsplit('/').next().unwrap_or_default().to_owned();
        Ok(Mod { id, path: path.to_owned(), files, downloads: vec![] })
    }

    /// The commit, `from` or older, whose copy of the folder has the lowest `distance`; the newest wins a tie.
    pub fn closest_in_history(
        &self,
        from: &str,
        path: &str,
        distance: impl Fn(&Mod) -> Option<usize>,
    ) -> Result<Option<(String, Mod)>> {
        let log = String::from_utf8(output(self.git().args(["log", "--format=%H", from, "--", path]))?)?;
        let mut best: Option<(usize, String, Mod)> = None;
        for commit in [from].into_iter().chain(log.lines()) {
            let found = self.files(commit, path)?;
            let Some(distance) = distance(&found) else { continue };
            if best.as_ref().is_none_or(|(least, ..)| distance < *least) {
                best = Some((distance, commit.to_owned(), found));
            }
            if distance == 0 {
                break;
            }
        }
        Ok(best.map(|(_, commit, found)| (commit, found)))
    }

    /// The shortcuts in the package's keys.json.
    pub fn suggested_keys(&self, commit: &str, package: &str) -> Result<Vec<Key>> {
        let path = if package.is_empty() { "keys.json".to_owned() } else { format!("{package}/keys.json") };
        let Some(file) = self.tree(commit, &path)?.into_iter().find(|f| f.path == path) else {
            return Ok(vec![]);
        };
        let keys = serde_json::from_slice(&self.read(&[&file.blob])?[0]).unwrap_or_default();
        Ok(keys::parse(&keys).into_iter().filter(|key| !key.to_string().contains(char::is_control)).collect())
    }

    fn read(&self, blobs: &[&str]) -> Result<Vec<Vec<u8>>> {
        let mut child = self
            .git()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot run git")?;
        let mut stdin = child.stdin.take().expect("piped");
        let input = blobs.join("\n") + "\n";
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let mut out = BufReader::new(child.stdout.take().expect("piped"));
        let mut contents = Vec::with_capacity(blobs.len());
        for blob in blobs {
            let mut header = String::new();
            out.read_line(&mut header)?;
            let size = header.trim_end().strip_prefix(&format!("{blob} blob ")).and_then(|s| s.parse().ok());
            let size: usize = size.with_context(|| format!("cannot read {blob} from {}", self.source.name))?;
            let mut data = vec![0; size + 1];
            out.read_exact(&mut data)?;
            data.pop();
            contents.push(data);
        }
        let _ = writer.join();
        child.wait()?;
        Ok(contents)
    }

    /// Writes a whole commit into `dest`, for an installer to run in.
    pub fn extract_all(&self, commit: &str, dest: &Path) -> Result<()> {
        fs::create_dir_all(dest)?;
        let tar = dest.with_extension("tar");
        output(self.git().args(["archive", "--format=tar", "-o"]).arg(&tar).arg(commit))?;
        let unpacked = Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(dest).status().context("cannot run tar")?;
        ensure!(unpacked.success(), "cannot unpack {}", self.source.name);
        Ok(fs::remove_file(tar)?)
    }

    /// Writes a validated mod's files into `dest`, which must not exist yet.
    pub fn extract(&self, found: &Mod, dest: &Path) -> Result<()> {
        let blobs: Vec<_> = found.files.iter().map(|f| f.blob.as_str()).collect();
        fs::create_dir_all(dest.parent().context("no parent folder")?)?;
        fs::create_dir(dest).with_context(|| format!("cannot create {}", dest.display()))?;
        for (file, data) in found.files.iter().zip(self.read(&blobs)?) {
            let path = dest.join(&file.path);
            fs::create_dir_all(path.parent().expect("inside dest"))?;
            fs::write(&path, data).with_context(|| format!("cannot write {}", path.display()))?;
            if file.mode == "100755" {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_forms_people_paste() {
        let parse = |s: &str| Source::parse(s).map(|(source, tree)| (source.name, tree));
        for input in ["o/r", "github.com/o/r", "https://github.com/o/r.git", "https://github.com/o/r/?tab=readme"] {
            assert_eq!(parse(input).unwrap(), ("o/r".into(), None), "{input}");
        }
        assert_eq!(
            parse("https://github.com/o/r/tree/feat/x/herdr/a").unwrap(),
            ("o/r".into(), Some("feat/x/herdr/a".into()))
        );
        assert_eq!(parse("file:///srv/repo").unwrap(), ("file:///srv/repo".into(), None));
        assert_eq!(Source::folder("/srv/repo/").unwrap().name, "/srv/repo");
        for input in ["o", "", "-o/r", "https://gitlab.com/o/r", "https://github.com/o/r/blob/main/x.js", "ext::sh -c x"] {
            assert!(parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn subdirectories_stay_inside_the_repository() {
        assert_eq!(clean_subdir("/a/./b/").unwrap(), "a/b");
        assert!(clean_subdir("a/../../b").is_err());
        assert!(is_under("a/b", "a") && is_under("a", "a") && is_under("a", ""));
        assert!(!is_under("ab", "a"));
    }
}
