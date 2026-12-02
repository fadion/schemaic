# `schemaic-cli`

`schemaic-cli` — Schemaic without a window: `schemaic list` / `databases` / `ping` / `tables` /
`describe` / `sample` / `search` / `statements` / `indexes` / `sizes` / `locks` / `sessions` / `kill` / `vars` / `users` / `grants` / `query` / `explain` / `export` / `dump` / `compare` / `apply` / `exec` / `import` / `mcp` / `version` / `completions` / `help`, so a person or an agent can run SQL against a saved connection with the app closed and without being
handed a credential — or, with `--url`, against one given on the command line and never saved,
for a container or CI job with no Schemaic setup (`cli/args.md`, `cli/run.md`). It also holds the **MCP server** (`mcp.rs`), which has two ways in — the
app's `--mcp-serve` for the AI panel, and `schemaic mcp -c <conn>` for any MCP client. Its whole
dependency list is `schemaic-core`, `schemaic-conn`, `schemaic-db`, `clap`, `clap_complete` (default features off, for `completions`), `serde_json`, `tokio`
(with `io-util` and `io-std`, for that server's stdin/stdout loop, and `signal`, for the Ctrl+C
that ends `--watch`) and `tokio-util`, plus, on Windows only, `windows-sys` 0.61
(`Win32_System_Console`, the version the app already pins, so no new crate version entered the
lock file), for the console mode `--watch`'s redraw has to turn on (`cli/watch.md`) — **no
floem**, which is what splitting `schemaic-conn` out of `schemaic-app` was for. It is a **library** with two front ends, because the front ends differ per
platform. On Linux and macOS the `schemaic` binary takes an argv branch into `run::main` before it
builds a window, the shape `--mcp-serve` already had, so the CLI *is* the app's own executable —
deliberately so on macOS, where the keychain binds an item's ACL to the creating application and a
second binary would prompt for every password the GUI had stored. That was observed on macOS
26.7.2 with a debug build: once the GUI had read a MariaDB password and been given *Always allow*,
`schemaic query` through the `~/.local/bin` link Settings installs answered three runs in about a
second each with no dialog, where before the grant every run raised one. The grant follows the
binary, not the path — each rebuild was asked again at the next GUI launch — and whether an update
of the unsigned release `.app` keeps it was not checked (`core/secrets.md` records an update that
asked again). On Windows the app is
`windows_subsystem = "windows"` and therefore has no console to print to, so a second,
console-subsystem binary is built from this crate and shipped beside it as `schemaic.com`:
`PATHEXT` is `.COM;.EXE;…`, so a bare `schemaic` at a prompt resolves to the CLI while shortcuts,
the Start menu and Explorer keep launching the GUI. It is an ordinary PE — nothing about the DOS
`.com` format is involved — and the arrangement was checked on Windows 11 with the real binaries.
**A bare `schemaic` resolves only once its directory is on `PATH`, though, and of the installs
only the `.deb`/`.rpm` (in `/usr/bin`) puts it there** — so on Windows and macOS the CLI shipped
reachable only by its full path. Settings → General → Command line → **Install** closes that, on a
click and never at install time: `core::cli_install` decides (the user `PATH` on Windows, a
`~/.local/bin` link elsewhere) and `app/install_cli.rs` writes. **Remove** beside it undoes that,
and on Windows so does the Velopack uninstall hook. On a `.deb`/`.rpm` the row says where the
command already is and greys Install out, rather than offering a link it would not make.
The command surface was verified end to end against a live MariaDB; `databases` and the
no-database hint against MySQL 8.4 and PostgreSQL 16.
