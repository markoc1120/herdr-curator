# herdr-curator

A plugin manager for [Herdr App](https://herdr.dev). You list mods in `plugins.toml`, and `sync` restores the same commits on another machine.

This is phase 0: a command line tool for installing, taking over, listing, removing and restoring mods. Updating, adding suggested keys and the Herdr panel come next.

## Use

```sh
cargo install --path .

herdr-curator add https://github.com/sodiumsun/agenttrail/tree/main/herdr/agenttrail
herdr-curator add stefanoginella/herdr-powertools --mod git-panel --mod machine-stats
herdr-curator list
herdr-curator remove agenttrail
herdr-curator sync
```

Every change shows its commit, files and effect on your layout, then asks first. Mods run with your user permissions, so look at the files before you approve. `herdr-app check` runs the mod's code, and only after you approve.

If a mod is already installed, `add` finds the upstream commit it matches and manages it without rewriting anything. It refuses folders with edited files.

## Files

| File | Contents |
| --- | --- |
| `~/.config/herdr-curator/plugins.toml` | What you want. Edit it by hand or with `add` and `remove`. |
| `~/.config/herdr-curator/plugins.lock` | The exact commit of each mod. Commit both files to your dotfiles. |
| `~/.local/share/herdr-curator/receipts/` | What Curator owns in each Herdr profile on this machine. |
| `~/.cache/herdr-curator/` | Git clones. Safe to delete. |

```toml
[[plugin]]
source = "sodiumsun/agenttrail"
subdir = "herdr/agenttrail"   # optional: where to look
ref = "next"                  # optional: a branch, tag or commit
mods = ["agenttrail"]         # optional when there is only one
```

`HERDR_APP_HOME` selects another Herdr profile.

## Limits

- Curator installs mod folders only. Helpers, keys and layouts stay manual.
- It refuses mods that contain symlinks or submodules.
- Herdr docks a mod only the first time it sees it. After you remove and add one again, place it yourself.
- If a pane still shows a mod you removed, close that pane.

## Develop

```sh
cargo test
cargo clippy --all-targets
```
