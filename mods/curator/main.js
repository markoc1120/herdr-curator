// Manages mods with the `herdr-curator` program. This panel only shows what the program reports
// and sends back answers: every rule about what may change lives in the program.
import { View, div } from "gpui-kit";
import { v_flex, h_flex, Editor, EditorState, Input, InputState, ScrollHandle } from "gpui-base";
import { appHome, checking, closeOverlay, exec, pickFolder, props, readTextFile, run, settings, theme } from "herdr";

const PREVIEW = 400_000;
// Herdr has the desktop's PATH, not the shell's, and that often lacks the folder `cargo install` uses.
const LAUNCH = 'PATH="$PATH:$HOME/.cargo/bin"; export PATH; exec herdr-curator "$@"';

async function curator(name, options, operands) {
  // The program must work on the profile this window shows.
  const args = [`HERDR_APP_HOME=${appHome()}`, "sh", "-c", LAUNCH, "sh", name, "--json", ...options, "--", ...operands];
  try {
    const result = await exec("env", args, { timeout: 600_000 });
    if (result.code === 127) return { errors: ["Herdr cannot find herdr-curator. Install it in ~/.cargo/bin or ~/.local/bin."] };
    try {
      return JSON.parse(result.stdout);
    } catch {
      return { errors: [result.stderr.trim() || `herdr-curator stopped with code ${result.code}`] };
    }
  } catch (error) {
    return { errors: [String(error?.message ?? error)] };
  }
}

export default class Curator extends View {
  init(_props, cx) {
    this.handle = cx.focus_handle();
    this.handle.focus();
    this.scroll = ScrollHandle.new();
    this.source = InputState.new({ placeholder: "owner/repo, a GitHub URL or a local folder" });
    this.source.on("submit", (_e, cx) => this.add(cx));
    this.rows = [];
    /** What is known about newer versions, by mod id. */
    this.updates = {};
    this.shipped = 0;
    this.messages = [];
    this.errors = [];
    this.show("list");
    if (checking()) return;
    this.busy = "Looking at your mods";
    cx.spawn(async (cx) => {
      await this.reload();
      this.busy = null;
      cx.notify();
    });
  }

  show(view) {
    this.view = view;
    this.at = view === "list" ? Math.max(0, this.rows.findIndex((row) => row.id === this.selected)) : 0;
    this.scroll.scroll_to_item(this.at);
  }

  async reload(select = this.selected) {
    const reply = await curator("list", [], []);
    const before = this.rows.length ? new Map(this.rows.map((row) => [row.id, row.commit])) : null;
    const rows = reply.installed ?? [];
    this.errors.push(...(reply.errors ?? []));
    this.rows = rows.filter((row) => row.state !== "shipped").sort((a, b) => !a.source - !b.source);
    this.shipped = rows.length - this.rows.length;
    for (const row of this.rows) {
      if (before && before.get(row.id) !== row.commit) this.updates[row.id] = { done: before.has(row.id) ? "updated" : "installed" };
    }
    const at = this.rows.findIndex((row) => row.id === select);
    // The row of a removed mod is gone, so the next one takes its place.
    this.at = Math.max(0, at < 0 ? Math.min(this.at, this.rows.length - 1) : at);
    this.scroll.scroll_to_item(this.at);
  }

  /** Runs a command and shows what it needs next: a choice, an approval or nothing. */
  start(cx, busy, command, answers = []) {
    if (this.busy) return;
    this.busy = busy;
    this.command = command;
    if (this.view === "list") this.selected = this.rows[this.at]?.id;
    cx.notify();
    cx.spawn(async (cx) => {
      const reply = await curator(command.name, [...command.options, ...answers], command.operands);
      // The rows show how an update went.
      this.messages = command.name === "update" ? [] : reply.messages ?? [];
      this.errors = reply.errors ?? [];
      this.handle.focus();
      if (reply.choose?.length) {
        this.choices = reply.choose;
        this.chosen = new Set();
        this.show("choose");
      } else if (reply.review) {
        this.review = reply.review;
        this.keys = false;
        this.show("review");
      } else {
        this.show("list");
        await this.reload(command.select);
      }
      this.busy = null;
      cx.notify();
    });
  }

