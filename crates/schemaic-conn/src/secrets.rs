//! OS-keyring-backed [`SecretStore`] plus the connection load/save/forget
//! wrappers the app uses so `connections.json` never persists a plaintext
//! secret.
//!
//! The pure transforms (hydrate / sanitize / forget) live in
//! [`schemaic_core::secrets`]; this module supplies the real store (the OS
//! keyring) and threads it through [`persist`]'s file I/O. Every keyring
//! operation is best-effort: any backend error maps to a graceful miss/failure
//! so a machine with no working keyring degrades to the legacy plaintext path
//! rather than breaking (see [`schemaic_core::secrets::sanitize_file`]).

use std::sync::{Arc, Mutex, OnceLock};

use keyring_core::{CredentialStore, Entry};
use schemaic_core::connection::Connection;
use schemaic_core::persist::{self, ConnectionsFile, Saving};
use schemaic_core::secrets::{self, Hydration, SecretKind, SecretStore, StoreError};

/// Keyring service name under which all of Schemaic's secrets are grouped; the
/// per-secret account string comes from [`schemaic_core::secrets::account`].
const SERVICE: &str = "schemaic";

/// The real secret store: the OS keyring (Windows Credential Manager / Secret
/// Service / Keychain, per the target-gated store crate — [`native_store`]).
pub struct KeyringStore;

/// The OS's credential store, **built afresh for every keyring operation** and
/// dropped with it — as keyring 3 connected per operation.
///
/// **Never one store for the process.** On Linux a store is a session-bus
/// connection plus a Secret Service session negotiated with the provider, and
/// the provider's process is what holds that session. A store kept for the
/// process outlived a provider that restarted (KeePassXC closed and reopened,
/// `gnome-keyring-daemon` restarted), and every read and write after that
/// failed until Schemaic restarted — each changed password left in plaintext
/// by `sanitize_file`'s fallback meanwhile. And the store guards its one
/// connection with a mutex it holds across the provider's unlock prompt, so a
/// save on the UI thread waited behind another thread's prompt and the window
/// froze. Release review v0.41.0, SA-L1-01 and SA-L1-02. A fresh store per
/// operation also gives a daemon that was not up yet its chance at the next
/// call, the same "ask again" a locked keyring gets from [`secret`].
///
/// Called only from inside [`off_runtime`], so the build runs off the
/// caller's runtime — but on its time: `off_runtime` joins, so the caller waits
/// for the build's D-Bus round trip like the operation's own.
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    build_native_store()
}

/// Windows Credential Manager. Its default store names a credential
/// `{user}.{service}` — keyring 3's target name, so entries saved before the
/// move are the same entries.
#[cfg(windows)]
fn build_native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()? as Arc<CredentialStore>)
}

/// Secret Service over zbus, on zbus's own runtime (never its `tokio` one —
/// `zbus_is_not_on_its_tokio_backend`). It searches on the `service` and
/// `username` attributes alone, which keyring 3's items carry beside a
/// `target` attribute, so those still match.
#[cfg(target_os = "linux")]
fn build_native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(zbus_secret_service_keyring_store::Store::new()? as Arc<CredentialStore>)
}

/// The login keychain, a generic password per service and account — as
/// keyring 3 stored it.
#[cfg(target_os = "macos")]
fn build_native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()? as Arc<CredentialStore>)
}

/// Anywhere else there is no keyring, and every secret takes the plaintext
/// fallback `sanitize_file` keeps for a machine without one.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn build_native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Err(keyring_core::Error::NotSupportedByStore(
        "no OS keyring on this platform".into(),
    ))
}

/// An entry for `account` under [`SERVICE`] in [`native_store`].
fn entry(account: &str) -> keyring_core::Result<Entry> {
    Entry::new_in_store(&native_store()?, SERVICE, account)
}

