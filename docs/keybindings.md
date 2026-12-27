# Keyboard Reference

This document is the keyboard contract for the current TUI. The footer is a
width-aware summary, not a separate binding system. Help rows and footer rows
come from the same shortcut catalog, while executable behavior remains in the
input mapper and editor.

The built-in configuration selects this complete contract with
`keybindings.preset = "vim"` in [`config/default.toml`](../config/default.toml).
The current release supports the Vim preset as a whole. Application-level
commands in the grouped keybinding tables can be overridden, while the editor's
core Vim/modalkit bindings remain fixed. These grouped tables accept single key
events or space-separated key sequences. They are organized as `global`,
`leader`, `panes`, `explorer`, `results`, `editor`, and `overlays` according to
the active panel. `keybindings.sequence_timeout_ms`
configures the timeout for ordinary adjacent-key sequences used by this preset.
Space/Leader menus do not expire while idle.

Pane commands accept configurable modifier chords and key sequences. Modifier
aliases include `Cmd`/`Command`/`Super`, `Ctrl`/`Control`, `Alt`/`Option`,
`Shift`, `Meta`, and `Hyper`; join one chord with `+` or `-`, and separate
sequence steps with spaces. For example:

```toml
[keybindings.panes]
focus-pane-left = ["Cmd+Ctrl+h", "Ctrl-w h"]
focus-pane-down = ["Alt+j"]
```

For Kitty cross-pane focus, opt in to the smart pane commands separately. The
default preset leaves these commands unbound so existing users are not changed:

```toml
[keybindings.panes]
smart-focus-pane-left = ["Cmd+Ctrl+h"]
smart-focus-pane-down = ["Cmd+Ctrl+j"]
smart-focus-pane-up = ["Cmd+Ctrl+k"]
smart-focus-pane-right = ["Cmd+Ctrl+l"]
```

These commands focus a visible LazyDB pane first. At a LazyDB edge they ask
Kitty to focus the neighboring Kitty window. They require Kitty mappings for
`IS_LAZYDB`; see the Kitty integration guide. The existing `Ctrl-w` pane
commands and pane-resize behavior are unchanged.

Smart pane resizing is opt-in as well. It moves the visible LazyDB divider in
the requested direction first and asks Kitty to resize the current Kitty
window only when that divider is unavailable or already at its limit:

```toml
[keybindings.panes]
smart-resize-pane-left = ["Cmd+Ctrl+Shift+h"]
smart-resize-pane-down = ["Cmd+Ctrl+Shift+j"]
smart-resize-pane-up = ["Cmd+Ctrl+Shift+k"]
smart-resize-pane-right = ["Cmd+Ctrl+Shift+l"]
```

An override replaces that command's built-in bindings. Use an empty list to
disable it, or include the default sequence explicitly to retain both. The
`h`/`l` bindings move the Explorer/main divider left/right; in the SQL editor
`k`/`j` move the editor/results divider up/down. A partial final step is
clamped to the available space, and a divider that cannot move falls back to
Kitty. The visible Redis Keys/Preview divider takes priority for Redis pane
resizing. The
configurable pane actions are focus left/down/up/right, maximize/restore, and
reset pane sizes. Ordinary character sequences are handled in navigation modes;
modified pane chords can also be used while editing SQL text. In Insert/Replace,
`Ctrl-w` remains the editor's delete-previous-word command and Space remains
text input. Terminals must forward Command as a Super key event; a valid
configuration cannot make a terminal deliver a key combination it intercepts.

The navigation commands for Explorer and SQL Results are also configurable.
Their default `j/k/h/l` bindings are scoped to their respective context, so
the same key can safely mean different movements in different views.

The configurable Leader commands currently include `Space b` (Dashboard),
`Space c` (Explorer), `Space s` (console manager), `Space r/R` (run the current
statement or complete buffer), `Space d` (execution target selector), and
`Space D` (active workspace database selector).

`F6` is also a global console-manager shortcut and works while no connection or
Console tab is active.

## Kitty synchronized maximize

`smart-toggle-pane-maximized` is an opt-in single-chord shortcut. Unlike
`toggle-pane-maximized` (`Ctrl-w f`), it synchronizes Kitty and LazyDB to an
explicit target state: multiple Kitty panes enter stack layout and maximize the
focused LazyDB pane, or leave stack for the previous layout and restore LazyDB.
The owning tab is selected by `KITTY_WINDOW_ID`, including when LazyDB runs in
a Kitty overlay. Overlays sharing one layout group count as one pane.

With only one Kitty pane, or outside Kitty, the command toggles LazyDB locally.
While a LazyDB overlay or Omni is open, the shortcut is consumed without
changing either layout. Key repeats are ignored. A remote-control failure
shows a notification and preserves LazyDB's maximize state.

Add to the existing `[keybindings.panes]` table in `settings.toml`:

```toml
[keybindings.panes]
smart-toggle-pane-maximized = ["Ctrl+Alt+F12"]
```

Configure Kitty (merge with any existing remote-control/layout settings):

```conf
allow_remote_control yes
listen_on unix:/tmp/kitty
enabled_layouts splits,stack
map --when-focus-on var:IS_LAZYDB cmd+shift+f send_key ctrl+alt+f12
map --when-focus-on var:IS_LAZYDB cmd+ctrl+f send_key ctrl+alt+f12
```

Both physical shortcuts send the same dedicated chord to LazyDB. Conditional
mappings preserve other applications' mappings. `kitten` must be available on
PATH, and `KITTY_LISTEN_ON` and `KITTY_WINDOW_ID` must be inherited by LazyDB.
Restart LazyDB after changing its settings and reload Kitty's configuration.

## Connection profile form

The connection URL field is parsed automatically after URL content stops
changing briefly (currently 300ms). Typing, pasting, deleting, undo, and redo
schedule the same trailing parse; cursor movement alone does not. Automatic
parsing updates the structured connection fields without changing the URL
editor contents or its cursor.

`Enter` activates **Save & Connect** unless **Test** or **Cancel** has focus.
Saving and testing parse the latest URL immediately, even during the 300ms
delay. An invalid URL keeps focus in the URL field and leaves the previous
connection fields intact. Correct it before trying again. `Ctrl-t` tests the
connection without saving. `Esc` closes the form.

The header shows the current driver, environment, and read-only or read-write
access. For drivers that support SSH, use `Space` on **SSH tunnel** to show
or hide the tunnel fields. Editing an existing tunnel shows its settings.
Turning it off keeps the values in the draft until you close the form.
Saving while it is off removes the tunnel from the saved profile.

In the SQL Editor, the target and transaction status shown on the editor's
top-right border are also mouse controls. Clicking the target opens the same
execution-target selector as `Space d`; clicking a valid target row confirms it
immediately, just like selecting it and pressing `Enter`. The selector contains
the profile default and currently loaded catalog targets when the target's
connection is online. In **Bind only** mode, selecting a target changes the
Console binding without connecting or executing SQL. When an unbound Console
opens the selector from a run command, **Bind and run** shows the execution
scope. Selecting a target continues that run, including any required safety
review. Choosing `No connection` cancels the pending run and keeps the Console
available for offline editing and formatting.
Selecting an already-online current target is a no-op.
`Space D` and the workspace header database name select the active connection
database without rebinding existing Console or Relation tabs; `Space d` remains
the per-Console target selector.

When the current SQL Editor transaction is idle, clicking the transaction status
toggles between `Auto` and `Manual` if the bound driver supports manual transactions.
Binding a draft to an auto-commit-only target such as ClickHouse resets its mode
to `Auto`. With an active, aborted, or
unknown-outcome transaction, the transaction menu remains available so the
existing resolution and confirmation flow can enforce its safety restrictions.
Running queries and in-progress transaction operations never bypass those
restrictions. Inside either selector, arrow keys or `j/k` move without applying
the choice, `Enter` confirms the selected valid row, a valid mouse click confirms
immediately, and `Esc` cancels. Disabled rows cannot be activated. Transaction
confirmation buttons are also clickable; clicking outside a safety confirmation
does not confirm it.

## Conventions

`Ctrl-x` means hold Control while pressing `x`; `Shift-F5` means hold Shift
while pressing F5. Ordinary adjacent-key sequences have a configurable 750 ms
timeout. A prefix that expires is discarded. Space/Leader menus, including the
editor's `Space t` transaction submenu and `\` Leader alias, remain visible
until a command executes, `Esc` or `Ctrl-c` cancels, or the input context changes.
Use `Up`/`Down` to select a menu command and `Enter` to execute it. Changing
pane, editor mode, tab, or overlay cancels the menu. Mouse interaction, paste,
terminal resize, and terminal focus changes also cancel it. Cancellation clears
both the hint and the editor's pending Leader binding.
A numeric count is displayed while it is being entered;
after `Ctrl-w`, it applies to pane resize operations.