  openAdd(cx) {
    this.selected = this.rows[this.at]?.id;
    this.messages = [];
    this.errors = [];
    this.show("add");
    this.source.focus();
    cx.notify();
  }

  add(cx) {
    const source = this.source.value().trim();
    if (source) this.start(cx, `Fetching ${source}`, { name: "add", options: [], operands: [source], declined: [] });
  }

  browse(cx) {
    cx.spawn(async (cx) => {
      const folder = await pickFolder({ prompt: "Choose a folder with mods" });
      if (folder) this.source.set_value(folder);
      this.source.focus();
      cx.notify();
    });
  }

  install(cx) {
    const ids = this.chosen.size ? [...this.chosen] : [this.choices[this.at].id];
    this.start(cx, "Preparing a review", { ...this.command, options: ids.flatMap((id) => ["--mod", id]) });
  }

  /** Marks the rows that have a newer version. Once they are marked, reviews those updates. */
  update(cx, rows) {
    if (this.busy) return;
    const found = rows.filter((row) => this.updates[row.id]?.commit).map((row) => row.id);
    if (found.length) {
      this.start(cx, "Preparing a review", { name: "update", options: [], operands: found, declined: [] });
      return;
    }
    const ids = rows.filter((row) => row.source).map((row) => row.id);
    if (!ids.length) return;
    this.busy = "Looking for updates";
    this.errors = [];
    for (const id of ids) this.updates[id] = { checking: true };
    cx.notify();
    cx.spawn(async (cx) => {
      const reply = await curator("update", ["--check"], ids);
      for (const id of ids) delete this.updates[id];
      for (const update of reply.updates ?? []) this.updates[update.id] = update;
      if (!reply.updates?.length) this.errors = reply.errors ?? [];
      this.busy = null;
      cx.notify();
    });
  }

  sync(cx) {
    this.start(cx, "Comparing with plugins.toml", { name: "sync", options: [], operands: [], declined: [] });
  }

  remove(cx, id) {
    this.start(cx, "Preparing a review", { name: "remove", options: [], operands: [id], declined: [] });
  }

  answer(cx, approve) {
    const { digest, mods } = this.review;
    const declined = approve ? this.command.declined : [...this.command.declined, digest];
    const answers = declined.flatMap((digest) => ["--decline", digest]);
    if (approve) answers.push("--approve", digest);
    if (approve && this.keys) answers.push("--keys");
    this.start(cx, approve ? "Working" : "Skipping", { ...this.command, declined, select: mods[0].id }, answers);
  }

  cancel(cx) {
    this.messages = [];
    this.errors = [];
    this.show("list");
    this.handle.focus();
    cx.notify();
  }

  open(row) {
    if (!row?.open || row.id === "curator") return;
    closeOverlay(props().overlay);
    run("mod.open", { name: row.id });
  }

  /** Everything in the review, one entry per row. */
  lines() {
    return this.review.mods.flatMap((mod) => [
      { title: mod.title },
      ...mod.facts.map(([label, text]) => ({ label, text })),
      ...mod.files.map(([label, path]) => ({ mod, label, path })),
    ]);
  }

  inspect(cx, file) {
    if (!file?.path) return;
    this.back = this.at;
    this.preview = { title: file.path, text: "Loading…" };
    this.view = "file";
    cx.notify();
    cx.spawn(async (cx) => {
      const { mod, path } = file;
      let text;
      try {
        if (mod.compare) {
          const command = mod.compare.with(-1, `${mod.compare.at(-1)}/${path}`);
          const result = await exec(command[0], command.slice(1));
          text = result.code === 0 ? result.stdout : null;
        } else {
          text = await readTextFile(`${mod.inspect}/${path}`);
        }
      } catch {}
      if (this.view !== "file" || this.preview.title !== path) return;
      if (text == null || text.includes("\0")) {
        this.preview.text = `Cannot show this file here. It is in ${mod.inspect}`;
      } else {
        const t = theme();
        const cut = text.length > PREVIEW;
        this.preview.cut = cut;
        this.preview.code = EditorState.new({
          language: mod.compare ? "diff" : path.split(".").pop(),
          readonly: true,
          soft_wrap: true,
          value: cut ? text.slice(0, PREVIEW) : text,
          font_family: settings().font_family,
          syntax: { keyword: t.ansi5, string: t.ansi2, comment: t.dim, function: t.ansi4, type: t.ansi3, number: t.ansi1, constant: t.ansi6 },
        });
      }
      cx.notify();
    });
  }