/// **The classification the whole secret-protection scheme rests on**, as a
/// function of the backend's answer alone.
///
/// `Ok(None)` and `Err` are not interchangeable and collapsing them destroys
/// credentials: `sanitize_file` deletes the stored entry on the first and must
/// not on the second. `NoEntry` is the only error that means *there is no secret
/// here*; everything else — a locked keyring, a denied prompt, a platform
/// failure — means *we could not read it*.
///
/// It is a free function so it can be **tested**, which is the whole reason it
/// was pulled out of the method. Core pins both consequences of this
/// classification, but only ever against a `FakeStore` that reports errors
/// correctly by construction — collapse the match here and every one of those
/// tests still passes, which is exactly the shape CLAUDE.md's TDD rule warns
/// about, with the seam at a trait impl rather than a function call.
fn classify_get(answer: Result<String, keyring_core::Error>) -> Result<Option<String>, StoreError> {
    match answer {
        Ok(p) => Ok(Some(p)),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(e) => Err(StoreError(e.to_string())),
    }
}

/// Whether a delete left the entry **definitely gone**, from the backend's
/// answer alone. [`classify_get`]'s rule in the other direction: a missing entry
/// is the outcome the caller wanted, and anything else is the store failing to
/// answer — which must not read as a success, or a password the user cleared
/// comes back on the next launch.
fn classify_delete(answer: Result<(), keyring_core::Error>) -> bool {
    matches!(answer, Ok(()) | Err(keyring_core::Error::NoEntry))
}

/// Run a keyring operation on a thread of its own, **never on the caller's**.
///
/// The Linux backend is zbus. While floem's `rfd-tokio` feature put zbus on its
/// `tokio` backend, every blocking keyring call ran `Runtime::block_on` on a
/// runtime zbus kept for itself, and Tokio refuses that on a thread already
/// driving a runtime: the GUI reads the keyring from its UI thread, which drives
/// none, but the headless CLI reads it inside its own `block_on`, and `schemaic
/// query` exited 101 on every Linux desktop (issue #1). zbus is on its own
/// runtime now (`zbus_is_not_on_its_tokio_backend`), and this stays anyway: a backend
/// is a feature any dependency can flip, and the rule does not depend on it.
/// The GUI's reads now come from Tokio's blocking pool too ([`secret`] is
/// called at connect time), whose threads carry the runtime's context — so the
/// GUI is no longer the caller this was never needed for.
///
/// A plain scoped thread has no runtime context, whatever the caller's, so the
/// answer here does not depend on who is asking — which is the point of doing it
/// at this boundary rather than at the one caller that tripped it. It costs a
/// thread spawn per secret, against a D-Bus round trip per secret.
fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        s.spawn(f)
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

impl SecretStore for KeyringStore {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError> {
        off_runtime(|| {
            let entry = entry(account).map_err(|e| StoreError(e.to_string()))?;
            classify_get(entry.get_password())
        })
    }

    fn set(&self, account: &str, secret: &str) -> bool {
        off_runtime(|| entry(account).and_then(|e| e.set_password(secret)).is_ok())
    }

    fn delete(&self, account: &str) -> bool {
        off_runtime(|| {
            let Ok(e) = entry(account) else {
                return false;
            };
            classify_delete(e.delete_credential())
        })
    }
}

/// What this process has learned about the keyring: which secrets were read,
/// which could not be, and what the keyring holds.
///
/// Process-level because the save path can't reach the reads: [`save_connections`]
/// is called from the read-only toggle, the active-connection switch, `save_conn`
/// and the delete path, and the reads happen on whichever worker connects. Without
/// it a save cannot tell "the user cleared this password" from "nobody read it",
/// and the first reading deletes it.
///
/// **Never held across a keyring call**: a read can sit behind a macOS prompt for
/// as long as the user leaves it, and the app's saves take this lock on the UI
/// thread. [`read_lock`] is what serialises the reads themselves.
fn last_hydration() -> &'static Mutex<Hydration> {
    static H: OnceLock<Mutex<Hydration>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(Hydration::default()))
}

