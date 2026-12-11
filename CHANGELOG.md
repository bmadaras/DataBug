# Changelog

All notable changes to DataBug are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

Add a line under **Unreleased** in the same pull request as the change, in the section that fits: Added, Changed, Deprecated, Removed, Fixed or Security.

## [Unreleased]

### Added

- Ask Claude: describe a query in the query console's toolbar and Claude (your installed Claude Code) writes it from the connection's schema, for you to insert and run; tailored for PostgreSQL, Redis/Valkey and DynamoDB (it picks a table or index key so queries don't scan)
- DynamoDB connections through your AWS credentials (profile, SSO, environment or IAM role; region; optional endpoint for DynamoDB Local), with PartiQL query consoles. The explorer shows each table's key, its global and local secondary indexes (keys and projection) and the attributes seen in a sample of 10 items
- DynamoDB completion offers a table's indexes after `"Table".` and lists the partition and sort key of the table or index first; an inspection warns when a SELECT has no `=` or `IN` on the partition key (a full scan, billed per item read) and names the index that would serve the WHERE, and when an UPDATE or DELETE lacks the full key
- DynamoDB reads stop at the row limit and at a trailing `LIMIT n` (DataBug applies it, since PartiQL has none), asking DynamoDB to read no more items per page than are still needed; the Output tab shows the capacity units each statement consumed
- Redis connections are labelled Redis / Valkey: Valkey works through the same driver
- Amazon Athena connections through your AWS credentials (profile, region, workgroup, optional S3 output location): data catalog databases as schemas with tables, views, columns and partition keys; queries poll and page in, Cancel stops them on the server, the Output tab shows the data scanned, `USE db` switches the database, and Explain / Explain analyze show Athena's plan. An inspection warns when a query on a partitioned table doesn't filter on a partition key
- Claude features pass on Claude Code's "sign-in ends" warning (first in Claude's notes), and when a request fails because Claude Code's sign-in expired, the error says to run `claude auth login`
- *Settings → Put Claude's answers in the console*: Claude's query is inserted (or the failed statement replaced) as soon as it arrives, without clicking Insert; `Ctrl/⌘ + Z` undoes it and nothing runs on its own
- Claude fixes failed statements, in every engine (SQL, Redis/Valkey, MongoDB, DynamoDB, …): when a statement fails, a card above the Output log offers *Fix with Claude*, or with *Settings → Ask Claude when a statement fails* it asks on its own. It sends the statement, the error and the tables it uses (no row data) and returns the corrected statement with what was wrong, to *Replace statement* (undoable) or copy; it never runs it. Sign-in, connection and cancel errors aren't sent
- Ask Claude to speed up a query from its plan: the plan view sends the query, the plan and the metadata of the tables in it, and Claude returns a faster query and any index it needs, for you to review
- Export results to Excel (.xlsx: bold, frozen header with a filter; numbers stay numbers), HTML and XML
- Restore binary pg_dump files (`pg_dump -Fc`) into a PostgreSQL or TimescaleDB database with `pg_restore`: see what the dump holds, pick schemas, schema or data only, `--clean`, ownership and grants, one transaction; progress streams live, Cancel stops it, and it works through SSH tunnels. Newer `pg_restore` versions also restore into servers older than 17
- Add from AWS (the + above the explorer): scan chosen regions with your AWS credentials for RDS and Aurora databases (PostgreSQL, MySQL/MariaDB, SQL Server, Oracle), DynamoDB and Athena workgroups, and add the ones you tick as connections. An RDS server can become several connections, one per database, each with its own secret and user; servers already added are marked, private ones flagged as needing an SSH tunnel, and AWS-managed master secrets are linked
- Sign in with AWS Secrets Manager: a connection can read its user and password (and host, port, database where it leaves them empty) from a secret each time it connects, so rotated passwords keep working and nothing is stored. Secrets with their own layout are read too: JSON at any depth (including JSON inside a string), connection URLs, `key=value;` strings or a bare password, with fields found by their usual names; *Check secret* shows where each field was found (never the password) and lets you map any field to a key path
- Users and roles for PostgreSQL (right-click a connection or database): list roles, create, edit and drop them (with REASSIGN OWNED), and grant or revoke privileges on the database, schemas, tables, sequences and functions. Every change previews its SQL and runs in one transaction; passwords never reach query history or the console

### Fixed

- `Ctrl/⌘ + Enter` runs the statement on the cursor's line: from the indent of an indented line it ran the statement above
- Manual commit isn't offered on databases without transactions (Cassandra, InfluxDB, QuestDB, Spark, ClickHouse, Athena and the NoSQL engines), where it sent a `BEGIN` they reject before the console's first write

## [0.31.0] - 2026-12-11

### Added

