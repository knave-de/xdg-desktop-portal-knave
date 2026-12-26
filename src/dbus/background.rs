//! XDG Background portal backend interface.
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use knave_desktop_api::{DesktopSubscription, WindowSummary};
use knave_portal_api::{BackgroundChoice, BackgroundReply, BackgroundRequest, MAX_REQUEST};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex, watch},
    task::JoinHandle,
    time::timeout,
};
use zbus::{Connection, interface, object_server::SignalEmitter, zvariant::OwnedValue};

use crate::picker::{DIALOG, shell_binary};

/// Flag bit indicating the autostart entry uses D-Bus activation.
const AUTOSTART_FLAG_ACTIVATABLE: u32 = 1;
const MAX_APP_ID_LEN: usize = 255;
const MAX_COMMANDLINE_ARGS: usize = 64;
const MAX_COMMANDLINE_BYTES: usize = 16 * 1024;

/// Resolve `$XDG_CONFIG_HOME/autostart` (falling back to `$HOME/.config/autostart`).
fn user_autostart_dir() -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(config_home.join("autostart"))
}

/// Validate an application ID so it cannot traverse directories or inject desktop-entry lines.
fn is_valid_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= MAX_APP_ID_LEN
        && !app_id.starts_with('.')
        && !app_id.contains("..")
        && app_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Validate untrusted autostart command arguments before formatting `Exec=`.
fn validate_commandline(commandline: &[String]) -> Result<(), &'static str> {
    if commandline.is_empty() {
        return Err("commandline must not be empty");
    }
    if commandline.len() > MAX_COMMANDLINE_ARGS {
        return Err("commandline exceeds maximum argument count");
    }
    if commandline[0].is_empty() {
        return Err("commandline executable must not be empty");
    }
    let mut total_bytes = 0usize;
    for arg in commandline {
        total_bytes = total_bytes.saturating_add(arg.len());
        if total_bytes > MAX_COMMANDLINE_BYTES {
            return Err("commandline exceeds maximum byte length");
        }
        if arg.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
            return Err("commandline contains control characters");
        }
    }
    Ok(())
}

