# Omni Bar

Press `F2` (or the configured `omni` shortcut) from any pane or overlay to open
the global action and object switcher. The contextual Help panel and Omni share
one modal; press `Tab` to switch between them. The Help shortcut (`F1`, `?`, or
your configured binding) opens whichever view was last selected. The shortcut
is also searchable as “open Omni search” in the Help panel.
The Omni Bar searches local commands, connection profiles, SQL consoles, open
tabs, and loaded catalog relations. With an active connection, non-command
queries are also sent to the database catalog after the existing debounce, except in SQL Favorites.

| Input | Behavior |
| --- | --- |
| Text | Search names, paths, connection labels, command titles, and aliases |
| `>` followed by text | Restrict results to commands |
| `@` followed by text | Find and select a connection scope |
| `#` followed by text | Search SQL favorites and configured project SQL files locally |
| `Up` / `Down` | Change the selected result |
| `Enter` | Open the selected object or run the selected command |
| `Tab` | Switch between Help and Omni |
| `Shift-Tab` | Show actions for a selected catalog relation |
| `Escape` | Return one step; close Omni from the root step |
| `Ctrl-C` | Dismiss Omni and restore the underlying interaction |

Results use a type icon to distinguish commands, connections, consoles, recent
locations, resumable interactions, and catalog objects such as tables and
views. The object name is rendered as the primary text; connection, database,
and schema details use a secondary color so they remain available without
competing with the name. Icons follow the configured Nerd Font, Unicode, or
ASCII icon mode. `Esc` returns to the previous Omni step when a nested step is
active and closes Omni from the root step.

Opening a cached relation on another profile switches to that profile and opens
the exact relation. An already-connected session is reused immediately;
otherwise navigation waits for the matching connection attempt, including an
attempt already in progress. A running query or an unresolved transaction may
block the switch; Omni reports that condition instead of silently interrupting
database work.
Offline profiles can be selected as a local filter, but remote search requires
an active connection.

Idle Profile Manager and Catalog Editor forms are retained as in-memory
interactions when navigation proceeds. Search for “resume” or the form name to
return to one. Forms are bound to their originating profile/session and are not
written to workspace persistence. Busy operations and destructive/transaction
confirmations must be completed or cancelled before navigation.

The previous workspace location is available through the `back` / “Return to
Previous Location” command. History is process-local and bounded; it contains
workspace identities and labels, not SQL text, query text, or credentials.

## SQL favorites

Use `F2`, then `>Save SQL as Favorite` in a SQL console. The default source
is the current Visual selection, otherwise the statement at the cursor.
Use `Ctrl-f` to explicitly select the whole buffer, including when the
cursor has no statement. In the `F7` history list use `Ctrl-b` or the same
Omni command to save the original SQL. Archived entries may contain pagination.
MongoDB summaries and REST requests cannot be saved as SQL.

Enter a file name. `Tab` toggles Personal and Project. `Enter` reviews the
source, destination and text preview. Press `Enter` again to create the file
or `Esc` to go back. Existing files are never overwritten. Choose another
name or open the existing file.

Use `F2`, then `>SQL Favorites` or `#orders`. Search matches file names and
relative paths and stays local even while connected to a database.
`Ctrl-r` refreshes the list. `Enter` opens an independent, unbound copy
without connecting or executing SQL. The copy follows normal workspace
persistence rules. Editing it leaves the source file intact. See
[SQL favorites configuration](configuration.md#sql-favorites) for file
locations, limits and optional project directories.
