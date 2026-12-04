# tmc

Snapshot your tmux workspace, see what has changed since, and put back only
the parts you want.

```
tmc  28 windows   ▌  18 waiting
saved:20260830T150700Z  (33m ago)   ~19 +3 -3
▾ projects  13w                                     │projects:1  cohome  4p
>  ?   1 cohome         4p ~ 12f17a65               │  4 panes, was 5
   ?   2 right-sizing   2p ~ c7e375b9               │  pane 4 command: ghx -> (shell)
   *   3 kite           2p ~ 58f63e71               │  claude waiting  12f17a65
   ?   4 firewall       2p ~ 0e5b5427               │
      —  binpack        2p -                        │─ output ──────────────────────────────────
                                                    │  cargo test
                                                    │     Compiling tmc v0.1.0
                                                    │  test result: ok. 166 passed
                                                    │  ❯

type to search   ↑/↓ move  ⏎ switch  tab/esc commands   ctrl-u clear   ctrl-c quit
```

Replaces `tmux.sh`, `twm` and the `tmux-fzf` plugin.

## Why

An hourly job had been writing workspace snapshots for months — 24 of them,
per session. They went unused, because there was no way to ask the only
question that matters: *what has changed since?* By the time you want a
restore point you have no idea which one to reach for.

`tmc` puts that comparison on screen. The left pane is the live server, the
right says why the selected window differs and shows what it is currently
running, and `r` restores only what you marked.

## Commands

| | |
|---|---|
| `tmc` | the TUI |
| `tmc ps` | explore the current window's process tree |
| `tmc save [name]` | write a restore point |
| `tmc load [point]` | bring one back |
| `tmc diff [point]` | what changed since |
| `tmc list` | the points on disk |
| `tmc doctor [point]` | check a point before you need it |
| `tmc autosave [--if-drifted]` | the periodic snapshot |
| `tmc layout [preset]` | lay the window out by what its panes are (prefix-Enter) |
| `tmc clipboard` | paste-buffer picker |
| `tmc grab [CMD…]` | links in sight from this window, picked and handed to `CMD` |
| `tmc copy-mode` | send a copy-mode command |
| `tmc snapshot` | render one frame as text |
| `tmc config` | the effective configuration |
| `tmc window send <w>… --to <session>` | move windows to a session (`x s`) |
| `tmc window merge <w>… --into <w>` | merge windows into one (`x m`) |

`--dry-run` on `save` and `load` shows what would happen and touches nothing.

`tmc ps` opens a live process tree for every pane in the window that
holds `$TMUX_PANE`. Outside tmux it
starts with the whole server. Use `--window projects:1`, `--pane %42`, or
`--server` to choose the initial scope. In the TUI, `w` cycles through
pane, window, and server scopes. Use `/` to search by PID or command,
`h` / `l` to fold and expand, and `?` for all keys.

The detail panel shows the selected process's command, parent PID, state,
age, threads, FDs, memory, and CPU utilization measured between refreshes.
`Tab` or `1`–`8` switches between Overview, Net, Files, Output, Streams,
Stack, Env, and Packets. Streams shows stdout/stderr destinations and reads
available tails. Env groups startup variables and masks secret values.
`S` samples the current process on macOS. `d` previews a host packet filter
and `y` starts capture using the caller's existing permissions. Leaving
the tab stops capture.
Use `--plain` for a one-shot text tree, or `--args` for text with full
command lines. Redirected output also uses the text tree.

`window send` and `window merge` are the TUI's `x s` and `x m` for scripts and
other front ends, with the targets given instead of marked: windows as `@id` or
`session:index`. `send` renumbers the sessions the windows left; `merge` joins
every pane of the windows into `--into` (which may be one of them), tiles when
more than one arrives, and the emptied windows close. Each prints what moved,
names every failure on stderr and exits non-zero if anything did not move.

`load` skips a session that is already running, since appending its windows to
a live one would silently double the workspace. `--force` closes it and
rebuilds instead — it prints what would be lost first and asks, so the answer
is informed; `--yes` skips the asking for scripts.

## Remote tmux

Windows on other machines — a warren or Coder workspace — are listed below
this server's, each host under its own `@ host` header:

