//! Clipboard D-Bus interface implementation.
//!
//! Implements `org.freedesktop.impl.portal.Clipboard` version 1.

use std::{
    collections::HashMap,
    os::unix::io::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use tokio::sync::Mutex;
use zbus::{
    interface,
    object_server::SignalEmitter,
    zvariant::{Fd, ObjectPath, OwnedValue},
};

use crate::{
    error::PortalError,
    services::clipboard::{ClipboardBackend, SelectionReader},
    session::SessionManager,
    types::ClipboardData,
};

/// Maximum bytes accepted from a single `SelectionWrite` pipe (matches
/// `lamco_data_control::Options::DEFAULT_MAX_READ_BYTES`).
const MAX_CLIPBOARD_SIZE: usize = 100 * 1024 * 1024;
/// Maximum MIME types advertised in a single `SetSelection` call.
const MAX_MIME_TYPES: usize = 64;
/// Maximum byte length of a single MIME type string.
const MAX_MIME_TYPE_LEN: usize = 256;
/// Maximum concurrent unanswered `SelectionTransfer` requests.
const MAX_PENDING_TRANSFERS: usize = 64;

/// Serial counter for clipboard transfers.
///
/// Used when emitting `SelectionTransfer` signals. Each transfer gets
/// a unique serial so the client can correlate `SelectionWrite` calls
/// with the transfer that requested them.
static CLIPBOARD_SERIAL: AtomicU32 = AtomicU32::new(1);

/// Signals emitted from the Wayland event loop to D-Bus.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClipboardSignal {
    /// The compositor's selection owner changed.
    SelectionOwnerChanged {
        /// MIME types offered by the new selection.
        mime_types: Vec<String>,
    },
    /// The compositor (or another client) is requesting clipboard data
    /// in a specific MIME type. Emitted from the Wayland `send` event
    /// on our data source.
    SelectionTransfer {
        /// MIME type requested.
        mime_type: String,
        /// Unique serial for this transfer (client uses in `SelectionWrite`).
        serial: u32,
    },
}

/// Pending clipboard write data, keyed by serial.
///
/// Retained for public API compatibility. Internal transfer tracking uses
/// [`PendingTransfers`] so each transfer is scoped to its owning session and
/// joined before `complete_transfer`.
pub type PendingWrites = Arc<std::sync::Mutex<HashMap<u32, PendingWriteEntry>>>;

/// Entry in the pending writes map.
#[derive(Debug, Clone)]
pub struct PendingWriteEntry {
    /// MIME type for this transfer.
    pub mime_type: String,
    /// Data written by the client (populated after `SelectionWriteDone`).
    pub data: Option<Vec<u8>>,
}

/// Active transfer owned by a specific session, keyed by Wayland transfer serial.
pub(crate) struct PendingTransfer {
    pub session_handle: String,
    pub mime_type: String,
    pub reader: Option<tokio::task::JoinHandle<Result<Vec<u8>, PortalError>>>,
}

/// Shared map of active transfers between `ClipboardInterface` and the signal bridge.
pub(crate) type PendingTransfers = Arc<std::sync::Mutex<HashMap<u32, PendingTransfer>>>;

/// Tracks which portal session currently owns the Wayland clipboard selection.
pub(crate) type OwnerSession = Arc<std::sync::Mutex<Option<String>>>;

/// Clipboard portal interface implementation.
pub struct ClipboardInterface {
    /// Session manager.
    session_manager: Arc<Mutex<SessionManager>>,
    /// Clipboard backend for clipboard operations.
    clipboard_backend: Option<Arc<Mutex<Box<dyn ClipboardBackend>>>>,
    /// Lock-free reader handle so `SelectionRead` does not hold
    /// `clipboard_backend` across blocking Wayland pipe reads.
    selection_reader: Option<SelectionReader>,
    /// Legacy pending writes map kept for public API compatibility.
    pending_writes: PendingWrites,
    /// Session-scoped pending transfers keyed by serial.
    pending_transfers: PendingTransfers,
    /// Session handle currently owning the clipboard selection, if any.
    owner_session: OwnerSession,
}