The application Leader is used by Explorer and Results, but not by the SQL
Editor. In the SQL Editor, Normal and Visual Space bindings are handled by the
editor's modalkit `EditorLeader` binding and are forwarded through `EditorKey`;
they are not application Leader commands. Consequently, `Space c` is valid in
Explorer/Results, but it is not a way to focus Explorer from the SQL Editor;
use `Ctrl-w h` there instead. The editor also accepts `\` as an EditorLeader
prefix. Editor Insert Space remains text/completion input. A footer item can be
display-only when the underlying mapper has no direct action for that
presentation.

## Overlay action and help rows

Interactive overlays use three visual layers when applicable:

1. Context actions are placed beside the content they mutate.
2. Window actions such as Cancel, Review SQL, Save, or Apply stay in a stable
   bottom action row.
3. Keyboard help is rendered in a separate low-emphasis row. Keys are shown in
   bold normal text and descriptions use muted text.

The help row is contextual. For example, Table Editor General and Columns
focus use `Enter` for SQL preview, while a focused action uses `Enter` to
activate. Text fields keep their editing/navigation behavior. `Tab` and
`Shift+Tab` are listed separately where both directions are available; a
combined display string must not imply that one click executes both directions.

The table editor renders a row-scoped delete or restore icon at the end of each
column row. Clicking the icon acts on that row's stable identity; it does not
require the row to be selected first. Existing rows become muted when removed
and can be restored from the same position. `dd` and `r` remain the keyboard
operations for the selected row. `Add Column` opens column details. For new
SQLite and DuckDB tables, the same row offers `Add PK`, `Add UNIQUE`, `Add CHECK`,
and `Add FK`. `Review SQL` and `Cancel` act on the entire table. The change
summary reports `No changes` or the pending count and uses the success, action,
and error colors for added, modified, and removed columns.

## Result Pagination

SQL Result Set and Relation Data share the same database-backed paginator. The
following commands load data pages, rather than scrolling within the rows that
are already loaded:

| Keys | Behavior |
| --- | --- |
| `PageUp` | Load the previous data page |
| `PageDown` | Load the next data page |
| `Ctrl-Home` | Load the first data page |
| `Ctrl-End` | Load the last data page; this may run a total-count query |
| `P` | Open the page-size selector and return to the first page |

These commands are active only when the SQL Result Set or Relation Data grid is
focused. They can be remapped under `[keybindings.results]` with
`first-page`, `previous-page`, `next-page`, `last-page`, and `page-size`.
`Ctrl-f`/`Ctrl-b` and `Ctrl-d`/`Ctrl-u` remain viewport scrolling commands, and
`gg`/`G` select the first or last row of the current data page. Pagination is
disabled while a page request is running, when no usable result exists, and for
Relation Data while edits or transaction restrictions are pending.

## Global

The footer shows the next actions for the focused pane. For example, a grid
with local edits puts review and undo first. If a query finishes just before
you click its cancel hint, the click is ignored.
Use `F1` for the full list and `F2` for commands and objects. The footer
and workspace shortcuts follow your configured bindings.

On first launch, press `Enter` in the empty Explorer to add a connection,
or `Tab` to write SQL offline. With saved profiles, select a connection and
press `Enter`. After closing the last tab, use `F2` to find a table or
`F6` to open a console.

| Keys | Behavior |
| --- | --- |
| `F1` | Open contextual Help |
| `F2` | Open the global Omni action and object switcher; from Help, switch to Omni |
| `F6` | Open the SQL console manager |
| `F7` | Open SQL execution history |
| `F8` | Open notification history |
| `F9` | Open the Update Center |
| `?` | Open Help outside Editor search/input states |
| `Ctrl-c` | Cancel the active running SQL query; otherwise quit globally. Manual queries require confirmation and rollback. |
| `Ctrl-Shift-s` | Release mouse capture for terminal-native text selection; press `Esc` to return |
| `Tab` / `Shift-Tab` | Move focus between workspace panes where applicable |
| `Ctrl-PageUp` / `Ctrl-PageDown` | Previous/next workspace tab |
| `Q` | Quit from Editor Normal mode |

To start an unbound temporary SQL console, use `F2` → `>New Temporary SQL Console`
or `F6` then `t`. Press `Space d` to select a target. TEMP tabs have no
autosave or history. Closing a nonempty TEMP tab or quitting opens one
review for the affected drafts. Press `Esc` or `Enter` to cancel, `d` to
discard, or `s` to preview ordinary unbound copies and `Enter` to save them.
Copies include only the SQL text.

In `F7`, `Ctrl-d` previews [SQL history cleanup](configuration.md#sql-history-and-temporary-drafts)
across all connections. Press `Esc` or `Enter` to cancel or `d` to confirm.
`F2` → `>Review SQL History Cleanup` opens the same review. Metadata-only
entries show execution information and have no text to copy, reopen or save.

With a matching lazydb.nvim on Unix, `:LazyDBSend` opens a new unbound TEMP
draft in the current tab's running LazyDB session. The F6 list shows the
source filename without its directory. Sending never launches a
session, changes the original editor or runs SQL. Use `Space d` to select a
target before running. Check F6 after an interrupted delivery.

### Reusing execution history

`F7` starts with all connections. The list shows the saved profile name when
space permits. Details include the current profile name and driver alongside
the database recorded at execution. Profiles with identical names have short
IDs. A missing profile stays identifiable by its ID.

| In the history list | Action |
| --- | --- |
| `Ctrl-p` | Switch between all connections and the source tab's connection, or the highlighted connection when opening from Explorer. With no source connection, use the selected history row. |
| `/` | Search literally, including `%`, `_` and backslashes. Press `Enter` to return to the filtered list. |
| `f` / `t` | Cycle through execution statuses or transaction outcomes. |
| `Ctrl-u` | Reset all history filters and the search text. |
| `PgDn` | Load the next page with the same filters when more matches are available. |

Click the scope, search field, filters or footer shortcuts for the same actions.
Changing scope reads local history only. Cleanup still covers all connections.

The list groups loaded count and page statements that share an operation, target and original
SQL. Running the same SQL again creates a separate entry. Press `Tab` or
click `[+]` to see individual steps. Press `Tab` again to collapse them.

On a group, `y`, `Ctrl-o` and `Ctrl-b` use the original SQL. On a step, they
use the statement that actually ran, including any pagination or count wrapper.
Press `Enter` to inspect details and `Esc` to return to the same row.
Closing the history list with `Esc` restores the pane you came from.
`Ctrl-o` works in both the list and details. It opens the selected SQL in a
new, disconnected draft. When details show the latest execution of a group,
the draft uses the original SQL. Expand the group to reuse a specific step.
This leaves the current editor intact and never runs the statement. Plain `o` still
starts a search. MongoDB history exposes only a command summary. MongoDB
and REST entries cannot open as SQL drafts.

Press `Ctrl-b` on the history list or use `F2` → `>Save SQL as Favorite`
in a SQL editor. `Tab` switches between personal and project files.
Review the preview before saving. SQL literals are included in the file.
Use `F2` → `#` to [search locally and open a disconnected copy](omni-bar.md#sql-favorites).

Each count and page keeps its own duration and outcome. SQL failures
record an error category when available. Raw driver messages stay out
of history. If the history database cannot open, the editor and draft
saving remain available. Reopen `F7` or press `r` on the error screen to
retry. Queries executed during the outage are never queued for backfill.

Help opened from any right-hand workspace pane includes tab switching, reordering,
and closing shortcuts, including editor input modes, Redis views, dashboards, and
relation views. Configurable tab shortcuts display their current bindings.
Explorer Help does not list tab switching or reordering.

In Redis Keys, `gt` / `gT` and `]t` / `[t` switch workspace tabs using the
configured next/previous-tab bindings. `Tab` / `Shift-Tab` cycle pane focus
between Explorer, Keys, and Value. While editing a Keys search, printable tab
sequence keys remain search text.

## Schema Owner Picker

When the New Schema Owner field has loaded PostgreSQL roles, the contextual
owner picker opens on `Enter`, on typing, and whenever the Owner field takes
focus through `Tab`, `Shift-Tab`, or a mouse click. These keys are handled by
the catalog editor and are not global configurable bindings.