```toml
[remote]
hosts = ["warren.default"]
```

A host is an ssh destination, so `~/.ssh/config` decides how it is reached.
Nothing needs installing over there: one `ssh host sh -c '…'` reads `tmux
list-panes`, `ps` and the last 50 lines of every window together, every 5 s,
over a compressed, multiplexed connection (`ControlMaster`, sockets in
`/tmp/tmc-<uid>`, kept for 4 h). A host that cannot be reached says why on its
header and keeps the windows from its last good read.

Even multiplexed, a round trip to a warren workspace takes 0.2–1.2 s, so the
popup never waits on one. The last good reading is kept in
`~/.cache/tmc/remote/<host>` (mode 0600 — it holds what the remote screens
showed) and listed before the first frame, its header saying how old it is,
until the live read replaces it. Moving over remote windows previews from that
reading too, without an ssh per row.

Remote rows can be searched (type the host name to list all of them),
previewed, and switched to; the window, pane and session commands do not
reach them, and restore points cover this machine only. `Enter` on a remote
window, or on a remote session for its current window:

- reuses the local window already connected to that host (a pane whose
  process tree holds an ssh naming it, such as `warren ssh default`): selects
  it here and moves the host's most recently used tmux client to the window;
- otherwise opens a new local window running `tmc attach`, which holds an
  `ssh -t host tmux new-session -A` for as long as the window lives.

Either way the local tmux hands its keys to the remote one, so the same
prefix works there: tmc presses the conf's own F12 (`send-keys -K`), the
nested-tmux toggle that sets `prefix None` and `key-table off`. F12 takes them
back, as it always has. A `tmc attach` window gives them back by itself when
its ssh ends: a detach, a dropped link, the far server gone. Without an F12
binding in both `root` and `off`, only `prefix` and `key-table` are set, and
an `off` table with nothing on F12 gets a bare F12 that turns the keys back
on, so a half-loaded conf cannot leave the window with no key at all. The
key table is a session option, so the other windows of that session are
silenced too, as with F12 by hand.

When the connection is lost, a `tmc attach` window recovers:

- a link that had been up and dropped reconnects by itself, three times, 1,
  2 and 4 s apart;