impl ClipboardInterface {
    /// Create a new Clipboard interface with a clipboard backend.
    pub fn new(
        session_manager: Arc<Mutex<SessionManager>>,
        clipboard_backend: Option<Arc<Mutex<Box<dyn ClipboardBackend>>>>,
    ) -> Self {
        let selection_reader = clipboard_backend
            .as_ref()
            .and_then(|backend| backend.try_lock().ok().and_then(|b| b.selection_reader()));
        Self {
            session_manager,
            clipboard_backend,
            selection_reader,
            pending_writes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            pending_transfers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            owner_session: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Get the pending writes map (for sharing with the signal bridge task).
    #[must_use]
    pub fn pending_writes(&self) -> PendingWrites {
        Arc::clone(&self.pending_writes)
    }

    /// Shared transfer table for the signal bridge and session cleanup.
    pub(crate) fn pending_transfers(&self) -> PendingTransfers {
        Arc::clone(&self.pending_transfers)
    }

    /// Shared selection-owner tracker for the signal bridge and session cleanup.
    pub(crate) fn owner_session(&self) -> OwnerSession {
        Arc::clone(&self.owner_session)
    }

    /// Fail any unanswered transfers for `session_handle` and release the
    /// Wayland selection if that session currently owns it.
    pub(crate) async fn cleanup_session(&self, session_handle: &str) {
        cleanup_clipboard_session(
            session_handle,
            &self.owner_session,
            &self.pending_transfers,
            self.clipboard_backend.as_ref(),
        )
        .await;
    }

    /// Emit a `SelectionOwnerChanged` D-Bus signal.
    ///
    /// This is a public wrapper around the zbus-generated signal method,
    /// allowing the clipboard signal bridge to emit signals from outside
    /// the interface implementation.
    ///
    /// # Errors
    ///
    /// Returns a `zbus::Error` if the D-Bus signal emission fails.
    pub async fn emit_selection_owner_changed(
        signal_emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()> {
        Self::selection_owner_changed(signal_emitter, session_handle, options).await
    }

    /// Emit a `SelectionTransfer` D-Bus signal.
    ///
    /// Public wrapper for the zbus-generated signal method.
    ///
    /// # Errors
    ///
    /// Returns a `zbus::Error` if the D-Bus signal emission fails.
    pub async fn emit_selection_transfer(
        signal_emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        mime_type: &str,
        serial: u32,
    ) -> zbus::Result<()> {
        Self::selection_transfer(signal_emitter, session_handle, mime_type, serial).await
    }

    /// Get MIME types from options.
    fn get_mime_types(options: &HashMap<String, OwnedValue>) -> Vec<String> {
        options
            .get("mime_types")
            .and_then(|v| {
                use zbus::zvariant::Value;
                let value: &Value<'_> = v.downcast_ref().ok()?;
                if let Value::Array(arr) = value {
                    let strings: Vec<String> = arr
                        .iter()
                        .filter_map(|v| {
                            if let Value::Str(s) = v {
                                Some(s.to_string())
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !strings.is_empty() {
                        return Some(strings);
                    }
                }
                None
            })
            .unwrap_or_default()
    }
}

/// Register a pending transfer if `owner_session` is set and the table is
/// under [`MAX_PENDING_TRANSFERS`]. Returns the owner handle to notify.
pub(crate) fn register_pending_transfer(
    owner_session: &OwnerSession,
    pending_transfers: &PendingTransfers,
    serial: u32,
    mime_type: &str,
) -> Option<String> {
    let owner = owner_session.lock().ok()?.clone()?;
    let mut transfers = pending_transfers.lock().ok()?;
    if transfers.len() >= MAX_PENDING_TRANSFERS {
        tracing::warn!(
            serial,
            limit = MAX_PENDING_TRANSFERS,
            "Pending clipboard transfer limit reached"
        );
        return None;
    }
    transfers.insert(
        serial,
        PendingTransfer {
            session_handle: owner.clone(),
            mime_type: mime_type.to_owned(),
            reader: None,
        },
    );
    Some(owner)
}

/// Clear ownership and fail all pending transfers when another Wayland client
/// takes over the clipboard selection.
pub(crate) async fn handle_external_selection_change(
    owner_session: &OwnerSession,
    pending_transfers: &PendingTransfers,
    clipboard_backend: Option<&Arc<Mutex<Box<dyn ClipboardBackend>>>>,
) {
    if let Ok(mut owner) = owner_session.lock() {
        *owner = None;
    }
    let stale = drain_pending_transfers(pending_transfers, None);
    fail_pending_transfers(stale, clipboard_backend).await;
}

/// Fail all pending transfers owned by `session_handle` and clear the Wayland
/// selection if it still owns it.
pub(crate) async fn cleanup_clipboard_session(
    session_handle: &str,
    owner_session: &OwnerSession,
    pending_transfers: &PendingTransfers,
    clipboard_backend: Option<&Arc<Mutex<Box<dyn ClipboardBackend>>>>,
) {
    let stale = drain_pending_transfers(pending_transfers, Some(session_handle));
    fail_pending_transfers(stale, clipboard_backend).await;

    let was_owner = owner_session.lock().is_ok_and(|mut owner| {
        if owner.as_deref() == Some(session_handle) {
            *owner = None;
            true
        } else {
            false
        }
    });

    if was_owner {
        if let Some(backend) = clipboard_backend {
            let mut backend = backend.lock().await;
            if let Err(error) = backend.clear_selection() {
                tracing::debug!(session = %session_handle, %error, "Failed to clear clipboard on session close");
            }
        }
    }
}

fn drain_pending_transfers(
    pending_transfers: &PendingTransfers,
    only_session: Option<&str>,
) -> Vec<(u32, PendingTransfer)> {
    let Ok(mut transfers) = pending_transfers.lock() else {
        return Vec::new();
    };
    let serials: Vec<u32> = transfers
        .iter()
        .filter(|(_, entry)| only_session.is_none_or(|s| entry.session_handle == s))
        .map(|(serial, _)| *serial)
        .collect();
    let mut removed = Vec::with_capacity(serials.len());
    for serial in serials {
        if let Some(entry) = transfers.remove(&serial) {
            removed.push((serial, entry));
        }
    }
    removed
}

async fn fail_pending_transfers(
    stale: Vec<(u32, PendingTransfer)>,
    clipboard_backend: Option<&Arc<Mutex<Box<dyn ClipboardBackend>>>>,
) {
    if stale.is_empty() {
        return;
    }
    for (_, entry) in &stale {
        if let Some(reader) = &entry.reader {
            reader.abort();
        }
    }
    if let Some(backend) = clipboard_backend {
        let mut backend = backend.lock().await;
        for (serial, _) in stale {
            let _ = backend.complete_transfer(serial, None);
        }
    }
}

fn validate_mime_type(mime_type: &str) -> Result<(), PortalError> {
    if mime_type.is_empty() {
        return Err(PortalError::InvalidArgument(
            "MIME type must not be empty".to_string(),
        ));
    }
    if mime_type.len() > MAX_MIME_TYPE_LEN {
        return Err(PortalError::InvalidArgument(format!(
            "MIME type exceeds {MAX_MIME_TYPE_LEN} bytes"
        )));
    }
    if mime_type.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PortalError::InvalidArgument(
            "MIME type contains control characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_mime_types(mime_types: &[String]) -> Result<(), PortalError> {
    if mime_types.len() > MAX_MIME_TYPES {
        return Err(PortalError::InvalidArgument(format!(
            "Too many MIME types (max {MAX_MIME_TYPES})"
        )));
    }
    for mime_type in mime_types {
        validate_mime_type(mime_type)?;
    }
    Ok(())
}

#[interface(
    name = "org.freedesktop.impl.portal.Clipboard",
    introspection_docs = false
)]
impl ClipboardInterface {
    /// Request clipboard access for a session.
    #[zbus(name = "RequestClipboard")]
    async fn request_clipboard(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::debug!(
            session_handle = %session_handle,
            "RequestClipboard called"
        );

        let mut manager = self.session_manager.lock().await;
        let session = manager
            .get_session_mut(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        session.request_clipboard()?;

        tracing::info!(
            session_id = %session_handle,
            "Clipboard enabled for session"
        );

        Ok(())
    }

    /// Set the clipboard selection.
    #[zbus(name = "SetSelection")]
    async fn set_selection(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        tracing::debug!(
            session_handle = %session_handle,
            "SetSelection called"
        );

        let mime_types = Self::get_mime_types(&options);
        validate_mime_types(&mime_types)?;

        let manager = self.session_manager.lock().await;
        let session = manager
            .get_session(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        if !session.clipboard_enabled {
            return Err(PortalError::ClipboardNotEnabled.into());
        }
        drop(manager);

        let Some(backend) = &self.clipboard_backend else {
            return Err(PortalError::ClipboardNotEnabled.into());
        };

        let session_id = session_handle.to_string();

        if mime_types.is_empty() {
            cleanup_clipboard_session(
                &session_id,
                &self.owner_session,
                &self.pending_transfers,
                Some(backend),
            )
            .await;
            tracing::debug!(session_id = %session_id, "Selection cleared");
            return Ok(());
        }

        // Any unanswered transfers belong to the selection being replaced.
        let stale = drain_pending_transfers(&self.pending_transfers, None);
        fail_pending_transfers(stale, Some(backend)).await;

        let previous_owner = self
            .owner_session
            .lock()
            .ok()
            .and_then(|mut owner| owner.replace(session_id.clone()));

        let result = {
            let mut backend = backend.lock().await;
            backend.set_clipboard(ClipboardData {
                mime_types: mime_types.clone(),
                data: HashMap::new(),
            })
        };

        if let Err(error) = result {
            if let Ok(mut owner) = self.owner_session.lock() {
                if owner.as_deref() == Some(session_id.as_str()) {
                    *owner = previous_owner;
                }
            }
            return Err(zbus::fdo::Error::Failed(error.to_string()));
        }

        tracing::debug!(
            session_id = %session_id,
            mime_types = ?mime_types,
            "Selection set"
        );

        Ok(())
    }

    /// Get a file descriptor to write clipboard data for a pending transfer.
    #[zbus(name = "SelectionWrite")]
    async fn selection_write(
        &self,
        session_handle: ObjectPath<'_>,
        serial: u32,
    ) -> zbus::fdo::Result<Fd<'static>> {
        tracing::debug!(
            session_handle = %session_handle,
            serial = serial,
            "SelectionWrite called"
        );

        let manager = self.session_manager.lock().await;
        let session = manager
            .get_session(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        if !session.clipboard_enabled {
            return Err(PortalError::ClipboardNotEnabled.into());
        }
        drop(manager);

        let session_id = session_handle.to_string();
        let (read_fd, write_fd) = {
            let transfers = self
                .pending_transfers
                .lock()
                .map_err(|_| zbus::fdo::Error::Failed("transfer table poisoned".to_string()))?;
            let Some(entry) = transfers.get(&serial) else {
                return Err(PortalError::InvalidArgument(format!(
                    "Unknown or expired clipboard transfer serial: {serial}"
                ))
                .into());
            };
            if entry.session_handle != session_id {
                return Err(PortalError::PermissionDenied(format!(
                    "Transfer {serial} belongs to another session"
                ))
                .into());
            }
            if entry.reader.is_some() {
                return Err(PortalError::InvalidArgument(format!(
                    "SelectionWrite already called for serial: {serial}"
                ))
                .into());
            }
            drop(transfers);
            create_pipe()?
        };

        let reader =
            tokio::task::spawn_blocking(move || read_pipe_bounded(read_fd, MAX_CLIPBOARD_SIZE));
        let mut abort_on_drop = Some(reader);
        if let Ok(mut transfers) = self.pending_transfers.lock() {
            if let Some(entry) = transfers.get_mut(&serial) {
                if entry.session_handle == session_id && entry.reader.is_none() {
                    entry.reader = abort_on_drop.take();
                }
            }
        }
        if let Some(reader) = abort_on_drop {
            reader.abort();
            return Err(PortalError::InvalidArgument(format!(
                "Transfer {serial} is no longer active"
            ))
            .into());
        }

        Ok(Fd::from(write_fd))
    }

    /// Get a file descriptor to read clipboard data.
    #[zbus(name = "SelectionRead")]
    async fn selection_read(
        &self,
        session_handle: ObjectPath<'_>,
        mime_type: &str,
    ) -> zbus::fdo::Result<Fd<'static>> {
        tracing::debug!(
            session_handle = %session_handle,
            mime_type = %mime_type,
            "SelectionRead called"
        );

        validate_mime_type(mime_type)?;

        let manager = self.session_manager.lock().await;
        let session = manager
            .get_session(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        if !session.clipboard_enabled {
            return Err(PortalError::ClipboardNotEnabled.into());
        }
        drop(manager);

        let mime = mime_type.to_owned();
        let data = if let Some(reader) = &self.selection_reader {
            let reader = Arc::clone(reader);
            tokio::task::spawn_blocking(move || reader(&mime))
                .await
                .map_err(|e| zbus::fdo::Error::Failed(format!("Clipboard read task failed: {e}")))?
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
        } else if let Some(backend) = &self.clipboard_backend {
            let backend = Arc::clone(backend);
            let mime_copy = mime.clone();
            let guard = backend.lock_owned().await;
            tokio::task::spawn_blocking(move || guard.read_selection(&mime_copy))
                .await
                .map_err(|e| zbus::fdo::Error::Failed(format!("Clipboard read task failed: {e}")))?
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
        } else {
            return Err(PortalError::ClipboardNotEnabled.into());
        };

        let Some(data) = data else {
            return Err(PortalError::UnsupportedMimeType(mime_type.to_string()).into());
        };

        let (read_fd, write_fd) = create_pipe()?;

        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut file = owned_fd_to_file(write_fd);
            if let Err(error) = file.write_all(&data) {
                tracing::debug!(%error, "Clipboard SelectionRead pipe writer ended early");
            }
        });

        Ok(Fd::from(read_fd))
    }

    /// Notify that a clipboard write operation has completed.
    ///
    /// Called by the client after finishing writing data through a
    /// `SelectionWrite` pipe. The serial matches the value from the
    /// `SelectionTransfer` signal.
    #[zbus(name = "SelectionWriteDone")]
    async fn selection_write_done(
        &self,
        session_handle: ObjectPath<'_>,
        serial: u32,
        success: bool,
    ) -> zbus::fdo::Result<()> {
        tracing::debug!(
            session_handle = %session_handle,
            serial = serial,
            success = success,
            "SelectionWriteDone called"
        );

        let manager = self.session_manager.lock().await;
        let session = manager
            .get_session(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        if !session.clipboard_enabled {
            return Err(PortalError::ClipboardNotEnabled.into());
        }
        drop(manager);

        let session_id = session_handle.to_string();
        let entry = {
            let mut transfers = self
                .pending_transfers
                .lock()
                .map_err(|_| zbus::fdo::Error::Failed("transfer table poisoned".to_string()))?;
            match transfers.get(&serial) {
                Some(entry) if entry.session_handle != session_id => {
                    return Err(PortalError::PermissionDenied(format!(
                        "Transfer {serial} belongs to another session"
                    ))
                    .into());
                }
                Some(_) => transfers.remove(&serial),
                None => None,
            }
        };

        let Some(entry) = entry else {
            return Err(PortalError::InvalidArgument(format!(
                "Unknown or expired clipboard transfer serial: {serial}"
            ))
            .into());
        };

        let data = if success {
            if let Some(reader) = entry.reader {
                match reader.await {
                    Ok(Ok(bytes)) => Some(bytes),
                    Ok(Err(error)) => {
                        tracing::warn!(serial, %error, "SelectionWrite failed");
                        None
                    }
                    Err(error) => {
                        tracing::warn!(serial, %error, "SelectionWrite task panicked");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            if let Some(reader) = entry.reader {
                reader.abort();
            }
            None
        };

        let completed_ok = data.is_some();
        tracing::debug!(
            serial,
            mime_type = %entry.mime_type,
            completed_ok,
            "Completing clipboard transfer"
        );

        if let Some(backend) = &self.clipboard_backend {
            let mut backend = backend.lock().await;
            backend
                .complete_transfer(serial, data)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            backend
                .write_done(serial, completed_ok)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        }

        Ok(())
    }

    // === Signals ===

    /// Signal: Selection owner changed.
    #[zbus(signal, name = "SelectionOwnerChanged")]
    async fn selection_owner_changed(
        signal_emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;

    /// Signal: Selection transfer requested.
    #[zbus(signal, name = "SelectionTransfer")]
    async fn selection_transfer(
        signal_emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        mime_type: &str,
        serial: u32,
    ) -> zbus::Result<()>;

    // === Properties ===

    /// Interface version.
    #[zbus(property, name = "version")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "zbus interface requires async"
    )]
    async fn version(&self) -> u32 {
        1
    }
}

/// Create a Unix pipe.
#[expect(
    unsafe_code,
    reason = "transmuting raw fds from nix::pipe() into OwnedFd"
)]
fn create_pipe() -> Result<(OwnedFd, OwnedFd), PortalError> {
    use nix::unistd::pipe;

    let (read, write) =
        pipe().map_err(|e| PortalError::FdPassingFailed(format!("Failed to create pipe: {e}")))?;

    // SAFETY: The raw fds from nix::pipe() are valid and open.
    let read_fd = unsafe { OwnedFd::from_raw_fd(read.as_raw_fd()) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(write.as_raw_fd()) };

    std::mem::forget(read);
    std::mem::forget(write);

    Ok((read_fd, write_fd))
}

/// Convert an `OwnedFd` to a File, taking ownership.
#[expect(unsafe_code, reason = "transmuting OwnedFd into File via raw fd")]
fn owned_fd_to_file(fd: OwnedFd) -> std::fs::File {
    let file = unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) };
    std::mem::forget(fd);
    file
}

/// Read all bytes from `read_fd` up to `max_size`.
fn read_pipe_bounded(read_fd: OwnedFd, max_size: usize) -> Result<Vec<u8>, PortalError> {
    use std::io::Read;

    let mut file = owned_fd_to_file(read_fd);
    let mut data = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];

    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(data),
            Ok(n) => {
                if data.len() + n > max_size {
                    return Err(PortalError::ClipboardDataTooLarge(data.len() + n, max_size));
                }
                data.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(PortalError::Io(e)),
        }
    }
}

/// Generate a new clipboard serial.
pub fn next_clipboard_serial() -> u32 {
    CLIPBOARD_SERIAL.fetch_add(1, Ordering::SeqCst)
}

#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "tests create OwnedFd from raw fds for pipe testing"
)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::services::clipboard::ClipboardProtocol;