/// Held across a keyring read, so two workers asking for the same secret at once
/// raise one prompt rather than two — the second finds the first's answer.
fn read_lock() -> &'static Mutex<()> {
    static R: OnceLock<Mutex<()>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(()))
}

/// [`last_hydration`], poison-safe. **`into_inner`, not a default**: a poisoned
/// mutex used to hand the save a *default* `Hydration` — nothing marked
/// unreadable — and the save then read every empty field as a password the user
/// had cleared and deleted it from the keyring. The failure direction of a lock
/// has to be "keep what we knew", not "know nothing".
fn hydration() -> std::sync::MutexGuard<'static, Hydration> {
    last_hydration().lock().unwrap_or_else(|e| e.into_inner())
}

/// Load saved connections **without reading the keyring** — each connection's
/// secrets are read the first time it is used ([`secret`], [`deliver`]), so a
/// keychain that asks per item after an update asks only for what is used.
///
/// If the file still carries legacy plaintext (first launch after upgrading, or
/// after a spell without a keyring), migrate it into the keyring and rewrite the
/// on-disk copy blanked — a one-time self-heal, and a question about the file
/// rather than the keyring, so it stays here. The returned list keeps those
/// values, which are now the keyring's too.
pub fn load_connections() -> ConnectionsFile {
    let file = persist::load_connections();
    if secrets::plaintext_on_disk(&file) {
        let mut slot = hydration();
        let sanitized = secrets::sanitize_file(&file, &KeyringStore, &slot);
        persist::save_connections(&sanitized.file, Saving::Replacing);
        // The pre-migration file (with plaintext secrets) was snapshotted to
        // `.bak` by that save — scrub it, and the `.corrupt` sibling with it, so
        // no plaintext credential lingers.
        persist::clear_connections_backup();
        slot.absorb_stored(&sanitized, &file);
        // The migration is the one save that can leave plaintext behind without
        // the user having done anything, so it reports on the startup channel.
        if let Some(notice) = sanitized.notice() {
            persist::queue_notice(notice);
        }
    }
    file
}

/// One saved connection's secret of `kind`, from what this process already
/// knows or else from the keyring — **blocking, and possibly for as long as a
/// keychain prompt stands open**, so never call it on the UI thread.
///
/// `Ok(None)` is no entry. An `Err` is a keyring that would not answer; it is
/// not cached, so the next use asks again (the keyring may have been unlocked
/// meanwhile).
///
/// What it reads is cached, and reaches the saved list only through [`deliver`]:
/// a value read here and never delivered is invisible to a save, which is what
/// keeps a save between the two from reading the empty field as a clear.
pub fn secret(id: u64, kind: SecretKind) -> Result<Option<String>, StoreError> {
    keyring_reader().secret(id, kind)
}

/// [`secret`] for a read **nobody asked for** — the health ping's, on a timer:
/// a secret the keyring has already refused this session is not asked for
/// again, or a locked keyring or a declined keychain prompt would be raised
/// anew on every tick. The next read the user makes happen asks again.
pub fn secret_unprompted(id: u64, kind: SecretKind) -> Result<Option<String>, StoreError> {
    keyring_reader().secret_unprompted(id, kind)
}

/// The lazy reads' state and store, apart so their decisions can be tested
/// against a store that counts its calls (release review S2-L6-05): the real
/// one is the process's [`last_hydration`] and [`read_lock`] over the OS
/// keyring, which no test may touch.
struct Reader<'a> {
    store: &'a dyn SecretStore,
    hydration: &'a Mutex<Hydration>,
    lock: &'a Mutex<()>,
}

fn keyring_reader() -> Reader<'static> {
    Reader {
        store: &KeyringStore,
        hydration: last_hydration(),
        lock: read_lock(),
    }
}