- otherwise it stops on what ssh said, and offers to reconnect or close. When
  the error names its fix — an expired warren sign-in says "run `warren
  login`" — Enter runs that command first, here, with this laptop's browser,
  then reconnects. Only a plain command the error quotes is offered, never
  run without the key.

A host whose last read failed says so on its header (`needs `warren login``
when that is the fix), and `Enter` on it skips asking the host for its clients
— that would hold the popup open for the whole ssh timeout — and goes to its
`tmc attach` window, or opens one.

A remote claude shows its `@cc_state`, but never counts as waiting: that also
needs an entry in this machine's notify queue.

## Grab

`tmc grab` lists every link you can see from a tmux window, not only URLs
printed as text, best first:

1. **chrome**: anchors on the active tab of each Chrome window, through
   tmux-chrome's bridge (`/tmp/tmux-chrome-bridge.sock`);
2. **tweb**: anchors on the window's tweb panes (`tweb eval`);
3. **nested**: for a pane running `warren ssh <ws>` or `ssh <host>`, the
   window each tmux client there shows, its scrollback and its tweb pages,
   over one ssh on the multiplexed connection the remote rows use;
4. **pane**: the window's own panes, 2000 lines back, OSC 8 hyperlinks with
   their text and bare http(s) URLs, newest first.

The picker opens at once and fills in as each source answers. A source that
fails is named on the top line and the rest stand. A URL seen twice keeps its
best place. Type to filter on the label, URL and source; `Tab` marks,
`Ctrl-a` marks everything shown, `Ctrl-o` opens the link, Enter takes the
marked links (or the one under the cursor). Labels from pages and remote
screens are stripped of escapes and control characters before they are drawn.

The chosen URLs go to the command after the options, as arguments, or one run
each with `--each`; with no command they are printed. With tmux-chrome, this
puts them in the window's tab group:

```tmux
bind-key g display-popup -w 80% -h 60% -E tmc grab --title "enter: add to this window's tab group" --each tmux-chrome add
```

The page-link script is tmux-chrome's `extension/page_links.js`, the one copy,
found beside the `tmux-chrome` on `PATH`. Without it the tweb sources are
skipped.

## Layouts

`next-layout` cycles tmux's five layouts in a fixed order and knows nothing
of the panes, so two claude sessions and a browser land wherever their
indexes put them. `tmc layout` gives each pane a kind — `claude`, `web`
(tweb), `editor`, `shell`, or its program — keeps panes of a kind together,
and lets the pane that is the only one of its kind take the big cell.

| preset | |
|---|---|
| `spotlight` | the one-of-a-kind pane big on the right, the rest grouped left |
| `focus` | the active pane big on the left, the rest grouped right |
| `grid` | every pane in an even grid, kinds kept together |
| `columns` | a column per kind, its panes stacked |
| `rows` | a row per kind, its panes side by side |
| `side-by-side` | all panes in one row, kinds kept together |

With no preset it opens a picker: type to narrow (fuzzy, on the name and the
blurb), and the right side draws the window as the highlighted preset would
leave it, each box titled by its pane's kind. `Enter` applies, `Esc` leaves
the window alone. `--window` names another window, `--list` prints the
presets, and `--dry-run` prints each pane's kind and the layout instead of
applying it.

The kind comes from the pane's command line, as restore reads it: a token
`claude` (so `ccproxy claude …` counts), a program starting `tweb`, an editor.
A pane's own `@cc_pane_session` marks claude only when its command says
nothing; the window's `@cc_session` is shared by every pane, the browser
included, so it is not used.

A lone shell is never the spotlight; with nothing one of a kind, the active
pane is. Needs tmux 3.8: the layout goes over as JSON whose leaves name a
`pane_index`, which puts every pane in its cell in one `select-layout`.

## Autorun

Restore types each pane's command at its prompt and stops there: bringing a
workspace back should not start 30 processes unasked, and a line sitting at a
prompt is undone with `ctrl-c`.

But a few commands are the reason you restored at all. A `claude` pane you
still have to start by hand is a pane you have not recovered yet — and it is
the one that carries a `--resume <id>` you did not type and cannot retype.
So which commands run is a per-pattern choice, in
`~/.config/tmc/config.toml`:

```toml
[restore]
autorun = ["claude", "nvim *", "htop"]
```

`claude` is the default; everything else is typed and left. An explicit
`autorun = []` turns it off entirely. `tmc config` prints what is in force,
which is otherwise only observable by restoring and watching what starts.

Two spellings, because they answer different questions:

- **a plain word** matches any *token* of the command line. The program is
  rarely the interesting word — `claude` has to find `ccproxy claude
  --intercept=mitm`, and a substring match would also find `echo claudette`.
- **`*` or `?`** makes it a glob over the whole line, for when the token is
  not the unit you want: `nvim *`, `cargo watch*`, `*--resume*`.

Patterns see the *restored* line, `--resume` included. Per run, `--autorun
<pattern>` replaces the list and `--no-autorun` empties it; `--dry-run`
counts the two kinds separately, since only one of them is irreversible.

## Keys

It opens on the search line. Summoning a popup is already the decision to go
somewhere, so type — `bnp` reaches `binpack`. `Tab` or `Esc` steps out to the
tree while keeping the query as a filter; `tmc --browse` starts there instead.
At the tree, a letter that is not one of its commands (`t`, `b`, `d`, a digit…)
starts the search with itself; `/` starts it for the rest.

The cursor starts on the window it was summoned from, so the panel opens
describing where you already are rather than some other session's first
window.

`Esc` pops one level each press: a destination filter, then a pending pane
move or the `x` menu, then the search line, then the app. Pressing it twice
from where the TUI opens leaves.

**Searching**

| | |
|---|---|
| any letter | narrow the list |
| `↑`/`↓`, `Ctrl-j`/`Ctrl-k`, `Ctrl-n`/`Ctrl-p` | move |
| `Enter` | switch to the window and exit |
| `Tab`, `Esc` | keep the filter, return to normal/tree mode |
| `Ctrl-u` | clear the query |

**Tree**

| | |
|---|---|
| `/`, or a letter no key below claims | back to searching |
| `j`/`k`, arrows | move |
| `g`/`G` | first / last |
| `Enter` | switch to the window and exit |
| `n` | next window waiting on you |
| `space` | mark the window — or, on a pane row, the pane; on a session header, the session |
| `a` / `c` | mark everything changed / clear |
| `r` | restore marked sessions and windows (or, with none marked, the missing windows) |
| `s` | save a point now |
| `p` / `P` | next / previous restore point |
| `l` / `h` | expand a window to its panes / collapse |
| `x` | the session, window and pane menu, below |
| `R` | re-read tmux now |
| `o` | open the first link in the output on screen |
| `?` | every key, in every mode |
| `q`, `Esc`, `Ctrl-C` | quit |

The hint row, the `x` menu, `?` and the key dispatch are all read off one
table (`src/ui/keys.rs`), so a key cannot be advertised and not answer, or
answer and not be listed.

**Mouse** augments the same model; every action remains reachable by keyboard.

| gesture | where | action |
|---|---|---|
| left click | header | focus search |
| left click | tree | select a session, window or pane |
| right / middle click | tree | select and toggle its mark |
| wheel | tree | move three rows; in destination mode, visit valid windows |
| wheel | detail | scroll captured output |
| click | `x` menu | run that row, or show why it is disabled |
| wheel / outside click | `?` help | scroll / close |
| left click | clipboard | select without pasting |
| middle / right click | clipboard | select and paste |

**Links.** A URL in the output preview is an OSC 8 hyperlink carrying the
whole URL, even where the panel cuts the line, so cmd/ctrl+click opens it
(never a plain click). `o` opens the first one on screen and says how many
there were; in the clipboard picker, where letters type, it is `Ctrl-o` and
reads the whole buffer. Only http(s) URLs are linked or opened, and over SSH
nothing is opened, since the browser would start on the remote host. Behind
tmux, links need `set -as terminal-features '*:hyperlinks'` (tmux 3.4+).

Reloads, previews and every command that changes tmux run off the input
thread. Navigation and `Esc` keep answering while a restore brings windows up;
another tmux-changing command waits until it finishes, and leaving waits for it
too rather than cutting it off halfway.

**Remembered between runs.** Expanded windows, the restore point being
compared against and the tree | detail split are kept in
`$XDG_STATE_HOME/tmc/ui.json` (`~/.local/state/tmc/ui.json` by default) and
put back on the next open. The query is not: a popup opened on last time's
matches had to be cleared before the search it was opened for.

**Status line.** Messages carry a level, drawn as a prefix and a colour
(`i` / `✓` / `!` / `✗`, or `info:` `ok:` `warn:` `error:` in ASCII). Info and
success clear themselves after 4 seconds; warnings and errors stay until a key.

**Terminal.** `NO_COLOR` drops every colour but keeps bold and reverse video.
`TMC_ASCII=1` (or a non-UTF-8 locale) draws with ASCII only; a CJK locale keeps
Unicode but cuts with `~` and names arrow keys in words, since `…` and the
arrows draw two cells there. If one pane panics while drawing, it shows a
one-line notice and the rest keeps working; the panic goes to `tmc.log` next to
`ui.json`.

**`x` — rearranging tmux**

Everything that creates, moves or closes a session, window or pane lives
behind `x`, and pressing it shows what is on offer:

```
╭ x  local:14  tmc ──────────────────────────────────╮
│ b:break out                needs a pane; l expands │
│ j:join into a window       needs a pane; l expands │
│ m:merge windows           needs two or more marked │
│ s:send to a session               no other session │
│ k:close                                   1 window │
│ n:new session                          type a name │
│ d:close session                          1 session │
│                                                    │
│ esc cancel                                         │
╰────────────────────────────────────────────────────╯
```

| | |
|---|---|
| `x b` | break the selected panes out, each into its own window |
| `x j` | join the selected panes into a window you pick |
| `x m` | merge the marked windows into the one under the cursor (else the first marked) |
| `x s` | send the selected windows to another session — with three or more, pick which with `j`/`k` and `Enter` |
| `x k`, `x x` | close the selected windows |
| `x n` | create a session: type its name, `Enter` creates it, `Esc` cancels |
| `x d` | close the selected sessions — the marked ones, or the cursor's |

The title names what the commands would act on — the marked windows and panes,
or the row under the cursor when nothing is marked. The right column says what
each one would do with that, or what it is missing, and a greyed row says the
same thing if you press it anyway. Any other key closes the menu and does
nothing.

These were five top-level letters until they were not: they are the least
used keys in the app and had taken the most memorable ones — `x` meant kill,
and `m` and `M` meant two moves with nothing in common. Nothing is polled while
the menu is up, so what it says it will act on is still true when the key lands.

**Choosing a destination** (after `x j` or `x m`)

| | |
|---|---|
| `j`/`k`, arrows | move among live windows |
| `/` | narrow them by typing; `Esc` closes the filter |
| `Enter` | confirm |
| `Esc` | cancel the move |

**Sessions**

Session headers are rows like any other. `Enter` on one switches to the
session, `space` marks it, and the panel says what it holds — how many
windows are running and how many exist only in the restore point.

`x n` starts the new session in the directory of the row under the cursor,
which is usually the project it is for, and puts the cursor on it rather
than switching: `Enter` is one key away. A name with `:` or `.` is refused,
since tmux would rewrite it and those are what target syntax splits on.

`x d` acts on the marked sessions, or the one the cursor is in — from its
header, a window or a pane. It does not ask, for the reason `x k` does not:
a session the point holds comes back with `r`, and the status says whether
that is so. Its mark stays on a closed session that the point holds, so `r`
straight after brings exactly that back. Closing every session is refused:
tmux exits with its last one, and the popup with it. The session the popup
was opened from goes last, after the client is switched off it.

## Marks are a selection, not a queue

`space` marks whatever is under the cursor, and the next command decides what
that meant: `r` restores the marked sessions and windows, `x m` merges them, `x s` sends
them to the other session, `x k` closes them, and with panes marked instead,
`x b` breaks them out and `x j` moves them. Only the marks a command consumed
are dropped, so windows staged for `r` survive a pane move made on the way.

With nothing marked, the pane and window commands act on the cursor — the
one-window case stays one keystroke.

`r` brings back only what the server does not have. A marked session stands
for every one of its windows that exists only in the point — the whole
session, when it is not running — so several sessions come back in one
press. The windows go into a running session alongside what is already
there; a marked window that is still running is left alone and counted in
the status, since recreating it would double it. One session failing does
not stop the others.

Marking a pane requires expanding its window (`l`), which is also what makes
the selection honest: `break-pane` and `join-pane` take a pane, and a window
target makes tmux use whichever pane it considers active rather than the one
you were looking at.

`x m` is the one command tmux has no verb for. Merging is every pane of the
marked windows joined into the one you keep, which the sources then close
themselves over, having nothing left. The window kept is the marked one under
the cursor, or the first marked one when the cursor is elsewhere — there is no
second step to pick it.

Panes arriving one at a time each split whatever pane was active, so a merge
of more than one is tiled at the end. A single pane leaves a hand-made layout
alone; when tmux runs out of room mid-move, tiling is what makes room.

## State

Windows carry two independent marks. Both are punctuation rather than colour
alone, so the tree reads under `NO_COLOR` and in monochrome.

| glyph | |
|---|---|
| `?` | waiting on you |
| `*` | working |
| `+` | done, output unread |
| `.` | running claude, no state published |

| marker | |
|---|---|
| `~` | changed since the restore point |
| `+` | live only — created since |
| `-` | in the point only — gone from the server |

Claude state is not inferred: `~/.claude/hooks/cc_state.py` publishes it into
the `@cc_state` window option, and `notify.py` records *why* a session is
blocked. A window shows as waiting only when both agree, so a stale state
cannot claim someone is holding it up.

Both are hook output, and hooks miss in both directions, so the process table
is the tiebreaker. A published state with no claude running behind it is a
leftover — nothing retires `@cc_state` when a session is killed or lost to a
reboot, and windows were found still advertising `waiting` 35 hours on — so it
is dropped rather than shown. The reverse, a claude with no state, gets `.`:
it is alive, and how it is doing is simply not known.

## Restore points

```
~/.config/tmux/layouts/
  <name>/<session>.json              a point you named
  autosave/<session>/<stamp>.json    the periodic ones