| Keys | Behavior |
| --- | --- |
| `↑` / `↓` | Move through filtered owner roles |
| Typing / `Backspace` / `Ctrl-w` / `Ctrl-u` | Edit the owner-role filter |
| `Enter` | Choose the highlighted selectable role |
| `Esc` | Close the owner picker without closing the editor |
| `Tab` | Close picker and move to Comment |
| `Shift-Tab` | Close picker and move to Name |

Choosing a role closes the list and keeps focus on the Owner field. Every key the
picker does not own falls through to the catalog editor form, so Owner still
answers `Tab` / `Shift-Tab` field navigation, `Enter` to reopen the role list,
and `Esc` to cancel the editor. Moving focus off the Owner row releases the list
as well, and the list header echoes the active filter plus any message about a
role this session cannot assume.

## Pane Navigation and Resize

`Ctrl-w` is an application pane prefix outside Editor Insert/Replace and outside
editor-owned binding states. Candidates depend on the current layout.

| Context | Valid directions |
| --- | --- |
| SQL Explorer | `l` to Editor |
| SQL Editor | `h` to Explorer, `j` to Results |
| SQL Results | `h` to Explorer, `k` to Editor |
| Relation Explorer | `l` to Results |
| Relation Data, DDL, or Busy | `h` to Explorer |

`Ctrl-w +`, `Ctrl-w -`, `Ctrl-w >`, and `Ctrl-w <` resize the corresponding
focused split. `Ctrl-w =` restores default pane sizes. Unsupported directions
are not advertised. Counts are accepted before `Ctrl-w`, for example
`10 Ctrl-w +`.

`Ctrl-w Ctrl-w` cycles clockwise through panes that exist in the active layout.
SQL uses `Explorer -> Editor -> Results -> Explorer`; Relation and Dashboard
use `Explorer -> Results -> Explorer`.

## Prefixes

The catalog records prefixes explicitly; this reference does not infer them
from display strings.