/// Escape one argument according to the Desktop Entry `Exec` quoting rules,
/// then apply desktop-entry string escaping (`\` -> `\\`).
fn escape_exec_arg(arg: &str) -> String {
    let needs_quoting = arg.is_empty()
        || arg.chars().any(|ch| {
            matches!(
                ch,
                ' ' | '\t'
                    | '\n'
                    | '"'
                    | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
        });
    let quoted = if needs_quoting {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        for ch in arg.chars() {
            if matches!(ch, '"' | '`' | '$' | '\\') {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        // Outside quotes, `%` begins a Desktop Entry field code and must be doubled.
        arg.replace('%', "%%")
    };
    quoted.replace('\\', "\\\\")
}

/// Build the contents of an XDG autostart `.desktop` file.
fn format_autostart_entry(app_id: &str, commandline: &[String], flags: u32) -> String {
    let exec = commandline
        .iter()
        .map(|arg| escape_exec_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let mut contents = format!(
        "[Desktop Entry]\nType=Application\nName={app_id}\nExec={exec}\nX-GNOME-Autostart-enabled=true\n"
    );
    if flags & AUTOSTART_FLAG_ACTIVATABLE != 0 {
        contents.push_str("DBusActivatable=true\n");
    }
    contents
}

/// Persist or remove an XDG autostart `.desktop` file in `autostart_dir`.
///
/// Returns `true` when autostart is enabled and written successfully, and
/// `false` when disabled or when validation/IO fails.
fn set_autostart_in_dir(
    autostart_dir: &Path,
    app_id: &str,
    enable: bool,
    commandline: &[String],
    flags: u32,
) -> Result<bool, String> {
    if !is_valid_app_id(app_id) {
        return Err(format!("invalid app_id for autostart: {app_id:?}"));
    }
    if flags & !AUTOSTART_FLAG_ACTIVATABLE != 0 {
        return Err(format!("unsupported autostart flags: {flags:#x}"));
    }
    let path = autostart_dir.join(format!("{app_id}.desktop"));
    if !enable {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(format!(
                    "could not remove autostart entry {}: {error}",
                    path.display()
                ));
            }
        }
    }
    validate_commandline(commandline)?;
    fs::create_dir_all(autostart_dir).map_err(|error| {
        format!(
            "could not create autostart directory {}: {error}",
            autostart_dir.display()
        )
    })?;
    let contents = format_autostart_entry(app_id, commandline, flags);
    let mut temp = NamedTempFile::new_in(autostart_dir).map_err(|error| {
        format!(
            "could not create temporary autostart file in {}: {error}",
            autostart_dir.display()
        )
    })?;
    temp.write_all(contents.as_bytes()).map_err(|error| {
        format!(
            "could not write temporary autostart file in {}: {error}",
            autostart_dir.display()
        )
    })?;
    temp.as_file().sync_all().map_err(|error| {
        format!(
            "could not sync temporary autostart file in {}: {error}",
            autostart_dir.display()
        )
    })?;
    temp.persist(&path).map_err(|error| {
        format!(
            "could not persist autostart entry {}: {}",
            path.display(),
            error.error
        )
    })?;
    Ok(true)
}

/// XDG Background portal implementation interface.
#[derive(Clone)]
pub struct BackgroundInterface {
    approved_apps: Arc<Mutex<HashSet<String>>>,
    windows: Arc<Mutex<HashMap<String, u32>>>,
    app_states: Arc<Mutex<HashMap<String, u32>>>,
}

impl Default for BackgroundInterface {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundInterface {
    /// Create the interface with an empty set of known background applications.
    pub fn new() -> Self {
        Self {
            approved_apps: Arc::new(Mutex::new(HashSet::new())),
            windows: Arc::new(Mutex::new(HashMap::new())),
            app_states: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Watch compositor window snapshots and emit state changes until D-Bus closes.
    pub async fn monitor(&self, connection: Connection) {
        let (snapshot_tx, mut snapshot_rx) = watch::channel(HashMap::new());
        let stop = Arc::new(AtomicBool::new(false));
        let active_cancel = Arc::new(StdMutex::new(None));
        let worker_stop = Arc::clone(&stop);
        let worker_cancel = Arc::clone(&active_cancel);
        let worker: JoinHandle<()> = tokio::task::spawn_blocking(move || {
            while !worker_stop.load(Ordering::Acquire) {
                let mut subscription = match DesktopSubscription::connect() {
                    Ok(subscription) => subscription,
                    Err(error) => {
                        tracing::debug!(%error, "background app state monitor could not connect");
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                };
                match subscription.cancel_handle() {
                    Ok(cancel) => {
                        let mut active_cancel = worker_cancel
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *active_cancel = Some(cancel);
                        if worker_stop.load(Ordering::Acquire) {
                            *active_cancel = None;
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "background app state monitor could not create a cancellation handle");
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                }
                loop {
                    match subscription.next_snapshot() {
                        Ok(snapshot) => {
                            snapshot_tx.send_replace(Self::window_states(&snapshot.windows));
                        }
                        Err(error) => {
                            tracing::debug!(%error, "background app state stream ended");
                            break;
                        }
                    }
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                }
                *worker_cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                snapshot_tx.send_replace(HashMap::new());
                if !worker_stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let emitter = match SignalEmitter::new(&connection, "/org/freedesktop/portal/desktop") {
            Ok(emitter) => emitter,
            Err(error) => {
                tracing::warn!(%error, "background app state monitor could not create a signal emitter");
                stop.store(true, Ordering::Release);
                if let Some(cancel) = active_cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                {
                    let _ = cancel.cancel();
                }
                let _ = worker.await;
                return;
            }
        };
        loop {
            tokio::select! {
                () = connection.closed() => break,
                changed = snapshot_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let windows = snapshot_rx.borrow_and_update().clone();
                    *self.windows.lock().await = windows;
                    if self.refresh_state().await
                        && let Err(error) = Self::running_applications_changed(&emitter).await
                    {
                        tracing::debug!(%error, "could not emit background application state change");
                    }
                }
            }
        }
        stop.store(true, Ordering::Release);
        if let Some(cancel) = active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = cancel.cancel();
        }
        let _ = worker.await;
    }

    /// Derive the portal's running and focused state values from window snapshots.
    fn window_states(windows: &[WindowSummary]) -> HashMap<String, u32> {
        let mut states = HashMap::new();
        for window in windows {
            let state = if window.focused { 2 } else { 1 };
            states
                .entry(window.app_id.clone())
                .and_modify(|current: &mut u32| *current = (*current).max(state))
                .or_insert(state);
        }
        states
    }

    /// Recompute the published app state and report whether it changed.
    async fn refresh_state(&self) -> bool {
        let mut state = self
            .approved_apps
            .lock()
            .await
            .iter()
            .map(|app_id| (app_id.clone(), 0))
            .collect::<HashMap<_, u32>>();
        state.extend(
            self.windows
                .lock()
                .await
                .iter()
                .map(|(app_id, value)| (app_id.clone(), *value)),
        );
        let mut current = self.app_states.lock().await;
        if *current == state {
            false
        } else {
            *current = state;
            true
        }
    }

    /// Show a cancellable consent prompt and validate its reply.
    async fn ask_user(
        request: BackgroundRequest,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<BackgroundChoice, String> {
        request.validate()?;
        let _permit = DIALOG
            .try_acquire()
            .map_err(|_| "another portal dialog is already active".to_owned())?;
        let payload = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        if payload.len() > MAX_REQUEST {
            return Err("background request exceeds budget".into());
        }
        let mut child = Command::new(shell_binary())
            .args(["--internal", "shell", "background-permission"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not start background permission UI: {error}"))?;
        let operation = async {
            let mut stdin = child.stdin.take().ok_or("missing prompt stdin")?;
            stdin
                .write_all(&payload)
                .await
                .map_err(|error| error.to_string())?;
            drop(stdin);
            let stdout = child.stdout.take().ok_or("missing prompt stdout")?;
            let mut output = Vec::new();
            stdout
                .take(4097)
                .read_to_end(&mut output)
                .await
                .map_err(|error| error.to_string())?;
            if output.len() > 4096 {
                return Err("background prompt reply exceeds budget".into());
            }
            let status = child.wait().await.map_err(|error| error.to_string())?;
            if !status.success() {
                return Err(format!("background prompt exited with {status}"));
            }
            let reply: BackgroundReply =
                serde_json::from_slice(&output).map_err(|error| error.to_string())?;
            reply.validate(&request)?;
            Ok(reply.choice)
        };
        tokio::select! {
            changed = cancelled.changed() => {
                let _ = changed;
                Err("background permission prompt was cancelled".to_owned())
            }
            result = timeout(Duration::from_secs(300), operation) => {
                result.map_err(|_| "background permission prompt timed out".to_owned())?
            }
        }
    }
}

#[interface(name = "org.freedesktop.impl.portal.Background")]
impl BackgroundInterface {
    /// Return the current background state for known applications.
    async fn get_app_state(&self) -> HashMap<String, OwnedValue> {
        self.app_states
            .lock()
            .await
            .iter()
            .map(|(app_id, state)| (app_id.clone(), OwnedValue::from(*state)))
            .collect()
    }

    /// Ask the user whether the application may run in the background.
    async fn notify_background(
        &self,
        handle: zbus::zvariant::ObjectPath<'_>,
        app_id: String,
        name: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let (request, cancelled) = super::RequestInterface::cancellable();
        server.at(&handle, request).await?;
        let choice = Self::ask_user(
            BackgroundRequest {
                request_id: handle.to_string(),
                app_id: app_id.clone(),
                name,
                reason: String::new(),
            },
            cancelled,
        )
        .await;
        let _ = server.remove::<super::RequestInterface, _>(&handle).await;
        let result = match choice {
            Ok(BackgroundChoice::Deny) => {
                self.approved_apps.lock().await.remove(&app_id);
                if self.refresh_state().await
                    && let Err(error) = Self::running_applications_changed(&emitter).await
                {
                    tracing::debug!(%error, "could not emit background application state change");
                }
                0
            }
            Ok(BackgroundChoice::Allow) => {
                self.approved_apps.lock().await.insert(app_id);
                if self.refresh_state().await
                    && let Err(error) = Self::running_applications_changed(&emitter).await
                {
                    tracing::debug!(%error, "could not emit background application state change");
                }
                1
            }
            Ok(BackgroundChoice::AllowOnce) => {
                self.approved_apps.lock().await.insert(app_id);
                if self.refresh_state().await
                    && let Err(error) = Self::running_applications_changed(&emitter).await
                {
                    tracing::debug!(%error, "could not emit background application state change");
                }
                2
            }
            Err(error) => {
                tracing::warn!(%error, "background permission prompt failed");
                return Err(zbus::fdo::Error::Failed(error));
            }
        };
        let mut results = HashMap::new();
        results.insert("result".into(), OwnedValue::from(result));
        Ok((0, results))
    }

    /// Persist or remove a user XDG autostart `.desktop` entry for `app_id`.
    ///
    /// Returns `true` when autostart was enabled and written successfully, and
    /// `false` when disabled or when validation or filesystem operations fail.
    #[expect(
        clippy::unused_self,
        reason = "zbus interface methods require a receiver"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus interface method signature uses owned D-Bus arguments"
    )]
    fn enable_autostart(
        &self,
        app_id: String,
        enable: bool,
        commandline: Vec<String>,
        flags: u32,
    ) -> bool {
        let Some(autostart_dir) = user_autostart_dir() else {
            tracing::warn!(%app_id, "cannot resolve XDG autostart directory");
            return false;
        };
        match set_autostart_in_dir(&autostart_dir, &app_id, enable, &commandline, flags) {
            Ok(enabled) => {
                tracing::info!(%app_id, enable, enabled, "updated autostart entry");
                enabled
            }
            Err(error) => {
                tracing::warn!(%app_id, enable, %error, "failed to update autostart entry");
                false
            }
        }
    }

    #[zbus(signal)]
    async fn running_applications_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enables_updates_and_disables_autostart_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let autostart = dir.path().join("autostart");
        let cmd = vec!["org-example-app".to_owned(), "--background".to_owned()];

        let enabled =
            set_autostart_in_dir(&autostart, "org.example.App", true, &cmd, 0).expect("enable");
        assert!(enabled);

        let path = autostart.join("org.example.App.desktop");
        let content = fs::read_to_string(&path).expect("read desktop file");
        assert!(content.contains("[Desktop Entry]\n"));
        assert!(content.contains("Type=Application\n"));
        assert!(content.contains("Name=org.example.App\n"));
        assert!(content.contains("Exec=org-example-app --background\n"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true\n"));
        assert!(!content.contains("DBusActivatable="));

        // Re-enable with D-Bus activation flag replaces the entry atomically.
        let enabled = set_autostart_in_dir(
            &autostart,
            "org.example.App",
            true,
            &cmd,
            AUTOSTART_FLAG_ACTIVATABLE,
        )
        .expect("re-enable");
        assert!(enabled);
        let content = fs::read_to_string(&path).expect("read updated desktop file");
        assert!(content.contains("DBusActivatable=true\n"));

        // Disable removes the entry and returns false.
        let enabled =
            set_autostart_in_dir(&autostart, "org.example.App", false, &[], 0).expect("disable");
        assert!(!enabled);
        assert!(!path.exists());

        // Disabling a missing entry is a safe no-op.
        let enabled = set_autostart_in_dir(&autostart, "org.example.App", false, &[], 0)
            .expect("disable missing");
        assert!(!enabled);
    }

    #[test]
    fn rejects_invalid_app_id_flags_and_commandline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cmd = vec!["app".to_owned()];

        for bad_id in ["", "../escape", "a/b", ".hidden", "bad id", "a\nb"] {
            assert!(
                set_autostart_in_dir(dir.path(), bad_id, true, &cmd, 0).is_err(),
                "expected invalid app_id rejection for {bad_id:?}"
            );
        }

        assert!(set_autostart_in_dir(dir.path(), "org.example.App", true, &cmd, 0b10).is_err());
        assert!(set_autostart_in_dir(dir.path(), "org.example.App", true, &[], 0).is_err());
        assert!(
            set_autostart_in_dir(dir.path(), "org.example.App", true, &[String::new()], 0).is_err()
        );
        assert!(
            set_autostart_in_dir(
                dir.path(),
                "org.example.App",
                true,
                &["app".to_owned(), "bad\narg".to_owned()],
                0,
            )
            .is_err()
        );
        assert!(
            set_autostart_in_dir(
                dir.path(),
                "org.example.App",
                true,
                &vec!["x".to_owned(); MAX_COMMANDLINE_ARGS + 1],
                0,
            )
            .is_err()
        );
    }

    #[test]
    fn escapes_exec_arguments_for_desktop_entries() {
        assert_eq!(escape_exec_arg("simple"), "simple");
        assert_eq!(escape_exec_arg("100%"), "100%%");
        assert_eq!(escape_exec_arg("hello world"), "\"hello world\"");
        assert_eq!(
            escape_exec_arg(r#"echo "hi" $HOME"#),
            r#""echo \\"hi\\" \\$HOME""#
        );
        assert_eq!(escape_exec_arg(r"a\b"), r#""a\\\\b""#);
    }
}