  leaveFile(cx) {
    this.preview.code?.release();
    this.preview = null;
    this.view = "review";
    this.at = this.back;
    this.handle.focus();
    cx.notify();
  }

  key(e, cx) {
    const { key } = e;
    const { control, alt, platform } = e.modifiers;
    if (this.key_(key, Boolean(control || alt || platform), e.modifiers.shift, cx)) {
      cx.stop_propagation();
      cx.notify();
    }
  }

  /** Returns whether the key did something here. */
  key_(key, modified, shift, cx) {
    if (key === "escape") {
      if (this.busy || this.view === "list") closeOverlay(props().overlay);
      else if (this.view === "file") this.leaveFile(cx);
      else this.cancel(cx);
      return true;
    }
    if (this.busy || modified || this.view === "add" || this.view === "file") return false;
    const items = this.view === "list" ? this.rows : this.view === "choose" ? this.choices : this.lines();
    const item = items[this.at];
    const step = { down: 1, j: 1, pagedown: 10, up: -1, k: -1, pageup: -10 }[key];
    if (step) {
      this.at = Math.max(0, Math.min(this.at + step, items.length - 1));
      this.scroll.scroll_to_item(this.at);
      return true;
    }
    const actions = {
      list: {
        a: () => this.openAdd(cx),
        enter: () => this.open(item),
        u: () => this.update(cx, shift ? this.rows : [item]),
        s: () => this.sync(cx),
        x: () => item?.source && this.remove(cx, item.id),
      },
      choose: { space: () => this.toggle(item.id), enter: () => this.install(cx) },
      review: {
        enter: () => this.inspect(cx, item),
        y: () => this.answer(cx, true),
        n: () => (this.command.name === "sync" ? this.answer(cx, false) : this.cancel(cx)),
        t: () => (this.keys = this.review.shortcuts.length > 0 && !this.keys),
      },
    };
    const action = actions[this.view][key];
    action?.();
    return Boolean(action);
  }

  toggle(id) {
    if (!this.chosen.delete(id)) this.chosen.add(id);
  }

  render() {
    const t = theme();
    const body = { list: this.list, add: this.addForm, choose: this.choose, review: this.reviewed, file: this.file }[this.view];
    // A window, not a dialog: Herdr closes dialogs on Esc, and here Esc also goes back.
    return v_flex()
      .id("curator")
      .track_focus(this.handle)
      .on_key_down((e, cx) => this.key(e, cx))
      .size_full()
      .min_h(0)
      .bg(t.background)
      .text_color(t.foreground)
      .text_size(13)
      .child(this.header(t))
      .child(v_flex().id("body").flex_1().min_h(0)
        // Only the header drags the window.
        .on_mouse_down("left", (_e, cx) => {
          cx.stop_propagation();
          if (this.view !== "add" && this.view !== "file") this.handle.focus();
        })
        .children(this.notes(t))
        .child(body.call(this, t)));
  }