    struct MockClipboardBackend {
        offered: std::sync::Mutex<ClipboardData>,
        completed: std::sync::Mutex<Vec<(u32, Option<Vec<u8>>)>>,
        cleared: std::sync::Mutex<u32>,
    }

    impl MockClipboardBackend {
        fn new(mime_types: Vec<String>, data: HashMap<String, Vec<u8>>) -> Self {
            Self {
                offered: std::sync::Mutex::new(ClipboardData { mime_types, data }),
                completed: std::sync::Mutex::new(Vec::new()),
                cleared: std::sync::Mutex::new(0),
            }
        }
    }

    impl ClipboardBackend for MockClipboardBackend {
        fn protocol_type(&self) -> ClipboardProtocol {
            ClipboardProtocol::ExtDataControl
        }

        fn get_clipboard(&self) -> crate::error::Result<ClipboardData> {
            Ok(self.offered.lock().unwrap().clone())
        }

        fn set_clipboard(&mut self, data: ClipboardData) -> crate::error::Result<()> {
            *self.offered.lock().unwrap() = data;
            Ok(())
        }

        fn on_selection_changed(&mut self, _callback: Box<dyn Fn(Vec<String>) + Send + Sync>) {}

        fn read_selection(&self, mime_type: &str) -> crate::error::Result<Option<Vec<u8>>> {
            Ok(self.offered.lock().unwrap().data.get(mime_type).cloned())
        }

