# `conn/secrets.rs`

`conn/secrets.rs` — the real, keyring-backed `SecretStore` behind `core::secrets`, plus the
`load_connections`/`save_connections`/`forget_connection` wrappers every connection save routes
through and the process-level `last_hydration` they share. It arrived here from `schemaic-app`
unchanged; what it decides — `classify_get`/`classify_delete` as free functions, why a refused
delete is reported only for a secret this process actually read a value out of — is written up
under `core/secrets.rs`, beside the pure half it serves.
**`load_connections` no longer reads the keyring**; a connection's secrets are read the first
time something needs them (why, and what it did to the save path, is under `core/secrets.rs`).
The load only migrates legacy plaintext — `plaintext_on_disk`, then `sanitize_file`, the save,
clearing the `.bak` that still holds the plaintext, and `absorb_stored` — since that is a
question about the file and can stay eager, and it queues no startup `KeyringUnreadable` notice
any more. **`secret(id, kind)` is the read, and it is blocking — for as long as a keychain prompt
stands open — so it runs on a worker, with one exception**: the app's `with_saved_password`,
which a terminal client's or a backup's launch calls on the UI thread because the launch builds
its command synchronously; it is answered from the cache in practice, the client opening on a
connection whose tree has already connected (`app/overview.md`). It answers from `last_hydration`'s cache
first; otherwise it takes a separate `read_lock`, asks the cache again under it, reads the
keyring and `record`s the answer. **The two locks are deliberate.** `last_hydration` is never
held across a keyring read, because the app's saves take it on the UI thread and a read can sit
behind a prompt for as long as the user leaves it; `read_lock` is what serialises the reads, so
two workers asking for the same secret raise one prompt, the second finding the first's answer.
An `Err` is not cached, so the next use asks again — the keyring may have been unlocked
meanwhile. `secret_unprompted` is its sibling for a read nobody asked for, the health ping's on
its timer: a secret already marked unreadable this session returns the cached error rather
than reading again, or a locked keyring or a declined macOS prompt would be raised anew on every
tick; the next read the user makes happen asks again. The rest is for the app's two kinds of
caller: `known(id, kind)` is the cache alone, for the UI thread, which hands a miss to a worker;
`fill(conn, kinds)` fills a worker's **copy** about to connect, stopping at the first secret the
keyring would not give; `deliver(conn, kinds)` hands what was read to the connection **in the
saved list**, on the UI thread, marking it read (`Hydration::deliver`); and
`unreadable_notice(id)` is the `KeyringUnreadable` notice for one connection's unread secrets.
`save_connections` holds the hydration lock for the whole save, because a read recorded between
its `sanitize_file` and its `absorb_stored` would be overwritten by this save's copy — and
taking it never waits on a prompt, since no keyring read holds it.
**`load_connections_readonly` is that wrapper's headless twin, and the difference is that it
reports instead of repairing.** The app's load self-heals — a `connections.json` still carrying
legacy plaintext is migrated into the keyring and the on-disk copy rewritten blanked — which a
one-shot `schemaic query` must not do as a side effect while the GUI may be running and about to
save its own copy — nor the AI panel's `--mcp-serve` subprocess, which runs *while* the GUI is,
and reads its whole connection this way (`app::ai::keyring_connection`). So it reads through `persist::read_connections_unrecovered` (for that
function's own reasons) and hands back the `ConnectionsFile` **unhydrated** — `list` shows no
secret — and `hydrate_for_cli(conn, supplied)` fills in only the one connection a command runs
against, and only the secrets it will use, through `core::secrets::hydrate_connection`, returning the strings the caller puts on
stderr: `Hydration::cli_notice`, and one saying this connection's secrets are still plaintext
in `connections.json` and to open Schemaic once. It used to hydrate every saved connection —
a keyring round trip per secret the command would never use — and a locked keyring then
reported all of them in the app's Markdown `notice`, which tells the user to leave form fields
blank. `supplied` is what the caller got another way, `DbPassword` under `--password-stdin`,
and the keyring is not asked for it at all. It never touches
`last_hydration`, which exists to stop a later *save* deleting a secret it never read, and
there is no later save here. An unmigrated file still works — the plaintext it carries hydrates
a connection exactly as a keyring entry would — it simply stays plaintext.
The target-gated keyring backends
came with it and are in this crate's manifest now — no longer the `keyring` 3 crate but
`keyring-core` 1, the API, and one store crate per OS: `windows-native-keyring-store` (Credential
Manager), `apple-native-keyring-store` with `keychain` (the login keychain), and on Linux the
**pure-Rust** `zbus-secret-service-keyring-store` (`rt-default`, `crypto-rust`) and not
`dbus-secret-service-keyring-store`, which pulls `libdbus-sys` and would put a C system library
into the portable glibc-2.31 zigbuild the tarball and the AppImage are built from.
`schemaic-app`'s manifest keeps a two-line pointer where those blocks used to be. **What forced
the move off `keyring` 3 was RUSTSEC-2026-0724**: keyring 3.6.3 reached the Secret Service
through `secret-service` 4 on zbus 4, which stops reading a connection at a header field it does
not know, and the fix exists only in zbus 5.19.1 and 6.9 — no 4.x release carries it. The new
Linux store is on zbus 6.9, and `deny.toml`'s ignore for the advisory is gone with the last zbus 4
(the other holder was the vendored floem's file dialogs — *Floem 0.2 gotchas*). **Secrets saved
before the move are the same entries**, because each store names one as keyring 3 did, under the
same constant service `schemaic` and the same accounts: on Windows the target name
`{user}.{service}` (the default store's delimiters), Enterprise persistence and UTF-16 — verified
live both ways, a keyring-3 write read by the new store and the reverse; on Linux a search on the
`service` and `username` attributes, which keyring 3's items carried beside a `target="default"`
the search ignores; on macOS a generic password per service and account in the login keychain.
The Linux and macOS halves were checked against the crates' source, not on a live machine.
`native_store()` builds the OS store **afresh for every keyring operation**, and
`entry(account)` is `Entry::new_in_store` in it; the store is dropped with the entry, as keyring 3
connected per operation. **Never keep one for the process — it was kept, and it broke twice.**
The move first built the store once and held it in a `Mutex<Option<Arc<CredentialStore>>>`. On
Linux a store is a session-bus connection plus a Secret Service session negotiated with the
provider, which the provider's process holds: a provider that restarted mid-session (KeePassXC
closed and reopened, `gnome-keyring-daemon` restarted) left every later read and write failing
until Schemaic restarted, each changed password kept in plaintext by `sanitize_file`'s fallback
meanwhile. And `zbus-secret-service-keyring-store` guards its connection with a mutex held across
`unlock_all`'s unlock prompt, so a save on the UI thread waited behind another thread's prompt and
the window froze (release review v0.41.0, SA-L1-01 and SA-L1-02). Windows' and macOS's stores hold
no session, so keeping one bought nothing there either. A fresh store also gives a keyring daemon
not up yet its chance at the next call — the same "ask again" an unread secret gets — and means
`save_connections`' keyring calls share no store with a read on another thread.
`build_native_store()` is one function per OS behind a `cfg`; any other platform gets
`keyring_core::Error::NotSupportedByStore`, which is the plaintext fallback.
`classify_get`/`classify_delete` match `keyring_core::Error::NoEntry` as their *no secret here*.
**zbus must stay on its own runtime (`rt-default`, never `rt-tokio`), and for a long time it was
not.** Under rfd 0.14, floem's `rfd-tokio`
feature turned on `rfd/tokio` → `ashpd/tokio` → `zbus/tokio`, cargo unifies features across the
build, and zbus's `tokio` backend won — so every blocking keyring call on Linux ran
`Runtime::block_on` on a runtime zbus kept, and Tokio panics when that happens on a thread
already driving one. This
entry and the manifest both used to say the opposite ("blocks on its own executor rather than
nesting a tokio runtime"), and `schemaic query -c <conn>` exited 101 on Linux with zbus's
"Cannot start a runtime from within a runtime" (issue #1): `cli::run::main` does everything
inside `rt.block_on(dispatch(..))`, and `hydrate_for_cli` → `KeyringStore::get` ran there.
`schemaic list` reads no secret and never tripped it; the GUI then read the keyring from its UI
thread, which drives no runtime; Windows' Credential Manager is synchronous. **So
`KeyringStore::{get,set,delete}` each run their whole body, `entry()` included — and with it
the store's build — through
`off_runtime`**, a `std::thread::scope` thread with no runtime context whatever the caller's,
whose panic is resumed on the caller. It runs off the caller's runtime but on its time:
`off_runtime` joins, so the caller waits for the build's D-Bus round trip as for the operation's. It is fixed at this boundary rather than at the CLI's call
site so that no caller, present or future, can trip it; the price is a thread spawn per secret,
against the per-secret cost it sits beside — on Linux a session-bus connect and a Secret Service
session as well as the operation's own round trip, as under keyring 3. Don't "simplify" it back to a direct call because the
GUI works without it — **nor because zbus is on its own runtime now.** The same `rfd-tokio` was
silently killing every Linux file dialog (*Floem 0.2 gotchas*), and the switch to
`rfd-async-std` that fixed those gave the keyring's zbus the backend its manifest asked for; the
dialogs have since left zbus altogether (rfd 0.18, the vendored floem's `PATCHES.md` entry 12),
so the keyring store is now the zbus user this rule is about. `off_runtime` stays
regardless, because "a keyring call never runs on the caller's thread" should not rest on a
backend any dependency in the build can flip back.
`a_keyring_call_made_inside_a_runtime_does_not_start_one_on_its_thread`
runs a nested `block_on` inside an outer one through `off_runtime`, and with `off_runtime`
stubbed to `f()` it panics with the issue's exact message. It is why `tokio` is a
dev-dependency here, and only that. `zbus_is_not_on_its_tokio_backend` pins the backend itself:
it `include_str!`s the workspace `Cargo.lock` and fails if zbus's resolved dependency list names
`tokio` — the outcome of feature unification across the whole build, which no single manifest
shows. It checks every `zbus` the lock resolves, not the first, since a second major version
can sit alongside and either one on `tokio` is the bug — today 6.9.0 under the keyring store and
5.19.1 under `app::notify`'s `notify-rust`.
**The move took this file out of the UI crate's source-gate census for a while**, and it is
back in: `source_gate::workspace_sources()` lists `schemaic-conn` with a floor of its own (2),
and `the_wider_scan_reaches_the_keyring_store` asserts this file is among what it reads —
`ui/source_gate.rs` has the per-label floors.