  header(t) {
    const titles = {
      list: "Curator",
      add: "Add mods",
      choose: "Which mods?",
      review: this.review?.question,
      file: this.preview?.title,
    };
    return h_flex().h(42).flex_none().px(14).items_center().gap(10).border_b(1).border_color(t.border)
      .child(div().flex_none().max_w(480).truncate().font_semibold().child(titles[this.view] ?? ""))
      // Results go here, so the list below never moves.
      .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(this.busy ? "" : this.messages.join(" · ")))
      .when(Boolean(this.busy), (el) => el.child(div().text_size(12).text_color(t.working).child(`${this.busy}…`)))
      .child(div().text_size(11).text_color(t.dim).child(this.busy || this.view === "list" ? "Esc closes" : "Esc goes back"));
  }

  notes(t) {
    if (!this.errors.length) return [];
    const long = this.errors.join("\n");
    return [
      v_flex().id("notes").flex_none().px(14).py(8).gap(3).border_b(1).border_color(t.border)
        .when(long.length > 600 || long.split("\n").length > 7, (el) => el.h(150).overflow_y_scrollbar())
        .children(this.errors.map((text) => div().flex_none().text_size(12).text_color(t.blocked).child(text))),
    ];
  }

  button(t, id, label, key, action, primary) {
    return h_flex().id(id).h(26).px(10).gap(6).items_center().rounded(7).text_size(12).cursor_pointer()
      .bg(primary ? t.solid : t.raised)
      .text_color(primary ? t.solid_foreground : t.foreground)
      .when(Boolean(this.busy), (el) => el.opacity(0.5))
      .hover((s) => s.opacity(0.88))
      .on_click((_e, cx) => {
        if (this.busy) return;
        action(cx);
        cx.notify();
      })
      .child(label)
      .child(div().text_size(11).opacity(0.6).child(key));
  }

  /** The bar at the bottom: a hint on the left, buttons on the right. */
  footer(t, hint, ...buttons) {
    return h_flex().min_h(42).flex_none().px(14).py(7).gap(8).items_center().border_t(1).border_color(t.border)
      .child(div().flex_1().min_w(0).text_size(11.5).text_color(t.dim).child(hint))
      .children(buttons.filter(Boolean));
  }

  scroller(rows) {
    return v_flex().id(`scroll-${this.view}`).flex_1().min_h(0).px(4).py(6).overflow_y_scrollbar().track_scroll(this.scroll).children(rows);
  }

  row(t, id, at, action) {
    return h_flex().id(id).flex_none().min_h(32).px(10).gap(10).items_center().rounded(7).cursor_pointer()
      .when(at === this.at, (el) => el.bg(t.hover))
      .hover((s) => s.bg(t.hover))
      .on_click((_e, cx) => {
        this.at = at;
        action?.(cx);
        cx.notify();
      });
  }

  /** What the row says about newer versions, and its color. */
  news(t, id) {
    const update = this.updates[id];
    if (!update) return ["", t.dim];
    if (update.checking) return ["checking…", t.working];
    if (update.done) return [update.done, t.done];
    if (update.error) return ["check failed", t.blocked];
    return update.commit ? ["update available", t.accent] : ["up to date", t.dim];
  }

  list(t) {
    const color = { managed: t.done, installer: t.done, edited: t.blocked, missing: t.blocked, unmanaged: t.dim };
    const rows = this.rows.map((row, i) => {
      const [news, newsColor] = this.news(t, row.id);
      return this.row(t, `mod-${row.id}`, i)
        .child(div().w(180).flex_none().truncate().font_medium().child(row.id))
        .child(div().w(80).flex_none().text_size(12).text_color(color[row.state]).child(row.source?.startsWith("/") && row.state === "managed" ? "local" : row.state))
        .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(row.edits || this.updates[row.id]?.error || row.source || ""))
        .child(div().w(100).flex_none().text_size(12).text_color(newsColor).child(news))
        .child(div().w(50).flex_none().text_size(11).text_color(t.dim).child(row.commit?.slice(0, 7) ?? ""));
    });
    const row = this.rows[this.at];
    const hint = this.rows.some((row) => this.updates[row.id]?.commit) ? "Press Update again to review" : `${this.shipped} more came with Herdr`;
    return v_flex().flex_1().min_h(0)
      .child(this.scroller(rows))
      .child(this.footer(t, hint,
        row?.open && row.id !== "curator" && this.button(t, "open", "Open", "enter", () => this.open(row)),
        row?.source && this.button(t, "remove", "Remove", "x", (cx) => this.remove(cx, row.id)),
        row?.source && this.button(t, "update", "Update", "u", (cx) => this.update(cx, [row])),
        this.button(t, "update-all", "Update all", "shift u", (cx) => this.update(cx, this.rows)),
        this.button(t, "sync", "Sync", "s", (cx) => this.sync(cx)),
        this.button(t, "add", "Add", "a", (cx) => this.openAdd(cx), true)));
  }

  addForm(t) {
    return v_flex().flex_1().min_h(0)
      .child(div().flex_1().p(14)
        .child(Input.new(this.source).h(36).px(10).rounded(6).border_1().border_color(t.accent).bg(t.background).text_size(13).text_color(t.foreground)))
      .child(this.footer(t, "You see every file and change before anything is installed.",
        this.button(t, "browse", "Choose a folder", "", (cx) => this.browse(cx)),
        this.button(t, "fetch", "Continue", "enter", (cx) => this.add(cx), true)));
  }

  choose(t) {
    const rows = this.choices.map((found, i) =>
      this.row(t, `choice-${i}`, i, () => this.toggle(found.id))
        .child(div().w(14).flex_none().text_color(t.accent).child(this.chosen.has(found.id) ? "✓" : ""))
        .child(div().w(200).flex_none().truncate().font_medium().child(found.id))
        .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(found.path)));
    return v_flex().flex_1().min_h(0)
      .child(this.scroller(rows))
      .child(this.footer(t, "",
        this.button(t, "toggle", "Select", "space", () => this.toggle(this.choices[this.at].id)),
        this.button(t, "install", `Review ${this.chosen.size || 1}`, "enter", (cx) => this.install(cx), true)));
  }

  reviewed(t) {
    const { mods, shortcuts } = this.review;
    const colors = { "": t.dim, changed: t.working, added: t.done, deleted: t.blocked };
    const rows = this.lines().map((line, i) => {
      const row = this.row(t, `line-${i}`, i, (cx) => this.inspect(cx, line)).min_h(24);
      if (line.title) return row.text_size(14).font_semibold().child(line.title);
      return row.items_start().py(2).text_size(12).when(!line.path, (el) => el.cursor_default())
        .child(div().w(80).flex_none().text_color(line.path ? colors[line.label] : t.dim).child(line.label))
        .child(div().flex_1().min_w(0).text_color(line.path ? t.foreground : t.muted).child(line.path ?? line.text));
    });
    const runs = mods.some((mod) => mod.inspect);
    const keys = shortcuts.length;
    return v_flex().flex_1().min_h(0)
      .child(this.scroller(rows))
      .when(runs, (el) => el.child(div().flex_none().px(14).py(6).text_size(12).text_color(t.blocked).child("Mods run with your user permissions.")))
      .child(this.footer(t, this.keys ? "Once keys.json is edited, Herdr no longer adds its own new shortcuts to it." : "",
        keys > 0 && this.button(t, "keys", `${this.keys ? "✓ Adds" : "Add"} ${keys} shortcut${keys > 1 ? "s" : ""}`, "t", () => (this.keys = !this.keys)),
        this.button(t, "cancel", "Cancel", "esc", (cx) => this.cancel(cx)),
        this.command.name === "sync" && this.button(t, "skip", "Skip this", "n", (cx) => this.answer(cx, false)),
        this.button(t, "approve", "Approve", "y", (cx) => this.answer(cx, true), true)));
  }

  file(t) {
    const { code, cut, text } = this.preview;
    return v_flex().flex_1().min_h(0)
      .when(Boolean(cut), (el) => el.child(div().flex_none().px(14).py(6).text_color(t.blocked).child(`Only the first ${PREVIEW} characters are shown.`)))
      .child(code
        ? div().flex_1().min_h(0).child(Editor.new(code).size_full())
        : div().flex_1().p(14).text_color(t.muted).child(text));
  }
}