        fn update_source_data(
            &mut self,
            mime_type: &str,
            data: Vec<u8>,
        ) -> crate::error::Result<()> {
            self.offered
                .lock()
                .unwrap()
                .data
                .insert(mime_type.to_owned(), data);
            Ok(())
        }

        fn complete_transfer(
            &mut self,
            serial: u32,
            data: Option<Vec<u8>>,
        ) -> crate::error::Result<()> {
            self.completed.lock().unwrap().push((serial, data));
            Ok(())
        }

        fn clear_selection(&mut self) -> crate::error::Result<()> {
            *self.cleared.lock().unwrap() += 1;
            Ok(())
        }

        fn write_done(&mut self, _serial: u32, _success: bool) -> crate::error::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_next_clipboard_serial_increments() {
        let s1 = next_clipboard_serial();
        let s2 = next_clipboard_serial();
        assert!(s2 > s1);
    }

    #[test]
    fn test_validate_mime_types() {
        assert!(validate_mime_type("text/plain;charset=utf-8").is_ok());
        assert!(validate_mime_type("").is_err());
        assert!(validate_mime_type("text/plain\0").is_err());
        assert!(validate_mime_type(&"a".repeat(MAX_MIME_TYPE_LEN + 1)).is_err());
        let too_many = vec!["text/plain".to_string(); MAX_MIME_TYPES + 1];
        assert!(validate_mime_types(&too_many).is_err());
    }