impl Reader<'_> {
    /// Poison-safe, as [`hydration`] is and for its reason.
    fn hydration(&self) -> std::sync::MutexGuard<'_, Hydration> {
        self.hydration.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn secret(&self, id: u64, kind: SecretKind) -> Result<Option<String>, StoreError> {
        if let Some(known) = self.hydration().known(id, kind) {
            return Ok(known.map(str::to_string));
        }
        let _reading = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // Asked again under the read lock: another worker may have just read it.
        if let Some(known) = self.hydration().known(id, kind) {
            return Ok(known.map(str::to_string));
        }
        let answer = self.store.get(&secrets::account(id, kind));
        self.hydration().record(id, kind, &answer);
        answer
    }

    fn secret_unprompted(&self, id: u64, kind: SecretKind) -> Result<Option<String>, StoreError> {
        {
            let h = self.hydration();
            if h.is_unreadable(id, kind) {
                return Err(StoreError(h.error.clone().unwrap_or_default()));
            }
        }
        self.secret(id, kind)
    }

    fn fill(&self, conn: &mut Connection, kinds: &[SecretKind]) -> Result<(), StoreError> {
        for &kind in kinds {
            let slot = match kind {
                SecretKind::DbPassword => &mut conn.password,
                SecretKind::SshPassword => &mut conn.ssh.password,
                SecretKind::SshPassphrase => &mut conn.ssh.key_passphrase,
            };
            if slot.is_empty() {
                *slot = self.secret(conn.id, kind)?.unwrap_or_default();
            }
        }
        Ok(())
    }
}

/// What this process already knows of a secret, without asking the keyring:
/// `Some(answer)` when it has been read, `None` when it has not.
///
/// For the UI thread, which must not wait on a keychain prompt: it uses this,
/// and hands a miss to a worker that calls [`secret`].
pub fn known(id: u64, kind: SecretKind) -> Option<Option<String>> {
    hydration().known(id, kind).map(|v| v.map(str::to_string))
}

/// Fill `conn`'s empty secrets of `kinds` from [`secret`] — for a **copy** a
/// worker is about to connect with, never the saved list (that is
/// [`deliver`]'s). Stops at the first secret the keyring would not give, and
/// returns its error.
pub fn fill(conn: &mut Connection, kinds: &[SecretKind]) -> Result<(), StoreError> {
    keyring_reader().fill(conn, kinds)
}

/// Hand what has been read of `conn`'s secrets of `kinds` to `conn` — **the one
/// in the app's saved list** — marking them read for the saves that follow
/// ([`Hydration::deliver`]).
///
/// On the thread that owns the list, in the same step as the write to it, so no
/// save can fall between the field being filled and the secret being marked.
/// A secret not read yet, or unreadable, is left empty and protected.
pub fn deliver(conn: &mut Connection, kinds: &[SecretKind]) {
    hydration().deliver(conn, kinds);
}

/// What to tell the user about secrets of `id` the keyring would not give —
/// `None` when every one it was asked for was read.
pub fn unreadable_notice(id: u64) -> Option<persist::Notice> {
    let h = hydration();
    let secrets = SecretKind::ALL
        .iter()
        .filter(|&&k| h.is_unreadable(id, k))
        .count();
    (secrets > 0).then(|| persist::Notice::KeyringUnreadable {
        secrets,
        error: h.error.clone(),
    })
}

/// [`load_connections`] for a front end that **must not write the file**.
///
/// The app's load self-heals: a `connections.json` still carrying legacy
/// plaintext is migrated into the keyring and the on-disk copy rewritten
/// blanked. A headless front end must not do that. The app may be running and
/// owns that file — a one-shot command rewriting it underneath a GUI that is
/// about to save its own copy is how a connection list gets lost — and a
/// migration is not something to perform as a side effect of `schemaic list`.
///
/// So this **reads without hydrating**, and [`hydrate_for_cli`] fills in the
/// one connection the command runs against, reporting instead of repairing.
/// Everything still works against an unmigrated file, because the plaintext it
/// carries hydrates the connection just as a keyring entry would; it simply
/// stays plaintext until the app is next opened.
///
/// It deliberately does not touch `last_hydration` either — that exists to stop
/// a later *save* deleting a secret it could not read, and there is no later
/// save here.
///
/// **And it reads through [`persist::read_connections_unrecovered`], not
/// [`persist::load_connections`]**, because the ordinary load is not read-only
/// either: it sweeps the orphaned `.tmp` on every healthy read — which is what
/// a save in flight looks like — and renames an unparseable primary to
/// `.corrupt`. An unparseable file is returned as an `Err` here for the caller
/// to report; repairing it is the app's job.
pub fn load_connections_readonly() -> Result<ConnectionsFile, String> {
    persist::read_connections_unrecovered()
}

