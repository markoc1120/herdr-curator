//! What a command shows, asks and reports: as text for people, or as one JSON object for the panel.

use crate::source::hash;
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, Write};

/// One mod in a review. The panel shows the same facts and files as the terminal.
#[derive(Default, Serialize)]
pub struct Details {
    pub id: String,
    pub title: String,
    /// A label and its text, in order.
    pub facts: Vec<(&'static str, String)>,
    /// What happens to a file, if that differs per file, and its path.
    pub files: Vec<(&'static str, String)>,
    /// The folder with the files as they will be installed.
    pub inspect: Option<String>,
    /// A command that prints what an update changes. Its last argument is the mod's path.
    pub compare: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct Review {
    pub question: &'static str,
    pub mods: Vec<Details>,
    /// Free shortcuts, which need their own yes.
    pub shortcuts: Vec<String>,
}

#[derive(Serialize)]
struct Pending {
    /// Approving means running the command again with this value.
    digest: String,
    #[serde(flatten)]
    review: Review,
}

#[derive(Serialize)]
pub struct Choice {
    pub id: String,
    pub path: String,
}

#[derive(Default, Serialize)]
struct Report {
    installed: Vec<Value>,
    choose: Vec<Choice>,
    review: Option<Pending>,
    /// What `update --check` found: an id with its newer commit, if any, or an error.
    updates: Vec<Value>,
    messages: Vec<String>,
    errors: Vec<String>,
}

/// Stops a JSON command that needs an answer. Nothing has gone wrong.
#[derive(Debug)]
pub struct Unanswered;

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("needs an answer")
    }
}

impl std::error::Error for Unanswered {}

pub struct Ui {
    pub json: bool,
    /// Whether to add free shortcuts, in JSON mode.
    keys: bool,
    /// Answers by review digest, in JSON mode.
    answers: BTreeMap<String, bool>,
    /// Whether the user said no to a review in the terminal.
    pub declined: bool,
    report: Report,
}

fn ask(question: &str) -> Result<String> {
    print!("\n{question} ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(answer.trim().to_owned())
}

fn yes(question: &str) -> Result<bool> {
    let answer = ask(&format!("{question} [y/N]"))?;
    Ok(matches!(answer.to_lowercase().as_str(), "y" | "yes"))
}

impl Ui {
    pub fn new(json: bool, keys: bool, approve: Vec<String>, decline: Vec<String>) -> Ui {
        let approve = approve.into_iter().map(|digest| (digest, true));
        let answers = approve.chain(decline.into_iter().map(|digest| (digest, false))).collect();
        Ui { json, keys, answers, declined: false, report: Report::default() }
    }

    pub fn say(&mut self, text: String) {
        if self.json { self.report.messages.push(text) } else { println!("{text}") }
    }

    pub fn fail(&mut self, text: String) {
        if self.json { self.report.errors.push(text) } else { eprintln!("{text}") }
    }

    pub fn list(&mut self, rows: Vec<Value>) {
        self.report.installed = rows;
    }

    /// Reports the newer commit of a mod, if there is one.
    pub fn checked(&mut self, id: &str, now: &str, found: Result<Option<String>>) {
        let error = found.as_ref().err().map(|error| format!("{error:#}"));
        let commit = found.unwrap_or_default();
        if self.json {
            self.report.updates.push(json!({"id": id, "commit": commit, "error": error}));
        } else if let Some(error) = error {
            self.fail(format!("{id}: {error}"));
        } else if let Some(commit) = commit {
            self.say(format!("{id} has an update: {now:.7} → {commit:.7}"));
        } else {
            self.say(format!("{id} is up to date."));
        }
    }

    /// Asks which mods of a collection to install.
    pub fn choose(&mut self, mods: Vec<Choice>) -> Result<Vec<String>> {
        if self.json {
            self.report.choose = mods;
            bail!(Unanswered);
        }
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

    /// Shows a review and asks for approval, or for JSON looks up the answer to exactly this review.
    pub fn approve(&mut self, review: Review) -> Result<bool> {
        if !self.json {
            review.print();
            let approved = yes(review.question)?;
            if !approved {
                self.declined = true;
                println!("Cancelled. Nothing changed.");
            }
            return Ok(approved);
        }
        let digest = hash(&serde_json::to_vec(&review)?).context("cannot identify the review")?;
        if let Some(answer) = self.answers.remove(&digest) {
            return Ok(answer);
        }
        if !self.answers.is_empty() {
            self.report.messages.push("Something changed since you looked. Please review it again.".to_owned());
        }
        self.report.review = Some(Pending { digest, review });
        bail!(Unanswered)
    }

    /// Asks whether to add the free shortcuts of an approved review.
    pub fn approve_shortcuts(&self, free: &[String]) -> Result<bool> {
        if self.json || free.is_empty() {
            return Ok(self.keys);
        }
        println!("\nFree shortcuts:\n  {}", free.join("\n  "));
        println!("Once keys.json is edited, Herdr no longer adds its own new shortcuts to it.");
        yes("Add them to keys.json?")
    }

    /// Reports how the command ended, and returns the exit code.
    pub fn finish(mut self, result: Result<()>) -> i32 {
        let error = result.err().filter(|error| !error.is::<Unanswered>());
        let code = i32::from(error.is_some());
        if let Some(error) = error {
            self.fail(if self.json { format!("{error:#}") } else { format!("Error: {error:#}") });
        }
        if self.json {
            println!("{}", serde_json::to_string_pretty(&self.report).expect("plain data"));
        }
        code
    }
}

impl Review {
    fn print(&self) {
        for found in &self.mods {
            println!("\n{}\n", found.title);
            for (label, text) in &found.facts {
                println!("  {label:11}  {text}");
            }
            if let Some(inspect) = &found.inspect {
                println!("  {:11}  {inspect}", "Inspect");
            }
            if let Some(compare) = &found.compare {
                let quoted = |word: &String| {
                    let plain = word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
                    if plain { word.clone() } else { format!("'{}'", word.replace('\'', r"'\''")) }
                };
                println!("  {:11}  {}", "Compare", compare.iter().map(quoted).collect::<Vec<_>>().join(" "));
            }
            for (mark, file) in &found.files {
                println!("  {mark:11}  {file}");
            }
        }
        if self.mods.iter().any(|m| m.inspect.is_some()) {
            println!("\nMods run with your user permissions.");
        }
    }
}
