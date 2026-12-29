//! Shortcuts a package suggests, and whether keys.json has room for them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// One binding in keys.json.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Key {
    pub section: String,
    pub key: String,
    pub action: Value,
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} → {} ({})", self.key, text(&self.action), self.section)
    }
}

fn text(action: &Value) -> String {
    action.as_str().map_or_else(|| action.to_string(), str::to_owned)
}

/// Every binding in a keys.json. A package can also keep one set per operating system.
pub fn parse(keys: &Value) -> Vec<Key> {
    let keys = keys.get(std::env::consts::OS).unwrap_or(keys);
    let sections = keys.as_object().into_iter().flatten();
    sections
        .flat_map(|(section, keys)| keys.as_object().into_iter().flatten().map(move |(key, action)| (section, key, action)))
        .filter(|(.., action)| action.is_string() || action["command"].is_string())
        .map(|(section, key, action)| Key { section: section.clone(), key: key.clone(), action: action.clone() })
        .collect()
}

/// Whether an action opens the mod or sends it a command.
pub fn runs(action: &Value, id: &str) -> bool {
    let command = action.as_str().or(action["command"].as_str()).unwrap_or_default();
    let args = &action["args"];
    command.strip_prefix("mod.open:") == Some(id)
        || command.strip_prefix(id).is_some_and(|rest| rest.starts_with(['.', ':']))
        || (command == "mod.open" && args["name"] == id)
        || args["mod"] == id
}

/// `shift-super-p` and `cmd-shift-p` press the same keys.
fn normal(key: &str) -> (Vec<&'static str>, String) {
    let mut rest = key.to_lowercase();
    let mut modifiers = vec![];
    'next: loop {
        for (name, same) in [
            ("ctrl-", "ctrl"),
            ("alt-", "alt"),
            ("shift-", "shift"),
            ("cmd-", "cmd"),
            ("super-", "cmd"),
            ("win-", "cmd"),
        ] {
            if let Some(after) = rest.strip_prefix(name).filter(|after| !after.is_empty()) {
                modifiers.push(same);
                rest = after.to_owned();
                continue 'next;
            }
        }
        modifiers.sort();
        modifiers.dedup();
        return (modifiers, rest);
    }
}

/// Whether a shortcut is about this mod: it works inside it, or runs it.
pub fn belongs(id: &str, key: &Key) -> bool {
    let within = key.section.strip_prefix("mod:").and_then(|rest| rest.split(" > ").next());
    within == Some(id) || runs(&key.action, id)
}

/// Why Curator will not add a suggested shortcut for this mod, or None if it is free.
pub fn refusal(bound: &Value, id: &str, key: &Key) -> Option<String> {
    if !belongs(id, key) {
        return Some(format!("it does not run {id}"));
    }
    let pressed = normal(&key.key);
    let in_mod = key.section.starts_with("mod:");
    // Outside a mod, one section hides another's keys. Inside one, only its own section counts.
    let competes = |other: &str| if in_mod { other == key.section } else { !other.starts_with("mod:") };
    if let Some(other) = parse(bound).into_iter().find(|b| competes(&b.section) && normal(&b.key) == pressed) {
        return Some(if other.action == key.action {
            "already bound".to_owned()
        } else {
            format!("already runs {} ({})", text(&other.action), other.section)
        });
    }
    // Herdr's guide: shells and editors rely on plain ctrl+letter and ctrl+[.
    let typed = pressed.1.len() == 1 && pressed.1.starts_with(|c: char| c.is_ascii_alphabetic() || c == '[');
    (!in_mod && pressed.0 == ["ctrl"] && typed).then(|| "terminal programs use that key".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(section: &str, key: &str, action: Value) -> Key {
        Key { section: section.into(), key: key.into(), action }
    }

    #[test]
    fn only_free_keys_that_run_the_mod_are_added() {
        let bound = json!({
            "global": {"cmd-shift-p": "tab.new", "alt-o": "mod.open:demo"},
            "terminal": {"ctrl-1": "terminal"},
            "mod:other": {"alt-x": "other.x"}
        });
        let refused = |section: &str, name: &str, action: Value| refusal(&bound, "demo", &key(section, name, action));
        let open = || json!("mod.open:demo");
        assert_eq!(refused("global", "alt-x", open()), None);
        assert_eq!(refused("global", "ctrl--", open()), None);
        assert_eq!(refused("global", "alt-y", json!({"command": "mod.open", "args": {"name": "demo"}})), None);
        assert_eq!(refused("mod:demo > Input", "cmd-shift-p", json!("demo.go")), None);
        assert_eq!(refused("mod:demo", "ctrl-s", json!("demo.save")), None);

        assert!(refused("global", "shift-super-P", open()).unwrap().contains("tab.new"));
        assert!(refused("global", "ctrl-1", open()).unwrap().contains("terminal"));
        assert_eq!(refused("global", "alt-o", open()).unwrap(), "already bound");
        assert!(refused("global", "ctrl-l", open()).unwrap().contains("terminal programs"));
        for action in [json!("send:rm -rf ~\n"), json!("mod.open:demo-two"), json!("demolish.x"), json!("agent.select:1")] {
            assert!(refused("global", "alt-z", action.clone()).unwrap().contains("does not run"), "{action}");
        }
    }

    #[test]
    fn reads_the_set_for_this_operating_system() {
        let mut keys = json!({"macos": {"global": {"cmd-e": "mod.open:x"}}, "windows": {"global": {"alt-e": "mod.open:x"}}});
        if ["macos", "windows"].contains(&std::env::consts::OS) {
            return;
        }
        assert_eq!(parse(&keys), []);
        keys[std::env::consts::OS] = json!({"global": {"alt-e": "mod.open:x"}});
        assert_eq!(parse(&keys), [key("global", "alt-e", json!("mod.open:x"))]);
    }
}