/// Fill `conn`'s secrets from the keyring — **only this connection's**, and not
/// the kinds in `supplied` — returning what the caller puts on stderr.
///
/// One connection because a command runs against one: reading every saved
/// connection's secrets was a keyring round trip per secret it would never use,
/// and a locked keyring then reported all of them in the app's own wording.
pub fn hydrate_for_cli(conn: &mut Connection, supplied: &[SecretKind]) -> Vec<String> {
    let hydration = secrets::hydrate_connection(conn, &KeyringStore, supplied);
    let mut notices = Vec::new();
    if let Some(notice) = hydration.cli_notice() {
        notices.push(notice);
    }
    if hydration.needs_resave {
        notices.push(
            "this connection's secrets are still stored as plaintext in connections.json; \
             open Schemaic once to move them into the OS keyring"
                .to_string(),
        );
    }
    notices
}

/// Persist saved connections with their secrets stored in the keyring; the JSON
/// written to disk has every secret field blanked (unless the keyring was
/// unavailable, in which case the plaintext is kept so the credential isn't
/// lost).
/// Returns what the user has to be told about this save, once per session per
/// kind of problem — `None` when there is nothing to say, which is every save on
/// a machine whose keyring works.
///
/// Once per session because the alternative is a modal on every read-only
/// toggle and every connection switch for as long as the keyring is down, which
/// is a notice nobody reads.
///
/// `saving` travels straight through to [`persist::save_connections`]; see it
/// for why a save that *drops* a connection must not leave a `.bak`.
#[must_use = "a `Some` is what the user is told; dropping it is how this went unsurfaced before"]
pub fn save_connections(file: &ConnectionsFile, saving: Saving) -> Option<persist::Notice> {
    // Held for the whole save: a read landing in between would be recorded and
    // then overwritten by this save's copy. Taking it never waits on a prompt,
    // since no keyring read holds it (`last_hydration`) — and the save's own
    // keyring calls share no store with a read, so none waits behind another
    // thread's unlock prompt either (`native_store`).
    let mut hydration = hydration();
    let sanitized = secrets::sanitize_file(file, &KeyringStore, &hydration);
    persist::save_connections(&sanitized.file, saving);
    // A secret the user has since typed in is no longer unread; leaving it
    // marked would suppress the delete when they later clear it on purpose.
    hydration.resolve_against(file);
    // And a secret this save just *wrote* is one the store is now known to
    // hold, exactly as if it had been read. `Hydration::stored` used to be
    // pushed to by a load and by nothing else, so a password typed into a
    // connection that had none and cleared again in the same session had its
    // refused delete go unreported — and came back on the next launch.
    hydration.absorb_stored(&sanitized, file);
    drop(hydration);
    let notice = sanitized.notice()?;
    told_once(&notice).then_some(notice)
}

/// Has this notice not been shown yet this session?
///
/// Keyed on the whole notice rather than on a flag per kind, so a save that
/// starts carrying a *different* problem is still heard.
fn told_once(notice: &persist::Notice) -> bool {
    static SEEN: OnceLock<Mutex<std::collections::HashSet<persist::Notice>>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(notice.clone())
}

/// Forget a deleted connection's stored secrets. Returns whether they are all
/// definitely gone; `false` means the keyring would not answer and an entry may
/// outlive the connection — which matters, because ids are reused.
#[must_use = "a `false` is what the user is told; dropping it left the deleted \
              connection's secrets in the keyring for the next id to inherit"]
