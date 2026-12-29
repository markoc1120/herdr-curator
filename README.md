# herdr-curator

A plugin manager for [Herdr App](https://herdr.dev). You list mods in `plugins.toml`, and `sync` restores the same commits on another machine.

It works from the command line and from a panel in Herdr.

## Use

```sh
cargo install --path .
herdr-curator init                  # installs the panel

herdr-curator add https://github.com/sodiumsun/agenttrail/tree/main/herdr/agenttrail
herdr-curator add stefanoginella/herdr-powertools --mod git-panel --mod machine-stats
herdr-curator add ~/src/my-mods
herdr-curator list
herdr-curator update                # everything, or name mods and sources
herdr-curator remove agenttrail
herdr-curator sync
```

Every change shows its commit, files and effect on your layout, then asks first. Mods run with your user permissions, so look at the files before you approve. `herdr-app check` runs the mod's code, and only after you approve.

For the panel, open the command palette and choose **Curator: Manage Plugins**. Its buttons show their keys. To open it with a shortcut, bind `mod.open:curator` in Herdr's `keys.json`. After you upgrade Curator, `herdr-curator update curator` upgrades the panel too.

If a source has several mods and you name none, `add` lists them and asks.

If a mod is already installed, `add` finds the upstream commit it matches and manages it without rewriting anything. It refuses folders with edited files.

`update` replaces a mod with its newest version and keeps files you added to its folder. It skips a mod you edited. If the new version fails its check, the old one stays.

`sync` makes the profile match `plugins.toml` and `plugins.lock`: it installs missing mods, moves the others to their locked commits and offers to remove mods you no longer list.

## Mods with their own installer

Some mods need a program or a service, so their author wrote an installer. Add those to `plugins.toml` by hand, with the command to run in a copy of the repository and the mods it installs:

```toml
[[plugin]]
source = "ChmaraX/herdr-nvim"
ref = "v1.4.0"
mods = ["herdr-nvim", "herdr-nvim-header"]
install = "sh install.sh --app --version v1.4.0"
```

`sync` shows the command and the script, and runs it only after you approve. It runs again if a mod is missing or the command changes. For a newer version, change `ref` and the command, then run `update herdr-nvim`.

The script comes from the locked commit, but it can download anything, so pin its version too if it lets you. Curator tells you which layouts and shortcuts it changed, but cannot undo an installer. `remove` only stops managing the mods; uninstall them as their author describes.

## Shortcuts

Packages can suggest shortcuts in a `keys.json`. Curator shows them all and asks before it adds the free ones to yours. It never replaces a shortcut, and it skips ones that do not run the mod or that terminal programs need, such as `ctrl-l`. Removing a mod takes out only the shortcuts Curator added.

## Local folders

`add ~/src/my-mods` copies the folder's mods as they are now, including uncommitted changes and leaving out what `.gitignore` does. Run `sync` after an edit to copy them again. Curator never changes the folder. Its mods are not in `plugins.lock`, so another machine needs its own copy of the folder.

## Scripts

With `--json`, a command prints one object and never prompts. If it needs approval, it changes nothing and returns a `review` with a `digest`. Run the same command again with `--approve DIGEST` to go ahead, or `--decline DIGEST` to skip that step of a `sync`. Add `--keys` to accept the review's free shortcuts. If anything changed in between, the digest no longer counts and you get a new review. The panel works this way.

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

[[plugin]]
path = "~/src/my-mods"        # a local folder instead of a source
mods = ["my-mod"]
```

`HERDR_APP_HOME` selects another Herdr profile.

## Limits

- Without an installer of its own, a mod gets only its folder and shortcuts. Helpers and layouts stay manual.
- It refuses mods that contain symlinks or submodules.
- Herdr docks a mod only the first time it sees it. After you remove and add one again, place it yourself.
- If a pane still shows a mod you removed, close that pane.

## Develop

```sh
cargo test
cargo clippy --all-targets
```