```

An autosave point is the set of files sharing one timestamp across every
session — a workspace is captured as a whole, so a `dashboard` + `projects`
pair comes back as it was at one moment.

The format is the one `tmux.sh` wrote, so every snapshot already on disk still
loads. Three fields are new and optional:

- **`pane_id`** — the join key for diffing. Resets when the tmux server does.
- **`shell_only`** — whether an empty command is correct. 16 of 56 panes here
  legitimately hold nothing but a shell; without this flag `doctor` cannot
  tell those apart from a command that was lost.
- **`session_confidence`** — `exact` or `ambiguous`. See below.

## Two things it will not pretend to know

**Which Claude session a pane holds.** `cc_state.py` publishes the id as a
*window* option, and tmux has no pane-scoped user options — `set-window-option
-p` is rejected, and `set-option -p` is denied by the pane guard. A claude
process exposes no session id through its cwd, environment or open files. So
when a window runs several claudes, the id names *a* session in that window
and not necessarily that pane's. `tmc` records which case it is and shows it,
rather than guessing and resuming the wrong conversation silently.

**Which pane you meant.** `break-pane` and `join-pane` take a pane, and a
window target makes tmux use whichever pane it considers active — not the one
you were looking at. `l` expands a window to its panes, each addressed by
`%id`, and the preview follows the selection so three identical `ccproxy
claude` rows can still be told apart.

**Whether panes match after a tmux restart.** `pane_id` is exact within one
server lifetime and meaningless across a restart — which is precisely when a
restore point matters most. The diff falls back to the pane index, then to
position.

## Speed

`save` takes 0.25s here against `tmux.sh`'s 10.25s, on 2 sessions / 26 windows
/ 61 panes. The difference is not optimization, it is not forking: three
execs — one `list-panes`, two `ps` — against a subshell per window and around
seven processes per pane. (On macOS it is now one exec: the process table is
read from the kernel, below.)

That changes what autosave can be. `--if-drifted` compares before writing, so
a tmux hook can fire it on every window change instead of a timer:

```tmux
set-hook -g after-new-window 'run -b "tmc autosave --if-drifted"'
set-hook -g after-kill-pane  'run -b "tmc autosave --if-drifted"'
```

The TUI paints its first frame about 12 ms after it starts and fills the tree
about 30 ms later. Three things stood in front of that, and none were tmc's
drawing: a `git describe` for the stale-binary banner (now run after the tree
is in), a `tmux display-message` for the summoning window (now read off the
`list-panes` the tree needs anyway), and the two `ps` runs (on macOS the table
now comes from one `sysctl` and the user's own argument blocks, ~7 ms against
~80 ms). What remains is mostly the one `tmux list-panes`.

Bind the popup with the command as separate words — `display-popup -E tmc
--search`, not `display-popup -E "tmc"`. tmux runs a single word through
`default-shell -c`, and fish starting up took longer than all of the above.

## Scope

`tmc` is workspace structure. Process detail — what is running, its sockets,
its stack — belongs to [`tpx`](../tpx), which shares no code but the same
collection approach. Chrome tab groups stay in `tmux-chrome`; `tmc` calls it.

## Install

```sh
make install     # fmt, clippy, tests, then -> ~/.local/bin/tmc
```

```tmux
# Separate words, not one quoted string: see Speed.
bind-key w display-popup -w 80% -h 80% -E tmc --search
bind-key F display-popup -w 70% -h 60% -E tmc clipboard
```

## Development

```sh
make check       # fmt + clippy + test
tmc snapshot --width 100 --height 24
```

Search is fuzzy everywhere — the tree and the buffer picker share one matcher.
With 27 windows and 100 paste buffers, a picker that wants the exact letters
in order is a filter, not a search. Smart case: a lowercase query ignores
case, an uppercase one means it.

`snapshot --tree` renders the tree instead of the opening search line, and
`--menu` draws the `x` menu over it.

`snapshot` renders one frame without an interactive terminal, which is how the
layout is reviewed. It has already caught a real bug: every window rendering
as removed, because a session had been renamed and the diff paired sessions by
name alone.