pub fn forget_connection(id: u64) -> bool {
    let gone = secrets::forget(id, &KeyringStore);
    if !gone {
        tracing::warn!(
            conn = id,
            "the OS keyring would not delete a removed connection's secrets"
        );
    }
    hydration().forget(id);
    gone
}

#[cfg(test)]
mod tests {
    use super::{classify_delete, classify_get, off_runtime};

    /// **A keyring call made from inside an async runtime must not start a
    /// runtime there** — issue #1. On Linux the keyring is zbus, and while
    /// floem's `rfd-tokio` feature unified zbus onto its `tokio` backend, its
    /// blocking API blocked on a runtime of its own; Tokio panics when that
    /// happens on a thread already driving one. `schemaic query` read the
    /// password inside its `block_on` and exited 101. The closure here is that
    /// nested `block_on`, without a keyring: called directly it panics exactly
    /// as the report did.
    #[test]
    fn a_keyring_call_made_inside_a_runtime_does_not_start_one_on_its_thread() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let got = outer.block_on(async {
            off_runtime(|| {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .expect("a runtime")
                    .block_on(async { 7 })
            })
        });
        assert_eq!(got, 7);
    }

    /// **zbus must not be on its `tokio` backend** — read off the lockfile, so
    /// the answer is what cargo resolved across the whole build rather than what
    /// any one manifest asked for.
    ///
    /// The Linux keyring store is zbus (`zbus-secret-service-keyring-store`), on
    /// zbus's own runtime (`rt-default`). On its `tokio` backend instead, a
    /// blocking keyring call runs `block_on` on a runtime zbus keeps for itself
    /// — issue #1, which [`off_runtime`] now also stands in front of — and any
    /// dependency can turn that backend on for the whole build: floem's
    /// `rfd-tokio` once did, and with it every Linux file dialog thread panicked
    /// ("there is no reactor running"), since under rfd 0.14 the dialogs reached
    /// the portal through zbus too. The vendored floem is on rfd 0.18 now, which
    /// has no zbus (`vendor/floem/PATCHES.md`, entry 12), so the keyring is what
    /// this guards; `notify-rust`'s zbus is in the lock and checked too. Nothing
    /// on Windows or macOS can notice a `tokio` zbus coming back; this can.
    #[test]
    fn zbus_is_not_on_its_tokio_backend() {
        let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"));
        // Every zbus in the lock, not the first: a second major version can be
        // resolved alongside, and either one on `tokio` is the bug.
        let zbuses: Vec<&str> = lock
            .split("[[package]]")
            .filter(|block| block.contains("\nname = \"zbus\"\n"))
            .collect();
        assert!(
            !zbuses.is_empty(),
            "zbus is in the lockfile — this guard is reading the wrong file"
        );
        for zbus in zbuses {
            let deps = zbus.split("dependencies = [").nth(1).unwrap_or("");
            let deps = &deps[..deps.find(']').unwrap_or(deps.len())];
            // `"tokio 1.x.y"` is how the lock names it once two tokios resolve;
            // the space keeps `tokio-util` and friends out of the match.
            assert!(
                !deps.contains("\"tokio\"") && !deps.contains("\"tokio "),
                "zbus depends on tokio, so something enabled `zbus/tokio` (the keyring \
                 store's `rt-tokio`, or another zbus user's tokio feature): a blocking \
                 keyring call then starts a Tokio runtime of its own (issue #1). Keep \
                 every zbus on its own runtime."
            );
        }
    }

    /// **The one classification the whole scheme rests on, finally asserted
    /// against the real backend's error type.** Every test that names the
    /// property this decides — `an_unreadable_secret_must_never_be_deleted`, and
    /// its sibling saying an absent entry is not an unreadable one — runs
    /// against a fake that reports errors correctly *by construction*. Collapse
    /// this match and all of them go on passing while the real store deletes the
    /// user's credentials.
    #[test]
    fn only_a_missing_entry_reads_as_no_secret() {
        assert_eq!(
            classify_get(Ok("s3cret".into())),
            Ok(Some("s3cret".to_string()))
        );
        assert_eq!(classify_get(Err(keyring_core::Error::NoEntry)), Ok(None));
    }

    /// Everything that is not `NoEntry` is *we could not read it*, and the
    /// backend's own words go with it — that message is the whole of what the
    /// user is told about why their connections stopped authenticating.
    #[test]
    fn every_other_backend_error_is_an_unreadable_secret_and_carries_its_reason() {
        let cases = [
            keyring_core::Error::NoStorageAccess(Box::new(std::io::Error::other(
                "keyring is locked",
            ))),
            keyring_core::Error::PlatformFailure(Box::new(std::io::Error::other("service down"))),
            keyring_core::Error::BadEncoding(vec![0xff]),
            keyring_core::Error::TooLong("service".into(), 32),
            keyring_core::Error::Invalid("target".into(), "empty".into()),
            keyring_core::Error::Ambiguous(vec![]),
            keyring_core::Error::NotSupportedByStore("no OS keyring".into()),
        ];
        for e in cases {
            let expected = e.to_string();
            let got = classify_get(Err(e));
            let err = got.expect_err("must not read as an absent entry");
            assert_eq!(err.0, expected, "the backend's message must survive");
        }
    }

    /// The delete side of the same rule. A delete that quietly reported success
    /// left the entry in the keyring while the disk copy said empty, so the next
    /// launch hydrated a password the user had deliberately cleared back in.
    #[test]
    fn a_delete_is_only_done_when_the_entry_is_certainly_gone() {
        assert!(classify_delete(Ok(())));
        assert!(
            classify_delete(Err(keyring_core::Error::NoEntry)),
            "nothing there is the outcome the caller wanted"
        );
        assert!(!classify_delete(Err(keyring_core::Error::NoStorageAccess(
            Box::new(std::io::Error::other("locked"))
        ))));
        assert!(!classify_delete(Err(keyring_core::Error::PlatformFailure(
            Box::new(std::io::Error::other("down"))
        ))));
    }

    /// A store that counts its reads and answers what it is set to.
    struct Counting {
        gets: std::sync::atomic::AtomicUsize,
        answer: std::sync::Mutex<Result<Option<String>, StoreError>>,
    }

    impl Counting {
        fn answering(answer: Result<Option<String>, StoreError>) -> Self {
            Counting {
                gets: Default::default(),
                answer: std::sync::Mutex::new(answer),
            }
        }
        fn gets(&self) -> usize {
            self.gets.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl SecretStore for Counting {
        fn get(&self, _: &str) -> Result<Option<String>, StoreError> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Long enough for a second reader to arrive while this one is out.
            std::thread::sleep(std::time::Duration::from_millis(30));
            self.answer.lock().unwrap().clone()
        }
        fn set(&self, _: &str, _: &str) -> bool {
            true
        }
        fn delete(&self, _: &str) -> bool {
            true
        }
    }

    use super::{Hydration, Reader, SecretKind, SecretStore, StoreError};
    use schemaic_core::connection::{AuthMode, Connection, Environment, SshTunnel, Tls};
    use std::sync::Mutex;

    fn conn(id: u64) -> Connection {
        Connection {
            id,
            name: "c".to_string(),
            db_type: "MySQL".to_string(),
            host: "db".to_string(),
            port: 3306,
            user: "u".to_string(),
            password: String::new(),
            file: String::new(),
            database: String::new(),
            ssh: SshTunnel::default(),
            tls: Tls::default(),
            color: None,
            prominent_color: false,
            read_only: false,
            cli_access: false,
            environment: Environment::None,
            ai_data: None,
            folder: String::new(),
            auth: AuthMode::Password,
            statement_timeout_secs: None,
            init_sql: String::new(),
        }
    }

    fn reader<'a>(store: &'a Counting, h: &'a Mutex<Hydration>, lock: &'a Mutex<()>) -> Reader<'a> {
        Reader {
            store,
            hydration: h,
            lock,
        }
    }

    /// **Two readers of one secret raise one keyring read** (release review
    /// S2-L6-05): the second finds the first's answer under the read lock,
    /// rather than putting a second keychain prompt behind the first. And
    /// what was read is cached for every later use.
    #[test]
    fn two_readers_of_one_secret_ask_the_keyring_once() {
        let store = Counting::answering(Ok(Some("pw".into())));
        let (h, lock) = (Mutex::new(Hydration::default()), Mutex::new(()));
        std::thread::scope(|s| {
            let a = s.spawn(|| reader(&store, &h, &lock).secret(7, SecretKind::DbPassword));
            let b = s.spawn(|| reader(&store, &h, &lock).secret(7, SecretKind::DbPassword));
            assert_eq!(a.join().unwrap(), Ok(Some("pw".into())));
            assert_eq!(b.join().unwrap(), Ok(Some("pw".into())));
        });
        assert_eq!(store.gets(), 1);
        let r = reader(&store, &h, &lock);
        assert_eq!(r.secret(7, SecretKind::DbPassword), Ok(Some("pw".into())));
        assert_eq!(store.gets(), 1, "a read secret is cached");
        // Read, but not delivered: nothing marks a saved field as read.
        let mut saved = conn(7);
        h.lock().unwrap().deliver(&mut saved, &[]);
        assert!(saved.password.is_empty());
    }

    /// **An unreadable secret is asked for again by the next use**, which may
    /// come after the keyring was unlocked — but **not by the health ping**,
    /// whose timer would otherwise raise a refused prompt on every tick.
    #[test]
    fn a_refused_read_is_retried_by_a_user_and_not_by_the_ping() {
        let store = Counting::answering(Err(StoreError("locked".into())));
        let (h, lock) = (Mutex::new(Hydration::default()), Mutex::new(()));
        let r = reader(&store, &h, &lock);
        assert!(r.secret(3, SecretKind::SshPassword).is_err());
        assert_eq!(store.gets(), 1);
        assert_eq!(
            r.secret_unprompted(3, SecretKind::SshPassword),
            Err(StoreError("locked".into()))
        );
        assert_eq!(store.gets(), 1, "the ping asked a refusing keyring again");
        *store.answer.lock().unwrap() = Ok(Some("open".into()));
        assert_eq!(
            r.secret(3, SecretKind::SshPassword),
            Ok(Some("open".into()))
        );
        assert_eq!(store.gets(), 2, "an error was cached");
        // A secret never refused is the ping's to read.
        assert_eq!(
            r.secret_unprompted(3, SecretKind::DbPassword),
            Ok(Some("open".into()))
        );
    }

    /// **`fill` fills only empty fields, and stops at the first secret the
    /// keyring will not give**, with its error, leaving the rest unread.
    #[test]
    fn fill_stops_at_the_first_unreadable_secret() {
        let store = Counting::answering(Ok(Some("pw".into())));
        let (h, lock) = (Mutex::new(Hydration::default()), Mutex::new(()));
        let r = reader(&store, &h, &lock);
        let mut copy = Connection {
            password: "typed".into(),
            ..conn(5)
        };
        r.fill(
            &mut copy,
            &[SecretKind::DbPassword, SecretKind::SshPassword],
        )
        .unwrap();
        assert_eq!(copy.password, "typed", "a filled field is the caller's");
        assert_eq!(copy.ssh.password, "pw");
        assert_eq!(store.gets(), 1);

        *store.answer.lock().unwrap() = Err(StoreError("locked".into()));
        let mut copy = conn(6);
        assert_eq!(
            r.fill(
                &mut copy,
                &[SecretKind::DbPassword, SecretKind::SshPassword]
            ),
            Err(StoreError("locked".into()))
        );
        assert_eq!(store.gets(), 2, "a kind after the refusal was asked too");
        assert!(copy.password.is_empty() && copy.ssh.password.is_empty());
    }
}