    #[test]
    fn test_read_pipe_bounded_reads_data_and_enforces_limit() {
        let (read_fd, write_fd) = create_pipe().unwrap();
        let mut file = owned_fd_to_file(write_fd);
        file.write_all(b"clipboard data").unwrap();
        drop(file);
        assert_eq!(read_pipe_bounded(read_fd, 64).unwrap(), b"clipboard data");

        let (read_fd, write_fd) = create_pipe().unwrap();
        let mut file = owned_fd_to_file(write_fd);
        file.write_all(b"0123456789").unwrap();
        drop(file);
        assert!(matches!(
            read_pipe_bounded(read_fd, 5),
            Err(PortalError::ClipboardDataTooLarge(_, 5))
        ));
    }

    #[test]
    fn test_register_pending_transfer_requires_owner_and_bounds() {
        let owner: OwnerSession = Arc::new(std::sync::Mutex::new(None));
        let pending: PendingTransfers = Arc::new(std::sync::Mutex::new(HashMap::new()));

        assert!(register_pending_transfer(&owner, &pending, 1, "text/plain").is_none());

        *owner.lock().unwrap() = Some("/org/freedesktop/portal/knave/session/s1".to_string());
        for serial in 1..=MAX_PENDING_TRANSFERS {
            assert_eq!(
                register_pending_transfer(&owner, &pending, serial as u32, "text/plain").as_deref(),
                Some("/org/freedesktop/portal/knave/session/s1")
            );
        }
        assert!(register_pending_transfer(&owner, &pending, 999, "text/plain").is_none());
    }