- Open and save local `.sql` files from a query console (Open .sql, Save, Save as); a file opened with no console open starts without a connection until you pick one
- Query parameters: `:name`, `@name` and `$1` placeholders ask for values before the query runs
- Undo and redo also cover changes DataBug makes to the editor text, such as Format

### Security

- p521 0.14.1, which fixes RUSTSEC-2026-0662 (private keys could leak through the digest and prehash signing APIs; used by the SSH tunnel)
- Passwords in connection URLs are masked in query history, and the history file is kept to a fixed size

## [0.30.0] - 2026-12-09

### Added

- Query consoles list: right-click a console to close or delete it, or a connection to close all its open tabs or delete all its query consoles (it asks first)

## [0.29.0] - 2026-12-09

### Added

- Copy any error: connection and sign-in errors (in the explorer and the connection dialog's Test connection), schema load errors, and errors in the update, CSV import and document views now show in full as selectable text, with a Copy button and Copy error on right-click
- Output tab: a Copy all button copies every line of the console output

## [0.28.1] - 2026-12-07

### Security

- serde_json 1.0.157, which fixes RUSTSEC-2026-0649 (a `RawValue` read from a map skipped JSON validation) and RUSTSEC-2026-0650 (deeply nested JSON could overflow the stack)

## [0.28.0] - 2026-12-06

### Added

- Terminal theme: phosphor-green text on near-black
- Animated themes, with see-through panels over a moving backdrop: Night sky (drifting, twinkling stars, nebulae and shooting stars), Hacker (falling green code) and Synthwave (a striped sun setting over a scrolling neon grid). They redraw at about 30 frames a second, less often while DataBug is in the background
- Fonts: pick the interface font and the editor font (Inter, Ubuntu Light, JetBrains Mono, Hack, or any font installed on the computer; the editor lists monospaced fonts unless asked for all) and the editor size, under *Theme → Fonts…*

## [0.27.1] - 2026-12-05

### Fixed

- Single and double quotes type reliably on US-International and other dead-key layouts: *Settings → Type ' and " directly* inserts the quote even when the layout would compose or cancel it, and the next key stays ASCII (`'select'`); accents remain available through AltGr or the other dead keys. On Linux it is on by default, since its input methods otherwise compose or cancel the next key; turn it off to keep dead-key accents in the editor. The next key is handled even when it goes down before the quote is released

## [0.27.0] - 2026-12-05

### Added

- ClickHouse connections, over its HTTP interface (8123, or 8443 with TLS for ClickHouse Cloud): rows stream into the grid, Cancel and the row limit stop the query on the server, `SET` and `USE` last for the query console's session, and the explorer shows databases, tables, views, sort keys and skip indexes. ClickHouse appears under Analytical with its logo
- ClickHouse: edit and delete rows in a result grid (`ALTER TABLE … UPDATE` and `DELETE FROM`, matching each row on its key and its other plain values; sort-key cells stay read-only)
- ClickHouse: completion from the server's own keywords, functions (with their syntax), aggregate combinators, table functions, types, table and database engines, formats and settings, offered where each one fits, and highlighting of ClickHouse syntax (`?:`, `::`, `{name:Type}` parameters, `#` and `//` comments, heredocs)

### Fixed

- Clicking a completion suggestion inserts it; it used to close the list without inserting (Enter and Tab worked)

## [0.26.0] - 2026-12-03

### Added

- SQL Server: *New assembly…* in a schema's right-click menu and on the Assemblies folder, asking for the name, owner, permission set (Safe, External access, Unrestricted) and the .dll's path
- SQL Server: *Properties…* on an assembly changes its owner and permission set
- SQL Server: `PRINT` and `SET STATISTICS IO, TIME` output show in the Output log (the driver had been dropping them)

### Changed

- Assemblies are deleted, not dropped, in the explorer: *Delete assembly…*, *Delete all N assemblies…*
- The theme menu has one *Customize colors…* item (*Editor text colors…* opened the same window)
- The settings menu's buttons look like the rest of the app's, in a tidier layout
- The theme and settings menus open leftwards, clear of the window's right edge

### Fixed

- `CREATE OR ALTER FUNCTION [dbo].[name]` (or a procedure) no longer marks its own name as unknown, nor calls to it later in the script

### Security

- Post-quantum key exchange for TLS: every database connection (and the DuckDB download) offers the hybrid X25519MLKEM768 first, through rustls' aws-lc-rs backend instead of ring, so traffic recorded today can't be decrypted later by a quantum computer when the server supports it too. Servers that don't fall back to X25519. SSH tunnels already preferred `mlkem768x25519-sha256`

## [0.25.0] - 2026-12-02

### Changed

- The theme button in the top bar is a painter's palette with four dots of paint instead of a paint brush

## [0.24.0] - 2026-12-02

### Added

- The editor's text color can be changed per theme: *Editor text colors…* in the theme menu opens the color editor at its new Editor section (text and names, keywords, strings, numbers, comments, functions, quoted names, parameters, operators and punctuation)

### Changed

- The window has rounded corners like Chrome's: natively on Windows 11, drawn by DataBug on Linux (macOS windows already were); square while maximized
- The theme button in the top bar is a paint brush instead of a sun or moon

## [0.23.0] - 2026-12-01

### Added

- *Drop…* in the explorer's right-click menu: on a table, view, routine, trigger or sequence; on a folder (*Drop all 4 tables…*); and on a schema (*Drop database…* on MySQL). It asks first, showing what will go, foreign keys pointing at it and the SQL, with a CASCADE option on PostgreSQL. Dropping several objects, a schema, or anything on a production connection needs the name typed back. The drop runs in a query console of its own, and the explorer reloads afterwards. It replaces *Generate DROP*, whose script is now *Open as script* in the confirmation

### Changed

- Consoles are called query consoles everywhere: *New query console*, the *Query consoles* panel, and new tabs named `query console`, `query console 2`, … (saved `console` / `console_2` tabs are renamed when they load)
- Clicking outside the results grid clears its selected cell and rows

### Fixed

- A SQLite view whose table no longer exists no longer stops the whole schema from loading; it's listed without columns

### Security

- Release downloads carry a signed build provenance attestation; `gh attestation verify <file> --repo hayes-roach/DataBug` checks that a file was built by DataBug's release workflow (see SECURITY.md)
- The release build no longer runs third-party GitHub Actions or a shared build cache alongside the signing keys, and every workflow's actions are pinned to exact commits

## [0.22.0] - 2026-11-30

### Added

- *New console* in the explorer's right-click menu on a schema, an object folder, a table, a view or a routine: a console on that connection, in that schema
- Fully qualified names across databases: `otherdb.dbo.customers` (and `server.db.schema.table`) is no longer marked as an unknown table, and completion offers the other database's schemas after `otherdb.`, its tables after `otherdb.dbo.`, and its columns through an alias, for the databases shown in the explorer

### Changed

- The top bar's editor and results toggles swapped icons: the console (`>_`) is the editor, the page is the results

### Security

- curve25519-dalek 5.1.0, used by SSH tunnels (RUSTSEC-2026-0620)

## [0.21.0] - 2026-11-25

### Changed

- The panels fill the window edge to edge, divided by 1 px border lines (as DataGrip), instead of rounded boxes with gaps between them

## [0.20.2] - 2026-11-25

### Fixed

- The panels had no gap above them (under the top bar) or below them (over the status bar); they now have the same 6 px spacing as between panels
- In an empty console, the line number 1 sat higher than the line until you typed

## [0.20.1] - 2026-11-25

### Changed

- The connection dialog no longer has a Color row, nor a *Save in system keychain* switch: passwords are always saved in the keychain
- Placeholder text in fields is grey, so it doesn't look like a value

### Fixed

- macOS asked for the login keychain password to read saved passwords, including after updates. DataBug now writes each password as a new keychain entry that belongs to it (like DataGrip), and re-saves once any entry an earlier build wrote, so reads stop asking

## [0.20.0] - 2026-11-25

### Changed

- Closed consoles stay in the Consoles panel (dimmed) to reopen later; a console leaves the list only when you delete it, or when it was empty
- The top bar is the window's title bar: on macOS beside the window's buttons, on Windows (now like Linux) with DataBug's own minimize, maximize and close. The DataBug logo and name left it, settings and the theme moved into it, and everything below moved up
- Updates show their progress: megabytes downloaded with a progress bar, then verifying and installing, also in the top bar; on macOS the new version is checked before restarting, so it opens without a long pause

### Added

- View toggles in the middle of the top bar: show or hide the database explorer, the console editor, the Consoles panel and the results

## [0.19.1] - 2026-11-24

### Fixed

- Result columns could stay as narrow as their headers (values cut off with …) when the table was first drawn before its rows arrived; the widths now follow the first rows

## [0.19.0] - 2026-11-24

### Changed

- A DataGrip-style console toolbar, on its own slightly raised strip: compact Run, History, Explain and Stop buttons, `Tx: Auto ▾` for the transaction mode, Format, and the console's schema picker (`main ▾`) on the right, which also switches databases and connects a signed-out connection
- Tabs show where they run: `console [store / public]`, and new consoles are named `console`, `console_2`, …
- The console and schema menu left the top bar; consoles moved to a **Consoles** panel under the database explorer, beside the results: open tabs with their last run time, and saved consoles to reopen or delete

### Added

- Right-click a result row's number to copy it (or every selected row), with or without the column names

## [0.18.0] - 2026-11-24

### Changed

- An unknown table, column, procedure or alias isn't marked red while you're still typing its name; the mark appears once you type a space or `;`, or move the cursor away

### Added

- The editor marks an unknown table alias red: `x.name` when no table, alias, CTE or derived table in the statement is called `x`

## [0.17.1] - 2026-11-24

### Fixed

- macOS: the Dock and the app switcher showed a generic "e" icon (egui's) instead of DataBug's while the app was running

## [0.17.0] - 2026-11-24

### Changed

- A bigger app icon: the beetle fills more of its tile, and on Windows and Linux the tile fills the whole icon, so it matches other apps in the taskbar and the Dock. On macOS the Dock now shows the app bundle's icon while DataBug runs, sized by macOS like every other app

## [0.16.0] - 2026-11-23

### Added

- The editor shows tables, columns, procedures and functions that don't exist in red: unknown tables and columns as before, and now `EXEC` / `CALL` of a missing procedure and `schema.function(…)` calls of a missing function (built-in functions and system procedures are never flagged)
- Copy several result rows at once: select rows with their numbers (Shift or Cmd/Ctrl for more) and press Ctrl/⌘+C, or right-click one and choose *Copy N rows* or *Copy N rows with column names*. Rows copy as tab-separated text that pastes into spreadsheet cells

### Changed

- Tooltips in the explorer tree show after the pointer rests on an item for 3 seconds, so they no longer pop up while moving through the tree

## [0.15.1] - 2026-11-23

### Fixed

- After an update, the Start menu, desktop and taskbar shortcuts on Windows, and Finder and the Dock on macOS, kept showing the previous version's icon from the system's icon cache. The Windows setup and the macOS updater now tell the system to refresh it

## [0.15.0] - 2026-11-23

### Added

- SSH tunnels: connect to a database through an SSH server (a bastion or jump host), signing in with a password, a private key file or your SSH agent. Host keys are checked against `~/.ssh/known_hosts` and trusted on first use otherwise; a changed key is refused

## [0.14.0] - 2026-11-23

### Changed

- New app icon: a geometric beetle whose shell reads as database rows, on a dark tile. It replaces the old icon on macOS, Windows and Linux, in the app's header, the README and the website

## [0.13.1] - 2026-11-23

### Fixed

- Disconnecting a connection from the explorer while its node was expanded signed straight back in, so it still showed as connected. Disconnect now collapses the node and the status dot turns grey

## [0.13.0] - 2026-11-23

### Changed

- The explorer shows a connection's state once, on the dot by its logo (green when connected, amber while signing in); the second dot at the right edge is gone

## [0.12.3] - 2026-11-23

### Changed

- Url 2.5.9 (RUSTSEC-2026-0592)

## [0.12.2] - 2026-11-23

### Changed

- Running a query that creates, alters, drops or renames something (or, on Redis and MongoDB, any write) reloads the schema in the explorer when it finishes
- The explorer's Refresh button refreshes the database selected in the explorer first (then the open console's), and a connection's other databases shown in the tree with it
- Running keeps the editor's selection highlighted, so the same text can run again
- SQL Server: `GO` lines may have a repeat count (`GO 3` runs the batch three times, as in SQL Server Management Studio)

### Fixed

- SQL Server: a `GO` line with a comment after it (`GO -- done`) is recognized; `GO` was sent to the server and the batch failed
- SQL Server: refreshing the schema while another session holds an uncommitted CREATE or ALTER no longer leaves the explorer loading forever; it stops after 15 seconds and says to commit or roll back
- Windows: clicks in the explorer were often lost once the tree was scrolled, so schemas, tables and folders wouldn't close and ticking a schema in the schema list did nothing. A mouse click that moved a few pixels dragged the tree (drag-to-scroll, meant for touch screens). Scroll areas no longer scroll by dragging; the wheel and scroll bars do

## [0.12.1] - 2026-11-23

### Fixed

- Scrolling with a mouse wheel (most Windows mice) is immediate in the explorer, the editor and the results, instead of gliding behind the wheel. The explorer also skips drawing rows scrolled out of view, so large schemas scroll smoothly

## [0.12.0] - 2026-11-22

### Added

- Two new themes, Pink and Purple, in the toolbar's theme menu

## [0.11.4] - 2026-11-20

### Fixed

- SQL Server: deleting or editing rows whose primary key includes a date or time column no longer fails with "Conversion failed when converting date and/or time from character string". Values show with the precision the column stores (3 decimals for datetime, up to 7 for datetime2, time and datetimeoffset), and datetime keys are written in a form that converts the same way under any DATEFORMAT

## [0.11.3] - 2026-11-20

### Fixed

- Windows: Check for updates no longer freezes the app. The update window looked up how DataBug was installed on every frame, which ran a registry query each time; it is now worked out once, in the background

## [0.11.2] - 2026-11-19

### Changed

- The macOS app and disk image are signed with an Apple Developer ID and notarized by Apple, so they open without a Gatekeeper warning. The app's identity stays the same across versions, so keychain access allowed once carries over to updates (expect one more keychain prompt after this update)

## [0.11.1] - 2026-11-19

### Changed

- macOS builds are signed with DataBug's own certificate instead of an ad-hoc signature, so every version has the same identity: keychain access you allow once (with **Always Allow**) carries over to updates, and passwords saved from now on don't ask at all. Gatekeeper still warns on a first download, since the certificate isn't Apple's

## [0.11.0] - 2026-11-19

### Added

- CouchDB updates and deletes: `updateOne`, `updateMany`, `replaceOne`, `deleteOne` and `deleteMany`, with MongoDB's update operators (`$set`, `$inc`, `$push` …) and dotted paths; a document changed in the meantime is reported as a conflict
- **Edit** and **Delete** in the document view (MongoDB and CouchDB): edit a document as JSON and save only what changed, or delete it after a confirmation; the result reloads afterwards

### Changed

- The README shows screenshots instead of the animated demo (the video stays on the website), and the roadmap page is gone

### Fixed

- `countDocuments({})` on CouchDB counted design documents (indexes) as documents

## [0.10.0] - 2026-11-19

### Added

- Choose where DataBug goes on a first install: the Windows setup shows its folder page (updates reuse the folder), and the one-line installers ask for a folder (Enter keeps the default; `DATABUG_INSTALL_DIR` and `--yes` skip the question). The folder is remembered, so updates and `--uninstall` find it

### Changed

- Connections start disconnected when DataBug opens, including right after an update, and an update disconnects every database before the old version quits. In the explorer, expanding a disconnected connection connects it and opens it once that works (or shows why it couldn't); its tables aren't shown while it's disconnected
- A shorter README with badges and the demo playing in place (an animated GIF); the detailed reference moved to [docs/](docs): features and shortcuts, databases, installing and updating, development, the roadmap and the disclaimer
- Upgrading keeps one DataBug: the installers and the in-app updater remove copies in other folders (the other Applications folder on macOS, the old folder on Linux, a second install for all users or for one user on Windows), backups from an interrupted update, and the downloads of earlier updates

### Fixed

- Engine logos could show a red "failed to load" mark when DataBug's folder changed while it was running (it was moved, updated or deleted): logos are now read into memory at startup, and one that can't be read falls back to the built-in copy
- macOS asked for keychain access again and again for one connection (CouchDB attachments, consoles and the explorer each read the password). DataBug now reads a saved password once per run

## [0.9.0] - 2026-11-19

### Added

- Document view for CouchDB and MongoDB results (**Documents** / **Table** above the result): a list of the documents and, for the selected one, every field (`_id` and `_rev` included) as an expandable tree or raw JSON. CouchDB attachments show their content type, size, revision, digest and link, with **Open**, **Save…**, **Copy link** and an inline preview for images
- Redis support: connect with a password or ACL user, a database number and optional TLS; run commands one per line as in redis-cli, with replies shown as tables shaped for each command (`HGETALL`, `ZRANGE … WITHSCORES`, `XRANGE`, `SCAN`, `INFO` …); browse keys in the explorer with their type and expiry, and open a key's value by double-clicking it. Completion covers 185 commands with their arguments and summaries, keys, hash fields and option words. Read-only connections allow only reading commands, and `FLUSHDB`, `FLUSHALL` and multi-key `DEL` ask for confirmation on production connections
- MongoDB and CouchDB completion from their documentation: methods with signatures, query and update operators, aggregation stages and expressions, each with a short description, ranked by the method you're in
- A one-minute demo video (`docs/demo.mp4`), recorded live by the new `demo` screenshot scene

### Changed

- The README shows the demo video instead of a gallery of screenshots

## [0.8.2] - 2026-11-19

### Fixed

- DuckDB files couldn't be opened on Windows ("The process cannot access the file because it is being used by another process"): each DataBug session opened its own copy of the database, and Windows refuses a second lock on the file even from the same app. Sessions on the same file now share one open database, each with its own connection, and the file is released when the last one closes

## [0.8.1] - 2026-11-19

### Changed

- DuckDB is now 2.0.0 (was 1.5.6), so DataBug opens database files written by DuckDB 2.0. Connecting asks you to download the new library once (about 40 MB on macOS), and the old one is deleted afterwards. Files DataBug changes are then in DuckDB 2.0's format, which DuckDB 1.x can't open

## [0.8.0] - 2026-11-19

### Added

- Rename a connection in place from the explorer: right-click → *Rename…*, or `F2` over its row

### Changed

- The connection button only opens its menu while connected. Clicking it while signed out connects once with the saved credentials and opens the menu when that works
- Explorer connection rows no longer spell out the engine and state ("sql server · connected"): the logo shows the engine and the dot the state. The tooltip still has both
- Closing DataBug disconnects from every database first

## [0.7.0] - 2026-11-18

### Added

- Putting the cursor on a name softly highlights its other uses in the console (by token, so matching text in strings, comments and keywords isn't highlighted)

### Changed

- New layout for the toolbar. The top bar holds the connection button, which shows the console's database and schema and opens a menu with the database and schema pickers and the connection's consoles, plus settings and theme. Run, Explain, Cancel, the commit mode (*Auto-commit* / *Manual commit*), Commit, Rollback and Format sit in a bar above the editor. Every control is the same height with the same corners and border, Run is the one filled button, *PRODUCTION*, *Read-only* and *Transaction open* are pills, and the icons are drawn instead of emoji so they look the same on every platform
- **Run** runs the selected code, or the whole console when nothing is selected (the separate *Run script* button is gone). `Ctrl/⌘ + Enter` still runs just the statement at the cursor; `Ctrl/⌘ + Shift + Enter` does what Run does
- On SQL Server, Run sends each batch between `GO` lines as one request, as SQL Server Management Studio does, instead of one statement at a time, so a script with `DECLARE`, temp tables or `SET` options runs as a whole

### Fixed

- A script starting with an invisible byte-order mark (common in files saved on Windows) hid its leading `DECLARE`, so SQL Server ran it one statement at a time
- Oracle and Db2 blocks were run one `;` at a time: `DECLARE … BEGIN … END;` and `BEGIN … END;` blocks, procedures, functions and triggers now run whole, and packages up to a `/` line. A PL/SQL `BEGIN … END` block (or T-SQL `BEGIN TRY`) is no longer mistaken for the start of a transaction
- Selecting a single letter (or a few) by dragging in the editor works; before, a drag shorter than about 6 px counted as a click and selected nothing

## [0.6.1] - 2026-11-18

### Changed

- Releases are cut only on request (the *Cut release* workflow, run by hand); pushes to `main` no longer release on their own, and the release commit and tag are pushed together so a release can't be left half-made

### Fixed

- Right-clicking a selection in the editor no longer clears it, so *Cut* and *Copy* in the menu act on what you selected
- The connection dialog's checkboxes (*Save in system keychain*, *Trust server certificate*, *Production*, *Read-only*, schema list) match the rest of the dialog and sit apart from the fields next to them
- More room around the *Port* label in the connection dialog

## [0.6.0] - 2026-11-18

### Added

- Right-click menu in the editor: Cut, Copy, Paste, Select all, Run statement or selection, Run script, Go to definition, Find, Format and Toggle comment
- Output messages can be selected and copied, and right-clicking one copies the message, its SQL, the line or the whole output

### Changed

- The consoles list now holds only consoles you haven't closed: the ones open now and the ones still open when DataBug last quit. It moved from the welcome screen and the tab bar to a consoles button in the toolbar (next to the schema picker), shown while the connection is signed in. Closing a tab removes its console; `Ctrl/⌘ + Shift + T` still brings back the last one closed during this run
- Every text field (table editor, CSV import, rename, find and replace, Find in database, result and history filters, schema and database pickers) uses the same style as the new-connection dialog instead of a black box
- README: dropped the comparisons to DataGrip

### Fixed

- Dragging a selection in the editor past its top or bottom edge now keeps scrolling, so the cursor follows the pointer instead of stopping at the edge
- Schema compare's difference count ("6 differences") no longer splits across two lines when the toolbar is narrow
- README screenshots updated for the new connection dialog, logos, explorer refresh button, consoles button and text fields, with new ones for the engine list, the consoles list and go to definition

## [0.5.0] - 2026-11-18

### Changed

- Oracle, IBM Db2 and Spark SQL are now in every download instead of being opt-in build features, so they no longer show "not in this build". The ODBC driver manager is built in (unixODBC compiled in on macOS and Linux, Windows' own ODBC), so DataBug still starts without any vendor software; connecting needs Oracle Instant Client or the engine's ODBC driver, as before
- Every engine now shows its real logo: Oracle, IBM Db2, DuckDB, Cassandra, CockroachDB, TimescaleDB, QuestDB, InfluxDB, Spark and H2 replace DataBug's two-letter tiles (sources and licenses in `assets/logos/SOURCES.md`). The Windows installer removes the old tiles once so the new logos show up after an update

## [0.4.0] - 2026-11-18

### Added

- Go to definition: `Ctrl/⌘ + B`, `Ctrl/⌘ + click`, or `Control + F` on macOS on the name of a procedure, function, trigger or view opens its source in a new console (a table opens its DDL)
- A *Sponsor* button on the GitHub repository and a Sponsor section in the README, for anyone who wants to support DataBug
- A refresh button in the explorer header (left of Find) reloads the current database: the open console's, or the one selected in the explorer
- Right-click a tab to close it, the other tabs, the tabs to its left or right, or all tabs
- Closed consoles are kept (with their connection and schema, across restarts) and listed behind the clock button next to the tabs and on the welcome screen; click to reopen, × to delete. `Ctrl/⌘ + Shift + T` reopens the last one closed. Empty consoles aren't kept
- Each console has its own schema (and database, when a connection shows several), shown and switched from the toolbar. It drives completion, inspections and go to definition, and the session's schema on engines that have one (`search_path`, `USE`, `CURRENT_SCHEMA`, `SET SCHEMA`)

### Changed

- The new-connection dialog picks the database type from a dropdown with each engine's logo and name, grouped by kind, instead of a grid of tiles, and its text fields are the same size and style as that dropdown, with their labels lined up
- On Linux, DataBug draws its own title bar: minimize, maximize and close (an ×) match the app, the toolbar drags the window and double-clicking it maximizes, and the edges resize it

### Fixed

- SQL Server: a script that declares variables (`DECLARE` / `SET` / `EXEC … @x`) ran one statement at a time, so later statements lost the variables. A batch with `DECLARE`, or one that creates or alters a procedure, function, trigger or view, now runs as one request

## [0.3.7] - 2026-11-18

### Changed

- Bump mongodb from 3.10.0 to 3.10.1 in the compatible group (#16)

## [0.3.6] - 2026-11-13

### Changed

- Record why the rand 0.7 advisory doesn't apply

## [0.3.5] - 2026-11-13

### Fixed

- The Windows one-line installer failed with "exit code 5" when DataBug was open or had been installed for all users. It now closes DataBug first (and lets setup close it), updates an existing install where it is, says when you're already up to date, verifies the download's checksum, times out instead of hanging on a stalled connection, and explains failures with the relevant lines of the setup log

## [0.3.4] - 2026-11-13

### Changed

- Snappier UI, especially on Windows: frames are shown as soon as they're drawn instead of queueing behind vsync (which made the hover highlight trail the mouse with high-polling mice and touchpads), and scrolling is immediate instead of animated
- The dot on a connection's icon is solid green while connected and a grey ring when disconnected

## [0.3.3] - 2026-11-13

### Security

- Upgraded the SQL Server driver (tiberius 0.13), whose TLS stack (rustls 0.21) accepted distrusted intermediate certificates and could be downgraded, and the bundled SQLite (rusqlite 0.42, SQLite with the fix for RUSTSEC-2026-0459). Also upgraded mysql_async (0.37, drops an unsound LRU cache) and zip (9)
- Passwords inside SQL (`PASSWORD '…'`, `IDENTIFIED BY …`, `SECRET = '…'`, MongoDB `pwd: …`) are masked before statements are saved to the query history
- CI now runs `cargo audit` and clippy with warnings as errors

### Fixed

- Editing rows on SQL Server turned characters outside the database's code page (é, 李, emoji) into `?`; string literals for SQL Server now use `N'…'`
- A result with more than 4 GB of text could crash DataBug; it now stops storing rows at that size and shows "result too large". Release builds also check integer overflow
- Failed saves of connections, settings, projects, history or the schema cache (full disk, permissions) were ignored; DataBug now shows a message
- After disconnecting, a connection could still show green dots; a connection the server had dropped could also still look connected

### Changed

- Connection dots follow the real connection state: the status dot is green only while signed in (amber while signing in), and the connection-color dots on the icon, toolbar and tabs turn into hollow rings when you're disconnected

## [0.3.2] - 2026-11-13

### Changed

- Double-clicking a table or view in the explorer (and running a procedure without parameters) shows only the results; the query is no longer added to the console
- Redesigned *Filter objects* field: search icon, clear button, Esc clears it
- *New project* / *Rename project* open a card with the name field focused and *Cancel* next to *Create*; the field no longer grabs focus back after you click elsewhere

## [0.3.1] - 2026-11-13

### Fixed

- The explorer no longer slows the whole window down on databases with thousands of tables, views or routines: it lays out only the rows on screen (about 0.1 ms per frame with 20,000 tables, down from 22 ms)

## [0.3.0] - 2026-11-05

### Added

- New engines: CockroachDB, TimescaleDB, QuestDB and H2 (PostgreSQL protocol, each with its own introspection), DuckDB (embedded), Apache Cassandra (CQL), CouchDB (Mango queries in shell syntax) and InfluxDB (InfluxQL, Flux and line protocol), all in the default build
- Opt-in drivers for Oracle (`oracle` feature, needs Oracle Instant Client), IBM Db2 (`db2`) and Spark SQL through its Thrift server (`spark`), both over ODBC; not yet tested against a live server
- The new-connection dialog groups engines by type (relational, analytical, document, wide-column, time series, distributed) and has the fields each engine needs: Oracle service name or SID, DuckDB file, Cassandra keyspace, InfluxDB organization, bucket and token, ODBC driver and options, H2 database path
- Monogram icons for the new engines, with the source and license of every logo in `assets/logos/SOURCES.md`
- Legal notices: a NOTICE file and a Disclaimer section in the README (use at your own risk, no warranty, not responsible for anything that happens from using DataBug, no affiliation with JetBrains or database vendors), a short notice in the app and installers, and LICENSE/NOTICE shipped with every download

### Changed

- DuckDB is no longer built into DataBug. Choosing DuckDB in the new-connection dialog offers *Download DuckDB*, which fetches DuckDB's official library (1.5.6) from its GitHub releases, checks it against a pinned SHA-256 and loads it when you connect; `DATABUG_DUCKDB_LIB` uses a library you already have. The download is about 13–41 MB depending on the platform, and DataBug itself is much smaller (27 MB instead of 72 MB on macOS)
- TLS for Cassandra moved to the opt-in `cassandra-tls` feature, so the default build needs no C crypto library; without it, choosing *Require* for Cassandra gives an error instead of connecting
- The macOS/Linux one-line installer now updates an existing install in place and says so ("Updating 0.1.0 → 0.2.0"), or reports that you're already up to date without downloading anything; `--force` reinstalls
- The welcome screen no longer offers "Open console on …" for the first saved connection

### Fixed

- The one-line installer on macOS could fail to reopen DataBug with `_LSOpenURLsWithCompletionHandler() failed with error -609` when DataBug was open during the install. It now waits for DataBug to close, registers the new copy with macOS, and retries the launch
- Postgres: when a result stopped at the row limit, the cancel request for the rest of it could cancel the next statement instead

## [0.2.0] - 2026-11-04

### Added

- In-app updates: DataBug checks GitHub for new releases and offers *Update and restart*, which downloads the new version, verifies its checksum, installs it and reopens; automatic checks can be turned off in settings. Coming from 0.1.0, install this release manually once; later updates install from inside the app
- Row editing in the results grid: select whole rows, delete them, add new rows or duplicate one, and save everything with Submit
- Contributing guide, code of conduct, security policy, issue and pull request templates

### Changed

- Double-clicking a table in the explorer opens its rows without expanding it
- Redesigned explorer header: icon buttons for Find and New connection, and a project switcher
- Building from source needs Rust 1.89 or newer (the dependencies already required it; 1.81 was listed before)
- README screenshots updated, with new ones for multiple databases, find and replace, and themes
- SQL Server marked as tested against a live server

### Fixed

- A failed sign-in was retried automatically, which could lock an account. DataBug now signs in once, shows the error, and only tries again when you ask (Retry, Connect, Refresh schema, running a query or editing the connection)

## [0.1.0] - 2026-11-04

First public release.

### Added

- Drivers for PostgreSQL, MySQL / MariaDB, SQL Server, SQLite and MongoDB, with schema introspection, streamed results, query plans and server-side cancel
- Schema explorer with tables, views, materialized views, procedures, functions, triggers, sequences, synonyms, events and SQL Server CLR objects, and a per-connection schema picker
- Several databases per PostgreSQL, SQL Server and MongoDB connection, each browsable as its own node
- Schema-aware SQL editor with completion, inspections, formatting and rename refactoring
- VS Code-style find and replace in the editor (match case, whole word, regex), and *Find in database* across object names, columns, definitions and table data
- Running procedures and functions from the explorer (`EXEC`, `CALL`, `SELECT` templates), and completion of procedures after `EXEC` / `CALL`
- Virtualized results grid with sorting, filtering, in-place editing and export
- Table editor, schema compare with migration DDL, ER diagrams and CSV import
- Projects with their own ordered connection lists; drag connections to reorder; disconnect and reconnect while keeping a connection listed
- Six built-in themes (Dark, Light, Midnight, Forest, Paper, High contrast) with per-theme color customization
- Production and read-only flags, confirmation for dangerous statements, manual transactions
- Installers: macOS DMG, Windows setup, Linux install script, and one-line installers

### Changed

- PostgreSQL connections with no database set now use the default `postgres` database

### Removed

- The built-in sample database from the welcome screen and explorer

### Fixed

- Editor text appeared grey in the light theme

[Unreleased]: https://github.com/hayes-roach/DataBug/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/hayes-roach/DataBug/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/hayes-roach/DataBug/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/hayes-roach/DataBug/releases/tag/v0.1.0