| Prefix | Continuations |
| --- | --- |
| Application `Space` (Explorer/Results) | `c`, `n`, `s`, `r`, `R`, `d`, `q`, `x`, `e`, and `Y` when grid navigation is active; run actions require an active SQL console |
| Editor `Space` or `\` (`EditorLeader`) | `f`, `y`, `Y`, `d`, `?`, plus editor-owned `r`, `R`, `n`, `s`, `q`, `x`, `e`, and `t` transaction sequences |
| `Ctrl-w` (pane prefix) | `h/j/k/l` direction, `Ctrl-w` clockwise focus cycle, `f` maximize, `=`, and pane resize operators |
| `g` | `g` first item, `t`/`T` next/previous tab |
| `z` in Explorer | `z`/`t`/`b` middle/top/bottom alignment |
| `z` in grid | `z`/`t`/`b` middle/top/bottom row alignment |
| `[` / `]` | `t` previous/next tab aliases |
| Relation `d` | `d` delete current row |
| Relation `y` | `y` yank current row |
| Record View `g` | `g` first field |

## Explorer

Explorer navigation and catalog actions are context-sensitive. The same key can
have a different meaning in a grid, editor, or overlay; use `F1`/`?` to see the
currently available subset. Catalog create/edit actions are capability-aware
and are omitted when the connected driver or selected object does not support
them.

## Database Dashboard

Open the connection dashboard with `Space b` from Explorer or Results. The
dashboard is read-only in the current release and does not issue cancel or
terminate commands.

| Keys | Behavior |
| --- | --- |
| `Space b` | Open or focus the connection dashboard |
| `1` / `2` / `3` | Overview / Processes / Charts |
| `r` | Refresh metrics and the visible process list |
| `p` | Pause or resume dashboard polling |
| Printable text / `Backspace` / `Ctrl-U` on Processes | Filter visible processes |

The process list is bounded and may be incomplete when database privileges do
not expose every session. Filtering applies to the bounded visible snapshot.
The dashboard shows the last metric sample in local time and whether polling
is paused. A failed refresh keeps the previous timestamp. Click the status
for the full timestamp and any driver errors. The process list reports its
own visibility separately from the metrics.

| Keys | Behavior |
| --- | --- |
| `j/k`, Up/Down | Move selection |
| `gg`, `Home` | First visible node |
| `G`, `End` | Last visible node |
| `H/M/L` | Top/middle/bottom visible node |
| `Ctrl-f/Ctrl-b` | Page down/up |
| `Ctrl-d/Ctrl-u` | Half-page down/up |
| `zz/zt/zb` | Align selection |
| `h/l`, Left/Right | Collapse/expand |
| `o` | Toggle expansion |
| `Enter` | Open/activate selected node; a MongoDB collection opens its documents without revealing its indexes |
| `/` | Find visible entries in the expanded Explorer tree |
| `f` | Search the active connection's loaded catalog, including collapsed branches |
| `n/N` | Next/previous confirmed find/search match |
| `Enter` on `No profiles` | New connection |
| `a` on `No profiles` or a connection | Open the add-to-connection menu |
| `e` | Edit selected profile |
| `a` | Add a supported object when the selected PostgreSQL node has a create option |
| `e` | Edit the directly selected PostgreSQL catalog object when supported |
| `c/x` | Connect/disconnect selected profile |
| `d` | Request profile deletion |
| `r` | Refresh the selected catalog target; for a relation or relation child, re-resolve the current PostgreSQL identity before reloading its children |
| `p` | Open relation Data preview |
| `D` | Open relation DDL |
| `s` | Open Profile Access |
| `y` | Copy selected node name |

Visible-node find is Editing until Enter. While Editing, printable keys,
Backspace, Ctrl-W (delete the previous whitespace-delimited word), Ctrl-U
(clear), Enter, and Esc belong to find input. After confirmation, `n`, `N`, and
Esc cycle or close it. Catalog search Editing accepts text, Backspace, Ctrl-W
(delete the previous whitespace-delimited word), Ctrl-U (clear), navigation,
Enter to locate, and Esc; after confirmation, `n`, `N`, and Esc are the active
controls.

If the loaded catalog has no matches, press `F2` to carry the search text
into [Omni](omni-bar.md). Closing Omni returns to the original Explorer
search with its text intact.

The Explorer `a` and catalog-object `e` rows are capability-aware. They are
not shown for unsupported drivers, synthetic/status rows, or objects without
an adapter-provided create/edit capability. The Catalog Editor picker, form,
preview, and busy pages expose their own contextual rows; busy `Esc` dismisses
the editor and late responses are rejected by request identity and stale checks.

Explorer refresh is target-scoped. Refreshing a profile, schema, or relation
does not discard unrelated catalog rows; previous rows remain visible as stale
while the replacement request is pending. A relation refresh uses the stored
native identity where the adapter supports it, so a PostgreSQL table renamed
outside LazyDB can be rebound to its current name before its children load. If
the identity cannot be resolved, LazyDB keeps the existing snapshot and reports
that the object is unavailable or inaccessible.

## Catalog Editor

`j/k` selects an object type in the picker, `Enter` chooses it, `Enter` previews
a form mutation, and `Enter` applies the SQL preview. `Esc` cancels the picker
or form, returns from preview, or cancels a busy editor.

In a Table form, `Up/Down` moves within the selected column list and
`Tab/Shift-Tab` moves between the list and form controls. `e` opens the selected
column details, `a` adds a column below it, and `r` restores a removed existing
column. Removing the last effective column is blocked.

When creating a SQLite or DuckDB table, choose an `Add` constraint button to
open its details. Use `Tab` or `Down` for the next field and `Shift-Tab` or `Up`
for the previous one, or click a field. `Enter` or `Confirm` accepts the
constraint into the table draft. `Esc` or `Cancel` discards the changes made
in that dialog. Existing draft constraints can be reopened or removed from the
table form. Choose `Review SQL` to check the complete `CREATE TABLE` before
applying it.

In SQL Preview, `Up/Down` scrolls the generated SQL, `PageUp/PageDown` moves by
pages, and `Home/End` jumps to the beginning or end. `Enter` applies the plan
and `Esc` returns to the form. While the mutation is applying, the editor stays
open and input is blocked until the result arrives.

## SQL Editor

### Normal

| Keys | Behavior |
| --- | --- |
| `h/j/k/l`, arrows | Move cursor |
| `i` | Insert at cursor |
| `a` | Insert after cursor |
| `o` | Open line below |
| `x`, Delete | Delete character |
| `u` / `Ctrl-r` | Undo/redo |
| `yy` | Copy the current editor line |
| `Ctrl-o` / `Ctrl-i` (`Tab`) | Jump to the previous / next saved editor position; counts are supported |
| `>>` / `<<` | Indent or unindent the current line |
| `^` | Move to the first non-blank character without selecting text |
| `R` / `F5` | Run current statement |
| `F2` → `>Explain Current SQL` | Estimate the selected SQL or current statement without replacing query results |
| `Shift-F5` | Run complete buffer |
| `Space f` | Format current/selected SQL |
| `Space y` | Copy current statement |
| `Space Y` | Copy complete buffer |
| `Space d` | Choose execution target |
| `Space r` / `Space R` | Run current/all SQL through EditorLeader |
| `Space tt/tc/tr` | Toggle, commit, or roll back transaction through EditorLeader |
| `g` then `g/t/T` | First item or next/previous tab |
| `[` then `t`, `]` then `t` | Tab aliases |
| `?` | Open contextual Help |
| `Space ?` | Open editor Help through EditorLeader |

The non-Table Redis VALUE view uses the same Vim motions, modes, search, and
command prompt as the SQL Editor. Its title shows `VALUE NORMAL`, `VALUE
INSERT`, or the active Visual/Replace mode; the cursor is a block in Normal
and Visual modes and a bar in Insert mode. Search (`/`/`?`) and commands (`:`)
appear on the bottom line of the VALUE panel.

When text exceeds the editor viewport, a vertical scrollbar is drawn on the
right border and a horizontal scrollbar on the bottom border. Clicking a track
moves by one viewport; dragging a thumb moves to an absolute offset. Mouse
scrolling does not move the text cursor. Keyboard navigation and search reveal
the cursor again when it leaves the visible area.

### Estimated plans

In a connected SQLite or PostgreSQL console, select one read-only SELECT
or leave the cursor on it. Choose `F2` → `>Explain Current SQL` (执行计划) or
use editor Help. The original LIMIT, joins and read-only CTEs are retained.
No automatic pagination, count or ANALYZE execution is requested. The plan
uses a separate read-only connection. In-memory SQLite uses the same session
with temporary query-only access. A PostgreSQL session with a temporary
schema cannot be reproduced in a separate connection. Finish pending edits and leave manual
transactions first. Unknown functions, unresolved parameters, unsupported
dialects and ambiguous selections are rejected.

If execution confirmation is set to Always, the initial focus is Cancel.
Use Tab, then Enter to request a plan. Use Tab to switch between formatted
and raw output, j/k or PageUp/PageDown to scroll, Ctrl-C to request
cancellation, and Esc to return. The estimate does not replace results or
create a history entry. Handwritten EXPLAIN continues to use normal SQL
execution. EXPLAIN ANALYZE can execute the statement.

### Editor Viewport Navigation

| Keys | Behavior |
| --- | --- |
| `Ctrl-f` / `PageDown` | Scroll down one page |
| `Ctrl-b` / `PageUp` | Scroll up one page |
| `Ctrl-d` | Scroll down half a page |
| `Ctrl-u` | Scroll up half a page |
| `/`, `?`, `n`, `N` | Search and reveal matching text |

Successful searches and large Vim motions such as `gg` and `G` are saved in the
current SQL Editor's jump list. `Ctrl-o` moves backward and `Ctrl-i` (or Normal
mode `Tab`) moves forward. Ordinary cursor movement is not saved as a separate
entry. The history is local to each SQL Editor and is not persisted. In
Insert/Replace mode, `Tab` keeps its existing text/completion behavior.

The same read-only viewport controls apply to SQL Output/Plan and Relation DDL.
In Insert/Replace mode and editor prompts, `Ctrl-u` keeps its existing
text-editing meaning. `Ctrl-PageUp` and `Ctrl-PageDown` continue to switch
workspace tabs.

When text exceeds the editor viewport, a vertical scrollbar is drawn on the
right border and a horizontal scrollbar on the bottom border. Clicking a track
moves by one viewport; dragging a thumb moves to an absolute offset. Mouse
scrolling does not move the text cursor. Keyboard navigation and search reveal
the cursor again when it leaves the visible area.

### Insert and Replace

| Keys | Behavior |
| --- | --- |
| Printable text, Enter, Tab | Insert/edit text |
| arrows, Home, End | Move cursor |
| Backspace, Delete | Delete text |
| `Ctrl-w/U/H` | Delete previous word, to line start, or backspace |
| `Cmd-Z` (macOS), `Ctrl-Z` (Linux/Windows) | Undo the focused editor text edit |
| `Cmd-Shift-Z` (macOS), `Ctrl-Shift-Z` (Linux/Windows) | Redo the focused editor text edit |
| `Ctrl-Space` | Trigger completion |
| `Esc` | Return to Normal |
| `F5` | Run SQL |

Bare `R` is text input in Insert and Replace mode. In Normal mode it runs the
current statement; in Visual mode it runs the exact Char, Line, or Block
selection. The native Normal/Visual Vim `R` Replace command is intentionally
reassigned to SQL execution. Use `i`, `a`, `o`, or an existing change command
to enter an editing mode.

`Ctrl-w` in Insert/Replace is an editor text command, never the pane prefix.
`Space` remains text input in Insert/Replace; it does not start either Leader.

### Non-Vim Text Inputs

All focused non-Vim text inputs use the same editing contract, including profile
fields, catalog forms, WHERE/ORDER BY filters, cell editing, console search and
rename, Help search, Explorer search, Dashboard process filtering, notification
search, and confirmation inputs.

| Keys | Behavior |
| --- | --- |
| `Cmd-Z` (macOS), `Ctrl-Z` (Linux/Windows) | Undo the focused input's latest edit group |
| `Cmd-Shift-Z` (macOS), `Ctrl-Shift-Z` (Linux/Windows) | Redo the focused input's latest undone edit group |

Terminals may report redo either as lowercase `z` with Shift or as uppercase `Z`;
both encodings are accepted with the platform modifier.

Consecutive typed characters and consecutive deletions are grouped into one
edit. Paste, completion replacement, word deletion, line deletion, and clear
are atomic edits. Moving to another field closes the current edit group. A new
edit after undo discards the redo branch. History is local to the focused field
and is not persisted.

The terminal's native paste command (Cmd-V by default on macOS terminals) pastes
text into focused WHERE/ORDER BY fields and cell editors. Text and JSON replace a
selection or insert at the cursor; Boolean and temporal cell editors replace the
whole draft. Paste does not submit a query or confirm a cell edit.

On macOS, Command shortcuts require a terminal that forwards the Command modifier
as a Super key event. If the terminal reserves `Cmd-Z` or does not support enhanced
keyboard reporting, configure the terminal to forward that key combination.

### Visual

| Keys | Behavior |
| --- | --- |
| `y` | Copy selection |
| `Esc` | Return to Normal |
| `R` / `F5` | Run selection |
| `Space f` | Format selection |
| `>` / `<` | Indent or unindent selected lines; Visual mode and selection are preserved |
| `Space y/Y` | Copy selection/buffer through EditorLeader |

`Space r` and `Space R` remain available in Visual mode for current-selection
and full-buffer execution respectively. A blank or comment-only selection does
not fall back to the current statement or complete buffer. Visual Block runs
the selected row slices in order, joined with newlines.

Visual Char, Visual Line, and Visual Block are presented as the Editor Visual
context. Empty selections do not fall back to the whole buffer. `Space ?` is
handled by EditorLeader in this context as editor Help; plain `?` is handled by
the application mapper as contextual Help.

Normal `^` moves to the first non-blank character; `0` moves to the absolute
start of the line. Visual indentation operates on all lines touched by the
selection and keeps the selection active so repeated `>` / `<` adjustments are
possible. Formatting keeps the logical SQL selection even when the formatter
expands it across additional lines.

## SQL Results Data

| Keys | Behavior |
| --- | --- |
| `h/j/k/l`, arrows | Move selected cell |
| `gg`, `G` | First/last row |
| `H/M/L` | Top/middle/bottom visible row |
| `Ctrl-d/u`, `Ctrl-f/b` | Half-page/page movement |
| `zz/zt/zb` | Align selected row |
| `v` | Open Record View when data exists |
| `y` | Copy selected cell |
| `V` | Start or end a line selection within this page |
| `Y` | Copy selected rows or current row as TSV |
| `f` | View selected cell as formatted JSON |
| `J` | Open Record View in JSON mode for the current row (temporary) |
| Application `Space Y` | Copy selected rows or current row with headers |
| `o` | Switch to Output |
| `n` / `N` | Next / previous result set from the same batch |
| `0` / `^` | Select first column |
| `$` | Select last column |
| `/` / `s` | Focus WHERE/ORDER BY when Data Query is available |
| `e` | Edit the selected writable PostgreSQL cell |
| `Backspace` | Set a nullable cell to SQL NULL |
| `u` / `Ctrl-r` | Undo / redo a local result edit |
| `Ctrl-s` | Review pending updates, then apply, discard or go back |

When a batch returns multiple sets, Data opens on the first set with columns.
The header shows the set number, returned or affected rows, and total batch
time. Some drivers omit the columns for an empty query. Such results show
`0 rows`. Output omits the affected-row total for batches with tables because
both `SELECT` and writes with `RETURNING` can report row counts. A batch with
only affected-row counts opens in Output. Press `o` to see its individual
results. Use `n` / `N` or click the controls under the grid to
cycle through the retained sets without running SQL again. Each set remembers
its cursor, row selection, scroll position and column widths until the next successful run.
Remap these keys
with `next-set` and `previous-set` under `[keybindings.results]`.
These results are read-only. Run one SELECT separately for filtering, sorting,
pagination or supported editing. A truncation warning applies to the whole batch.

### Copy and export SQL results and table data

Press `V`, then move up or down to select complete rows. `Y` copies the
selection in grid order. `Space Y` includes column names. `Esc` or `V`
clears the selection. In editable tables, `y` in Visual Line still uses
the [table's own register](#visual-line).

Use `F2` → `>Copy As` for the clipboard or `>Export Results` for a new
file. Both start with the selection if present. Otherwise copying uses the
current row and exporting uses the loaded page, including off-screen rows.
These operations read the displayed result without running SQL. When there
are pending edits, explicitly choose Loaded or Local. Local skips deleted rows
on a page. A selection must exist in full in the chosen version. Resolve
conflicts and missing database-generated values before exporting local edits.

`Tab` and `Shift-Tab` move focus. Use the arrows or `Space` to change an
option, `PgUp` and `PgDn` to scroll details, and `Enter` to activate a
button. The initial button is Cancel. Existing files are never overwritten.

- CSV and TSV quote empty strings and literal `\N`. SQL NULL defaults to
  unquoted `\N`. Some readers discard the distinction. Formula protection
  optionally prefixes formula-like text with an apostrophe.
- JSONL preserves SQL NULL as `null`. Blank or repeated column names use
  ordered column/value pairs. Large integers and non-finite floats use strings.
- Markdown includes a header and escapes table delimiters for display.

**All matching rows** is file-only and asks for a second confirmation.
It runs a separate read-only query. Data and order can change. LazyDB keeps
explicit SQL limits, offsets and applied grid conditions. This requires a
verified ordinary table or simple single-table SELECT on a SQLite file
(`main`) or PostgreSQL. The dialog explains when only loaded data is available.
Batches are never replayed. Press `Esc` to hide progress, `F2` →
`>Export Progress` to reopen it, or `c` in progress to request cancellation.

### Editing PostgreSQL results

In `TX AUTO`, a PostgreSQL result shows `EDITABLE` and a column count when
the query selects writable fields and the complete primary key of their
table. This works with aliases, `*` and inner joins between distinct tables.
Each table qualifies separately. Keys, computed expressions, generated
columns and fields without a reliable source stay read-only.

Press `Enter` to stage a cell draft, `Ctrl-s` to stage a multiline JSON draft,
or `Esc` to cancel. All visible copies of a shared field change together.
The grid shows the number of local changes. Press `u` to undo or `Ctrl-s` to
review them. `Back` keeps the drafts and `Discard edits` removes them.
Review changes before running another query, sorting, filtering or paging.
`Apply changes` writes the updates in one transaction and refreshes the current
page. A conflict rolls back the batch and keeps the drafts for review.
Row insertion and deletion remain available in Relation Data only.

When the Result set comes from a successful, read-only, single-query SQL
execution that supports derived queries, clicking a column header uses the
same cycle as Relation Data: `DESC`, `ASC`, and unsorted. A new key is appended
after existing keys, and multi-key indicators show priority. With no pending
edits to WHERE or ORDER BY, the derived query runs again from page one.
With a pending draft, a header click only edits ORDER BY. Press `Enter`
to apply both fields. The original SQL editor text is unchanged.

Header sorting is unavailable while a derived query is running or when the
source query cannot be safely wrapped. Queries with duplicate output column
names should use unique aliases before using this shortcut. A source query's
own `LIMIT` or `TOP` remains part of the source result being sorted.

## SQL Output and Plan

Output and Plan are read-only Vim text views, not grids.

| Keys | Behavior |
| --- | --- |
| `j/k`, arrows | Move through text |
| `gg/G` | First/last text position |
| `H/M/L` | Viewport alignment |
| `Ctrl-d/u`, `Ctrl-f/b` | Half-page/page movement |
| `/` | Search text |
| `v/V`, `Ctrl-v` | Visual Char/Line/Block selection |
| `y` | Copy selected text |
| `o` | Return to Data |

Output `o` is the `Output o` view toggle and is handled before the read-only editor mapper. Other read-only Vim
editing commands remain disabled. Output hints describe text, never cells.

## Relation Data

The catalog contexts are `RelationDataBrowse`, `RelationDataEdit`,
`RelationDataVisual`, and `RelationDataBusy`.

### Header Sorting

In Relation Data, click a column header to cycle that column through `DESC`,
`ASC`, and unsorted. A newly sorted column is appended after existing sort
columns; the numbers shown with multiple sort indicators identify priority,
with `1` applied first. The header action updates the `ORDER BY` input.
It submits the preview immediately only when neither field has a draft.

Typing in WHERE or ORDER BY creates a draft. Press `Enter` to submit, or
`Esc` to restore the last successful clauses. Invalid clauses remain visible
with an error while the last valid snapshot stays on screen. Header sorting
is ignored while the current ORDER BY draft cannot be parsed.

### Browse

| Keys | Behavior |
| --- | --- |
| `h/j/k/l`, arrows | Move through cells |
| `gg/G`, `H/M/L`, page controls | Move rows and viewport |
| `Enter` | Open Record View for the selected row |
| `gf` | Follow the selected foreign-key cell to the referenced relation |
| `gF` | Browse Related Rows for the current row, including incoming references on SQLite and PostgreSQL |
| `y` | Copy current cell to the clipboard |
| `Y` | Copy current row as TSV |
| `f` | View selected cell as formatted JSON |
| `J` | Open Record View in JSON mode for the current row (temporary) |
| `dd` | Mark the current row for deletion |
| `e` | Edit selected cell when editing is available |
| `Backspace` | Stage SQL `NULL` for the selected cell in an editable SQL relation |
| `a` | Insert row when editing is available |
| `V` | Select rows for [copy or export](#copy-and-export-sql-results-and-table-data) in SQL tables |
| `p` | Paste yanked rows as insert drafts when editing is available |
| `u` | Undo row changes when editing is available |
| `Ctrl-s` | Review relation changes before committing when editing is available |
| `Ctrl-r` | Redo row changes when editing is available |
| `/` / `s` | Focus WHERE/ORDER BY when query capability is available |
| `r` | Refresh relation |

Grid `Backspace` skips the editor. Use `u` to undo the change or `Ctrl-s` to
review it before committing. This shortcut is unavailable in MongoDB collections.

The `LOCAL` counts and row markers show inserts (`+`), updates (`~`), deletions
(`-`) and conflicts (`!`). Multiple edits to a row count once. `TX IDLE`
describes the database transaction and can appear alongside local drafts.
Review local drafts with `Ctrl-s`. Choose `Apply changes`, `Discard edits` or
`Back` to keep editing. Active database transactions use `Commit` and `Rollback`.

When the selected column belongs to more than one foreign key, `gf` opens a
selector. Use `j/k` or the arrow keys to move, `Enter` to follow the selected
relation, and `Esc` or `q` to cancel.

In Relation Data browse mode, press `gF` or choose `F2` → `>Related Rows` (外键,
关联行). `→` lists tables this row references and `←` lists tables that reference
it. SQLite and PostgreSQL support both directions. MySQL, MariaDB, TiDB and
SQL Server support outgoing references. Each constraint has its own entry.
Use `/` to search loaded entries, then `Enter` to finish searching. Choose
**Continue searching** for another catalog page, even if the last page
was empty. A NULL or missing key disables the corresponding entry.

Each jump opens a session-only tab. The FK line shows the column mapping.
WHERE further narrows the relationship. `F2` → `>Clear Relationship Filter`
broadens the results to all rows matching your WHERE. Export is limited to
loaded rows while a relationship filter is active. Finish pending edits and
transactions in both tables before navigating. `F2` → `>back` returns to the
previous tab without rerunning its query.

`y` copies the current cell immediately. `Y` copies the current row as TSV.
`[` and `]` are prefixes for tab navigation.

MongoDB collections use the same staged deletion controls: `dd` marks one
document, or `V` followed by `d` marks a range. `Ctrl-s` opens the deletion
review. Select **Delete marked** and press `Enter` to submit. While the request is running,
further edits, saves, undo, and discard wait for its result. See [MongoDB](mongodb.md)
for supported collection types and conflict handling.

### EditCell

| Keys | Behavior |
| --- | --- |
| `Enter` | Stage a single-line cell edit or insert a newline in JSON |
| `Ctrl-s` | Stage a JSON cell edit |
| `Esc` | Cancel cell edit |
| Printable text, Backspace, Delete | Edit the cell value |
| `Ctrl-w`, `Ctrl-u`, `Ctrl-h` | Delete word, to start, or backspace |
| `Alt-n` | Set the draft to SQL `NULL` |
| `Alt-v` | Use the current value or template |
| `Alt-d` | Leave this column out of an insert so the database can apply its default |
| Terminal paste (Cmd-V by default on macOS terminals) | Paste into the cell draft; text/JSON use the cursor or selection, Boolean/temporal values replace the whole draft |

To store an empty string (`''`) in a text column, press `e`, delete all the
text, then press `Enter`. Inside the editor, `Backspace` deletes text or
clears the selection in a boolean field.
Clearing a binary value in the editor preserves an empty byte sequence.

If a column is known to allow `NULL` and its type cannot store an empty
string (for example, a number, date, or timestamp), confirming an empty
value stages SQL `NULL`. If LazyDB cannot determine the type or nullability,
it skips this conversion. Use `Alt-n` to request SQL `NULL` explicitly.
A `NOT NULL` column rejects SQL `NULL` from both the grid and the editor.

When you add a row with `a`, LazyDB omits untouched columns from the
`INSERT` so database defaults can apply. In a blank text draft, use `Alt-v`
to supply an empty string or `Alt-n` to supply SQL `NULL`. In a JSON column,
typing `null` supplies the JSON literal `null`.

Cell paste is one undoable edit and does not confirm the cell. The terminal must
send a paste event; this is separate from forwarding Cmd as a keyboard modifier.

### MongoDB document modal

`e` on a MongoDB collection opens the modal on the document under the cursor. It
opens on the `FIELDS` view; `Tab` switches to the whole document as Canonical
Extended JSON and back.

| FIELDS view | Behavior |
| --- | --- |
| `j/k`, arrows | Move between top-level fields |
| `Enter` | Edit the selected field in its own modal |
| `Ctrl-s` | Save the document (one replacement bounded to `_id`) |
| `Tab` | Switch to the whole document as EJSON |
| `Esc` | Close the modal |

`_id` is listed but never editable. The field list shows `[n items]` and
`{n fields}` for the containers, the same shape the data grid uses for them.
Every other field is edited in its own modal, sized to its value and bounded
inside the document modal. It keeps a blank row above and below the value when
space allows; short terminals prioritize the editable text and error message.
If a surrounding margin would leave no editable row or column, the field modal
uses the document modal's full available dimension.

| Field modal, scalar | Behavior |
| --- | --- |
| `Enter`, `Ctrl-s` | Validate and apply the field to the document draft, then return to the field list |
| `Up/Down` | Validate and apply the field to the document draft, then open the previous or next editable field |
| `Esc` | Discard the current field edit and return to the field list |

Single-line `Up/Down` skips `_id` and stops at the first or last editable field.
Invalid input keeps the current field editor and its text open with an error,
and leaves the document draft unchanged. Applying or moving between fields only
updates the document draft; it never sends a database write. Save from the
FIELDS list or the whole-document EJSON view with `Ctrl-s`.

A `date` field shows and edits as ISO-8601 UTC (`2026-11-08T00:00:00Z`), in the
list and in the modal, with milliseconds when present. Applying accepts RFC 3339
with an offset, `2026-11-08 15:30[:15[.250]]`, `2026-11-08`, and canonical or
relaxed EJSON. Forms without an offset use UTC. Submillisecond precision and leap
seconds are rejected rather than silently changed. Dates outside the supported
ISO display range retain canonical EJSON; the document draft always uses the
canonical form.

An array or an embedded document opens the same modal as indented Canonical
Extended JSON, one entry per line:

| Field modal, array or document | Behavior |
| --- | --- |
| `Enter` | Insert a newline |
| `Ctrl-s` | Validate and apply the field to the document draft, then return to the field list |
| `Ctrl-f` | Re-indent the field text |
| `Up/Down` | Move the cursor between lines |
| `Esc` | Discard the current field edit and return to the field list |

The EJSON view edits the whole document as text: `Enter` inserts a newline,
`Ctrl-s` saves, `Ctrl-f` formats, `Up/Down` move the cursor, `Tab` returns to
FIELDS and `Esc` cancels document editing. Contextual Help and footer rows follow
the active document view or field editor; SQL NULL/DEFAULT controls are omitted.

### Visual Line

| Keys | Behavior |
| --- | --- |
| `j/k` | Extend selected rows |
| `y` | Yank selected rows |
| `d` | Delete selected rows |
| `V` / `Esc` | Cancel Visual Line |

In an editable SQL table, `V j y` copies two rows into that table's row
register. Selecting upward keeps the same table order. The system clipboard
stays unchanged. Press `V` to leave Visual Line, then `p` to add the drafts
below the cursor. LazyDB checks the table columns first and reports the
new row range. `u` and `Ctrl-r` undo and redo the whole paste.

Copies preserve writable values and distinguish an omitted draft column
(`DEFAULT`), SQL `NULL`, and empty text (`''`). Columns marked as always
generated by the database are omitted. Explicit primary keys are retained
and may conflict. Check them with `Ctrl-s` before committing. A read-only
profile, unsupported insert, or changed table structure blocks the entire paste.

### Busy

Busy relation requests do not advertise browse, edit, paste, yank, or delete
controls. `p` returns to Data, `r` refreshes the relation, and `Ctrl-c` remains

## Relation DDL

Relation DDL is a read-only Vim text view.

`Ctrl-s` opens the review for pending relation row edits from this view.

| Keys | Behavior |
| --- | --- |
| `j/k`, arrows | Move through DDL |
| `gg/G`, `H/M/L` | Move to ends or align viewport |
| `Ctrl-d/u`, `Ctrl-f/b` | Scroll viewport |
| `/` | Search DDL |
| `v/V`, `Ctrl-v` | Select DDL text |
| `y` | Copy selected text |
| `p` | Return to Data |
| `r` | Refresh relation |

## Users & Roles DDL

A user/role DDL tab is a DDL-only read-only Vim view. It has no Data view to
return to, so `p` is not bound; everything else matches Relation DDL.

| Keys | Behavior |
| --- | --- |
| `j/k`, arrows | Move through DDL |
| `gg/G`, `H/M/L` | Move to ends or align viewport |
| `Ctrl-d/u`, `Ctrl-f/b` | Scroll viewport |
| `/` | Search DDL |
| `v/V`, `Ctrl-v` | Select DDL text |
| `y` | Copy selected text |
| `r` | Refresh this user/role DDL |

## Record View

Record View is a single read-only panel with two display styles, Fields and
JSON. Press `Tab` or click the top-right toggle to switch styles. The selected
style is remembered in `[ui].record_view` (`"fields"` or `"json"`), so the next
Record View opened with `Enter` or `v` uses the last selected style.
Opening JSON from a Results grid or Relation data view with `J` is temporary
and does not change the saved preference.

### Fields

Fields opens at the selected grid column. Use `h` and `l` to compare the
same field across records on this page. The field stays in view without
fetching data. Closing Fields returns to the last row and column inspected.

| Keys | Behavior |
| --- | --- |
| `j/k`, Up/Down | Move through fields |
| `h/l`, Left/Right | Move through records |
| `gg`, `Home` | First field |
| `G`, `End` | Last field |
| `Enter` | View the complete value of the selected field |
| `f` | View the selected field as formatted JSON in a read-only viewer |
| `J` | Switch to the JSON style and remember it |
| `y` | Copy the selected field |
| `Y` | Copy the current row as TSV |
| `Tab` | Switch to the JSON style and remember it |
| `Esc`, `q`, `v` | Close Record View |

### JSON

| Keys | Behavior |
| --- | --- |
| `Tab` | Switch to the Fields style and remember it |
| `h/l`, Left/Right | Move to the previous / next record in Normal mode |
| `j/k`, Up/Down | Move the cursor |
| `w/b/e`, `0/$`, `gg/G` | Vim word, line-boundary, and file navigation |
| `Ctrl-d/u`, `Ctrl-f/b`, PageUp/PageDown | Move by half a page or a full page |
| `/`, `?`, `n/N` | Search forward/backward and repeat matches |
| `v`, `V`, `Ctrl-v`, `y` | Select text and copy the selection |
| `Esc` | Cancel search, selection, or a pending Vim prefix; in Normal mode close |
| `q` | Close Record View in Normal mode |

The JSON style embeds the same read-only Vim viewer as value previews, with
JSON syntax highlighting. Keys such as `f` and `J` are handled by that viewer
rather than the Fields shortcuts; in particular, `J` is not the row-JSON
shortcut here. Switching between Fields and JSON on the same record keeps the
JSON editor cursor and scroll position; moving to another record rebuilds the
viewer at the top. A search prompt or visual selection takes precedence over
`h/l` record navigation and `Esc` closing. Clicking `Copy all` copies the
formatted row JSON.

Fields `f` pretty-prints valid JSON text and falls back to raw text with
`(raw)` in the title for invalid, oversized, or unserializable values. Cell
JSON copies the original cell value. Row JSON preserves column order and
scalar types, embeds structured JSON text, and falls back to raw tab-separated
text for oversized rows or unserializable values. Duplicate column names use
`{"column": ..., "value": ...}` entries so no values are overwritten.
Record View is read-only and requires at least one row and one column.

### Value preview

| Keys | Behavior |
| --- | --- |
| `h/j/k/l`, arrows | Move the cursor |
| `w/b/e`, `0/$` | Move by word or to the start/end of a line |
| `gg/G` | Jump to the first/last line |
| `Ctrl-d/u`, `Ctrl-f/b`, PageDown/PageUp | Move by half a page or a full page |
| `/`, `?` | Search forward or backward. Type or paste a search term and press `Enter` |
| `n/N` | Repeat the search in the same or opposite direction |
| `v`, `V`, `Ctrl-v` | Select characters, lines, or a block |
| `y`, `yy` | Copy the selection or the current line |
| `Esc` | Cancel a search or selection. In Normal mode, return to the same field |
| `q` | Close the preview in Normal mode |

Dragging copies the displayed selection. Click `Copy all` to copy the complete
original value, including any characters escaped for display.

## Data Query Inputs and Completion

Data Query input is available only in a Data view with a valid SQL or Relation
query capability. It replaces the underlying grid hints.

Empty WHERE and ORDER BY controls share one line until you click a control
or press `/` or `s`. Editing expands the inputs. Applied conditions and
unsubmitted changes stay visible when you leave the input.

From a cell in Relation Data or a filterable SQL result, open `F2` and
choose **Filter by Current Value**. Review the generated WHERE draft before
pressing `Enter`. Existing conditions are parenthesized before appending
`AND`. A null cell generates `IS NULL`. Press `Esc` to restore the earlier
draft or the applied conditions. Nothing runs while you review the draft.

When the fields differ from the displayed result, `Draft` identifies the
conditions still in effect. The grid, sort indicators, copy and export use
the last successful page. File export waits until the request finishes.
Failure or cancellation preserves the previous page and selection. A successful
replacement, including zero rows, starts at the first page. To remove all
filters and sorting, clear both fields and press `Enter`.

In a manual transaction, filters, sorting and pagination use the transaction's
connection, including its uncommitted changes. Filter previews stay out of
execution history. After commit or rollback, you can export the loaded rows.
Run the SELECT again to filter or load another page.

| Keys | Behavior |
| --- | --- |
| Printable text, Backspace, Delete | Edit WHERE/ORDER BY text |
| `Ctrl-w/U/H` | Text editing controls |
| `Tab`, `Shift-Tab` | Switch WHERE and ORDER BY |
| `Enter` | Submit query |
| `Esc` | Restore the applied clauses and return to the grid |
| `Ctrl-n`, `Ctrl-p` | Next/previous completion when completion is open |
| `Tab` or `Enter` | Accept completion when completion is open |
| `Esc` | Dismiss completion when completion is open |

## Profile Manager

### Form

| Keys | Behavior |
| --- | --- |
| `Tab`, `Shift-Tab`, BackTab | Move fields |
| `j/k`, Up/Down | Move fields; literal in text fields where applicable |
| Left/Right, `h/l` | Cycle compatible driver/options |
| `Enter` | **Save & Connect**, or activate **Test** or **Cancel** when focused |
| `Space` | Open Visible objects, change/toggle options, or activate a focused button |
| `Ctrl-t` | Test connection |
| `Esc` | Close manager |

### Scope

| Keys | Behavior |
| --- | --- |
| `j/k`, Up/Down | Move scope rows |
| `Space` | Toggle selected scope row when not loading |
| `r` | Refresh discovery when not loading |
| `Esc`, Enter | Return to Form |

### Delete and Loading

Profile delete confirmation uses `Enter`/`y` to confirm and `Esc`/`n`/`q` to
cancel. During scope discovery loading, `Space` and `r` are unavailable; return
and navigation remain available.

## SQL Editor List

| Keys | Behavior |
| --- | --- |
| Printable text, Backspace | Filter editors |
| `j/k`, Up/Down | Move selection |
| `Enter` | Activate selected editor |
| `Esc` | Close list |

## Help Search

Help captures its display context and capabilities when opened. Later pane/tab
changes do not change the list. Printable text and paste edit the search query;
Backspace removes a character; Ctrl-U clears; Up/Down moves selection; Enter
executes the selected executable shortcut; Esc closes Help.

Display-only catalog rows are informational and cannot execute an action.

## Import CSV

Select a connected table in Explorer or browse its Relation Data, then open
`F2` → `>Import CSV` (also searchable as `导入 CSV`). Import appends to the
**whole table**, even when the current page is filtered. It never creates,
replaces or updates a table. Finish pending edits and transactions first.

| Stage | Controls |
| --- | --- |
| File | Type or paste a local path. Use `Tab` to reach Header and NULL rule, `Space` to change, then `Enter` to preview. |
| Mapping | Select a source with `↑`/`↓` and cycle targets or Ignore with `←`/`→`. Use `PageUp`/`PageDown` to inspect the first 20 logical records, then `Enter` to validate all rows. |
| Confirmation | Cancel is selected initially. `Tab` selects Append. On production connections type the exact displayed target. Press `Enter` once. Paste and repeated key events cannot confirm. |
| Running | `Esc` or `Ctrl-c` requests cancellation. Wait for the result, especially if COMMIT may already have been sent. |
| Result | Review records read, processed and committed, then close with `Esc` or `Enter`. Refresh Relation Data to reload the current filter. |

Use UTF-8 with an optional BOM, commas, double quotes, and LF or CRLF.
Double a quote inside a quoted field. Quoted fields can span lines. Plain
CSV keeps empty strings and literal `\N` as text. Choose the matching LazyDB
export rule to convert **only unquoted** `\N` or **only unquoted** empty
fields to SQL NULL. Quoted empty strings and quoted `"\N"` remain text.
No trimming or removal of spreadsheet protection prefixes takes place.

Unique exact header names map automatically. Map duplicate or headerless
columns by number. Omitted target columns use database defaults. Generated
columns cannot be written. Identity columns, including SQLite rowid aliases,
are omitted by default. Supported targets are ordinary SQLite file tables
in `main` (text and integer declarations) and ordinary PostgreSQL tables
(text, varchar, smallint, integer, bigint and boolean). PostgreSQL tables
with inheritance, partitioning, rules or row-level security are excluded.
Use `true` and `false` for booleans. The limits are 64 MiB per file, 100,000
records, 512 fields per record, 1 MiB per record, 256 KiB per field and five
minutes per phase. Larger inputs are rejected.

The importer validates the complete file and rechecks it during a single
transaction on a dedicated connection. Constraints, triggers and concurrent
changes can still reject a write. Rollback does not undo sequence advances
or external trigger effects. If the outcome is unknown, inspect the target
before creating a new import. The next preview warns about unacknowledged
commits for that table. The private `data-jobs/csv` journal stores a task
ID, target fingerprint, row count, status and time. It contains no CSV
fields or file paths. LazyDB never replays a task after a restart.

## Data Operations

Open **Backup Database**, **Restore Database**, **Copy Database**, or **Data
Tasks** through `F2`. See [Data operations](data-operations.md) for scope,
native clients, and verification.

| Context | Key | Action |
| --- | --- | --- |
| Draft | `Tab` / `Shift-Tab` | Move between fields and actions |
| Profile field | Left/Up or Right/Down/Space | Select the previous or next eligible profile |
| Draft | `Enter` | Review the plan; activate Cancel when it is focused |
| Review | `Enter` | Execute the immutable reviewed plan |
| Review | Up/Down or `PageUp`/`PageDown` | Scroll plan details |
| Review | `Esc` | Return to the draft |
| Draft or task history | `Esc` / `Ctrl-c` | Close the overlay |
| Task history | `j`/`k` or Down/Up | Select a task |
| Task history | `PageUp` / `PageDown` | Scroll task details |
| Task history | `r` / `Enter` | Open a fresh draft from a completed task |
| Task history | `c` | Cancel the selected task running in this process |
| Task history | `R` | Refresh persistent task history |

While a local task is active, `Esc` hides the task overlay. Click **TASKS**
in the footer to reopen it. Press `c` once to request cancellation of the
selected local task and wait for its final status. A quit request
opens Data Tasks while tasks are running. Wait for completion, or cancel
explicitly and wait for cancellation before quitting again. Tasks do not
detach into a daemon.

## Profile Access

| Keys | Behavior |
| --- | --- |
| `j/k`, Up/Down | Move access choice |
| `Enter` | Apply choice |
| `Esc`, `q` | Cancel |

## Message

| Keys | Behavior |
| --- | --- |
| `Esc`, `q` | Close message |

## Workspace Save Failure

| Keys | Behavior |
| --- | --- |
| `Tab`, `Shift-Tab`, Left/Right, Up/Down | Move between actions |
| `Enter` | Activate the focused action |
| `Esc` | Stay in LazyDB and cancel quitting |
| `d` | Quit without saving |
| `r` | Retry saving when the failure is retryable |
| PageUp/PageDown | Scroll technical error details |

## Confirmations and Selectors

### Substitute Confirmation

`y` accepts one replacement, `n` rejects one, `a` accepts all, `l` accepts the
last and stops, and `Esc`/`q` quits substitution.

### Execution Confirmation

The dialog shows the bound target, access, environment, transaction mode
and the highest risk in the selected SQL. Use Up/Down and PageUp/PageDown
to scroll through statement details, long targets and the SQL preview.

The dialog opens on Cancel. `Enter` on Cancel or `Esc` sends nothing.
Use Tab or Shift-Tab to change focus. For an ordinary confirmation, move
to Execute and press Enter. For a high-risk or unclassified production
statement, press Tab, type the exact target shown and press Enter once.
The prompt uses a short connection ID when the database name is missing,
ambiguous, too long or unsuitable for typing, or SQL spans databases.
Typing or pasting the target alone never executes SQL. Outside the input,
`n` and `q` cancel. Inside it they are ordinary characters.

Changes to the SQL, selection, connection, access or transaction invalidate
the pending confirmation. Review the new target before trying again.

After dispatch, `Ctrl-c` requests cancellation. Wait for a final result.
A query can finish before cancellation takes effect. If the outcome is
unknown, verify it on the database before retrying. LazyDB never resends
the statement automatically.

### Manual Cancellation

Tab/Left/Right changes the choice. Enter activates the selected action.
`c` requests cancellation and rollback. `Esc` or `k` keeps the query
running. LazyDB reports a rollback only after confirmation from the worker.

### Transaction Exit

`a` abandons, `r` rolls back, `c` commits, and Enter confirms the selected
choice. Esc/n cancels; Tab/Left/Right changes the choice.

### Transaction Review SQL Preview

Use `Ctrl-s` to review edits to a table or editable SQL result. Check
the target, row keys and planned insert, update and delete counts.
These counts describe the pending changes. The database determines how
many rows are affected. A stale plan or a change of target or permissions
requires a fresh review.

Local review opens with `Back` focused. `Tab` cycles through
`SQL preview → Apply changes → Discard edits → Back`. For an active transaction
the actions are `Commit`, `Rollback` and `Cancel`. `Shift-Tab` reverses the order. When
the SQL preview is focused, `hjkl`, word motions, counts, `gg/G`,
Ctrl-u/d/b/f, and PageUp/PageDown navigate the read-only Vim editor. `/` and
`?` search, `v`/`V`/Ctrl-v select, and `y` or a mouse drag copies the original
SQL text. Esc first leaves search or Visual mode; a second Esc cancels the
review. The preview is read-only and cannot execute or modify the workspace.

### Clear Transaction Outcome

Enter/y clears the unknown outcome. Esc/n/q cancels.

### Target Selector

`j/k` or Up/Down moves between targets. Each row shows the environment and
read-only (`RO`) or read/write (`RW`) setting. `Enter` or a click accepts the
row. `Space d` opens **Bind only**. An unbound `F5` opens **Bind and run**
for the statement or selection, and `Shift-F5` requests the entire editor.
REST targets use a complete request. `Esc` cancels the choice and any pending run.

### Delete SQL Editor

Enter confirms permanent deletion; Esc cancels.

### Page Size Selector

`j/k` or Up/Down moves between page sizes. Enter applies the selected size; Esc
cancels.

### Catalog Drop Confirmation

Type the confirmation text, use Backspace or Ctrl-U to edit it, Enter confirms
the drop, and Esc cancels. Printable `y` and `Y` are text input, not shortcuts.

## Mouse

Left click focuses panels, activates tabs, selects Explorer rows and grid cells,
and toggles view selectors. Wheel scrolling affects the panel under the pointer.
Clicking a Redis Keys row, title, or blank area focuses Keys. A single click
selects a key or toggles a group; double-clicking a key opens and focuses Value.
Relation DDL scrolls vertically; Relation Data scrolls the grid. Mouse/paste/
resize/focus events clear pending key sequences; plain pointer movement does not.
In Relation Data, clicking a column header applies the Header Sorting cycle
described above; clicking a separator resizes the column instead.
When the Explorer and a main pane are both visible, drag the Explorer's right
border to change its width. The existing minimum Explorer and right-pane widths
still apply, and a click without moving the pointer does not save a new width.
In the SQL workspace, drag the SQL Editor's bottom border to change its height.
The Editor keeps a usable minimum height while the result tabs and Results pane
retain their minimum space. The horizontal SQL scrollbar is inside the Editor,
above the resize border, so the two controls do not compete for mouse input.
The Editor height drag is available only in the split Standard/Wide SQL layout;
it is not shown when a pane is maximized, the terminal is too narrow, or a
relation/dashboard/disconnected view replaces the SQL Editor.
The last applied width is retained if the drag is cancelled by focus loss,
terminal resize, or a modal. Use `Ctrl-w` followed by `=` to restore automatic
pane sizes.

When mouse capture is enabled, left-button drag previews text in the SQL Editor,
SQL Output/Plan, Relation DDL, and text-detail views. The preview is charwise,
can span visible lines, uses a distinct mouse-copy style, and is copied
immediately when the left button is released. The preview disappears when the
gesture ends. A click without dragging only positions the cursor and does not
overwrite the clipboard. Dragging does not replace grid cell selection, grid
scrollbar or column resizing, pane resizing, or form/selector controls. Those
regions keep their existing mouse behavior.

`Ctrl-Shift-s` temporarily releases LazyDB's mouse capture so the terminal can
perform its native selection; press `Esc` to restore capture. `--mouse off`
leaves capture disabled, so LazyDB cannot toggle this mode itself. `Ctrl-c`
remains the quit key outside context-specific cancellation and is not a copy
shortcut.

The exact terminal behavior of native selection and OSC 52 depends on the
terminal and any SSH or tmux layers in use. Those combinations require manual
QA in a real terminal; the automated tests do not prove clipboard delivery
through SSH or tmux.

## Update Center

`F9` opens the Update Center from normal workspace contexts. `Enter` confirms the
focused action, `Tab` or Left/Right changes focus, and `Esc`/`q` closes it. `r`
retries a failed check. A native update is installed without interrupting the
current session; `Restart now` activates it after running SQL, relation edits, and
manual transactions have been safely resolved. `Later` keeps the current process
running.