    #[tokio::test]
    async fn test_selection_read_returns_real_backend_data() {
        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();
        let session = manager
            .create_session(
                handle.clone(),
                ":1.1".to_string(),
                "test.app".to_string(),
                crate::session::PersistMode::None,
            )
            .unwrap();
        session.request_clipboard().unwrap();

        let backend: Box<dyn ClipboardBackend> = Box::new(MockClipboardBackend::new(
            vec!["text/plain".to_string()],
            HashMap::from([("text/plain".to_string(), b"hello portal".to_vec())]),
        ));
        let iface = ClipboardInterface::new(
            Arc::new(Mutex::new(manager)),
            Some(Arc::new(Mutex::new(backend))),
        );

        let fd = iface
            .selection_read(handle.clone(), "text/plain")
            .await
            .unwrap();
        let owned = unsafe { OwnedFd::from_raw_fd(fd.as_raw_fd()) };
        std::mem::forget(fd);
        assert_eq!(read_pipe_bounded(owned, 1024).unwrap(), b"hello portal");
        assert!(iface.selection_read(handle, "image/png").await.is_err());
    }

    #[tokio::test]
    async fn test_transfer_isolation_and_write_done_completion() {
        let mut manager = SessionManager::new();
        let h1 = SessionManager::generate_session_handle();
        let h2 = SessionManager::generate_session_handle();
        manager
            .create_session(
                h1.clone(),
                ":1.1".to_string(),
                "app1".to_string(),
                crate::session::PersistMode::None,
            )
            .unwrap()
            .request_clipboard()
            .unwrap();
        manager
            .create_session(
                h2.clone(),
                ":1.2".to_string(),
                "app2".to_string(),
                crate::session::PersistMode::None,
            )
            .unwrap()
            .request_clipboard()
            .unwrap();

        let mock = Arc::new(Mutex::new(
            Box::new(MockClipboardBackend::new(vec![], HashMap::new()))
                as Box<dyn ClipboardBackend>,
        ));
        let iface = ClipboardInterface::new(Arc::new(Mutex::new(manager)), Some(mock));

        let mut opts = HashMap::new();
        opts.insert(
            "mime_types".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from(vec!["text/plain"])).unwrap(),
        );
        iface.set_selection(h1.clone(), opts).await.unwrap();

        let owner = register_pending_transfer(
            &iface.owner_session(),
            &iface.pending_transfers(),
            7,
            "text/plain",
        );
        assert_eq!(owner.as_deref(), Some(h1.as_str()));

        // A different session must not write or complete session 1's transfer.
        assert!(iface.selection_write(h2.clone(), 7).await.is_err());
        assert!(iface.selection_write_done(h2, 7, true).await.is_err());

        // Owning session writes and finishes deterministically.
        let write_fd = iface.selection_write(h1.clone(), 7).await.unwrap();
        let owned = unsafe { OwnedFd::from_raw_fd(write_fd.as_raw_fd()) };
        std::mem::forget(write_fd);
        let mut file = owned_fd_to_file(owned);
        file.write_all(b"delayed payload").unwrap();
        drop(file);

        iface.selection_write_done(h1, 7, true).await.unwrap();
        assert!(iface.pending_transfers().lock().unwrap().is_empty());
    }

    #[test]
    fn test_clipboard_signal_debug() {
        let signal = ClipboardSignal::SelectionOwnerChanged {
            mime_types: vec!["text/plain".to_string()],
        };
        let debug = format!("{signal:?}");
        assert!(debug.contains("SelectionOwnerChanged"));
        assert!(debug.contains("text/plain"));
    }

    #[test]
    fn test_get_mime_types_empty_options() {
        let options: HashMap<String, OwnedValue> = HashMap::new();
        assert_eq!(
            ClipboardInterface::get_mime_types(&options),
            [] as [String; 0]
        );
    }

    #[test]
    fn test_get_mime_types_no_mime_types_key() {
        let mut options: HashMap<String, OwnedValue> = HashMap::new();
        options.insert("other_key".to_string(), OwnedValue::from(42u32));
        assert_eq!(
            ClipboardInterface::get_mime_types(&options),
            [] as [String; 0]
        );
    }
}
