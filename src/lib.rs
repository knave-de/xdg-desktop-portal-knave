//! XDG Desktop Portal backend for Wayland compositors.
//!
//! This crate provides a standalone portal backend that connects to any Wayland
//! compositor supporting standard protocols. It does not require compositor-side
//! code changes — it works as a regular Wayland client.
//!
//! # Architecture
//!
//! The crate is structured in layers:
//!
//! - **D-Bus Service Layer** ([`dbus`]): Implements the portal D-Bus interfaces
//! - **Session Management** ([`session`]): Manages portal session lifecycle
//! - **Wayland Client** ([`wayland`]): Connects to the compositor via standard protocols
//! - **Service Backends**: Protocol-specific implementations for each feature domain
//!   - [`services::capture`]: Screen capture via ext-image-copy-capture or wlr-screencopy
//!   - [`services::clipboard`]: Clipboard via ext-data-control or wlr-data-control
//!   - [`services::input`]: Input injection via wlr-virtual-pointer/keyboard or EIS bridge
//!
//! # Protocol Support
//!
//! Each feature domain supports multiple protocol pipelines with automatic fallback:
//!
//! | Feature | Primary | Fallback |
//! |---------|---------|----------|
//! | Capture | ext-image-copy-capture-v1 | wlr-screencopy-unstable-v1 |
//! | Input | wlr-virtual-pointer + zwp-virtual-keyboard | EIS bridge |
//! | Clipboard | ext-data-control-v1 | zwlr-data-control-manager-v1 |
//!
//! Protocol selection is automatic based on compositor capabilities. Override via
//! environment variables:
//!
//! - `XDP_KNAVE_CAPTURE_PROTOCOL=ext|wlr` - Force capture protocol
//! - `XDP_KNAVE_CAPTURE_NO_FALLBACK=1` - Disable capture fallback
//! - `XDP_KNAVE_CAPTURE_TIMEOUT_MS=5000` - Ext-capture handshake timeout
//! - `XDP_KNAVE_INPUT_PROTOCOL=eis|wlr` - Force input protocol
//! - `XDP_KNAVE_INPUT_NO_FALLBACK=1` - Disable input fallback
//! - `XDP_KNAVE_CLIPBOARD_PROTOCOL=ext|wlr` - Force clipboard protocol
//! - `XDP_KNAVE_CLIPBOARD_NO_FALLBACK=1` - Disable clipboard fallback
//! - `XDP_KNAVE_SOURCE_PICKER` - Path to external source picker tool
//! - `XDP_KNAVE_COLOR_PICKER` - Path to external color picker tool
//! - `XDP_KNAVE_COLOR_SCHEME` - Override color-scheme setting (0/1/2)
//! - `XDP_KNAVE_ACCENT_COLOR` - Override accent color (r,g,b floats)
//! - `XDP_KNAVE_CONTRAST` - Override contrast setting (0/1)
//! - `XDP_KNAVE_REDUCED_MOTION` - Override reduced-motion setting (0/1)
//! - Former `XDP_GENERIC_*` names remain accepted when the matching Knave name
//!   is unset; Knave-prefixed settings take precedence.
//!
//! # Usage
//!
//! ```ignore
//! use xdg_desktop_portal_knave::PortalBackend;
//!
//! let backend = PortalBackend::connect().await?;
//! backend.run().await?;
//! ```
//!
//! # Supported Interfaces
//!
//! - `org.freedesktop.impl.portal.RemoteDesktop` (v2) - Input injection
//! - `org.freedesktop.impl.portal.ScreenCast` (v6) - Screen capture via PipeWire
//! - `org.freedesktop.impl.portal.Clipboard` (v1) - Clipboard sync
//! - `org.freedesktop.impl.portal.Settings` (v2) - Desktop appearance settings
//! - `org.freedesktop.impl.portal.Screenshot` (v2) - Screen capture to file
//! - `org.freedesktop.impl.portal.Email` - Email composition via the host client
//! - `org.freedesktop.impl.portal.InputCapture` (v2) - Barrier-triggered input capture
//! - `org.freedesktop.impl.portal.GlobalShortcuts` (v2) - App shortcuts through Villain
//! - `org.freedesktop.impl.portal.Background` (v2) - Background activity consent and app state
//!   (session lifecycle and zone geometry are real; barrier enforcement is not
//!   implemented yet -- see the module docs on [`dbus::InputCaptureInterface`])

#![warn(missing_docs)]
#![warn(clippy::all)]
#![expect(
    clippy::collapsible_if,
    reason = "Keep existing nested protocol control flow when aligning the MSRV with Knave dependencies"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod dbus;
pub(crate) mod env;
pub mod error;
pub mod health;
mod picker;
pub mod pipewire;
pub mod services;
pub mod session;
mod settings_watch;
pub mod types;
pub mod wayland;

pub(crate) const RESTORE_DATA_VENDOR: &str = "knave";
pub(crate) const LEGACY_RESTORE_DATA_VENDOR: &str = "generic";

// Re-export main types
use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};

pub use dbus::GlobalShortcutsInterface;
pub use error::{PortalError, Result};
// Backend traits and factories
pub use services::capture::{CaptureBackend, CaptureDetector, CapturePreference, CaptureProtocol};
pub use services::{
    clipboard::{ClipboardBackend, ClipboardPreference, ClipboardProtocol},
    input::{
        AvailableProtocols, EisBridgeBackend, EisConfig, EisSession, InputBackend,
        InputBackendConfig, InputProtocol, ProtocolDetector, WlrConfig, WlrInputBackend,
        create_input_backend,
    },
};
pub use session::{PersistMode, RestoreData, Session, SessionManager, SessionState};
use tokio::sync::Mutex;
pub use types::{
    ButtonState, ClipboardData, CursorMode, DeviceTypes, InputCaptureZone, InputEvent, KeyState,
    KeyboardEvent, PointerBarrier, PointerEvent, ScrollAxis, SourceInfo, SourceType, StreamInfo,
    TouchEvent,
};
pub use wayland::{globals::AvailableProtocols as WaylandProtocols, screencopy::RawFrame};

/// The portal backend service.
///
/// Holds the backend trait objects for each feature domain and wires them
/// to the D-Bus interfaces. Created via [`PortalBackend::new()`] with
/// pre-constructed backends from factory functions.
pub struct PortalBackend {
    /// Session manager.
    session_manager: Arc<Mutex<SessionManager>>,
    /// Input backend (always required for RemoteDesktop).
    input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
    /// Capture backend for ScreenCast.
    capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
    /// Clipboard backend (optional — not all compositors support data control).
    clipboard_backend: Option<Arc<Mutex<Box<dyn ClipboardBackend>>>>,
    /// PipeWire manager for screen capture streams.
    pipewire_manager: Arc<pipewire::PipeWireManager>,
    /// Available Wayland protocols (used for capability reporting).
    available_protocols: wayland::globals::AvailableProtocols,
    /// Capture command sender for one-shot screenshots.
    capture_tx: mpsc::Sender<wayland::CaptureCommand>,
    /// Shared Wayland state for monitoring output changes.
    shared_wayland_state: Option<Arc<std::sync::Mutex<wayland::SharedWaylandState>>>,
    /// InputCapture barrier-surface command sender. `None` in
    /// configurations that don't wire it up (`Enable` negotiates
    /// capabilities but creates no barrier surfaces).
    input_capture_tx: Option<mpsc::Sender<wayland::InputCaptureCommand>>,
    /// InputCapture activation-lifecycle event receiver (barrier lock/
    /// unlock, relative motion), consumed once by `run()`. `None` in
    /// configurations that don't wire it up (locks never report
    /// activation/motion/deactivation).
    input_capture_activation_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<wayland::InputCaptureActivationEvent>>,
    /// Health event sender (cloned to subsystems).
    health_tx: health::HealthSender,
    /// Health event receiver (consumed by the portal backend's consumer).
    health_rx: Option<health::HealthReceiver>,
}

impl PortalBackend {
    /// Create a new portal backend with boxed backends from factory functions.
    pub fn new(
        input_backend: Box<dyn InputBackend>,
        capture_backend: Box<dyn CaptureBackend>,
        clipboard_backend: Option<Box<dyn ClipboardBackend>>,
        pipewire_manager: Arc<pipewire::PipeWireManager>,
        available_protocols: wayland::globals::AvailableProtocols,
        capture_tx: mpsc::Sender<wayland::CaptureCommand>,
    ) -> Self {
        let (health_tx, health_rx) = health::health_channel();
        Self {
            session_manager: Arc::new(Mutex::new(SessionManager::new())),
            input_backend: Arc::new(Mutex::new(input_backend)),
            capture_backend: Arc::new(Mutex::new(capture_backend)),
            clipboard_backend: clipboard_backend.map(|cb| Arc::new(Mutex::new(cb))),
            pipewire_manager,
            available_protocols,
            capture_tx,
            shared_wayland_state: None,
            input_capture_tx: None,
            input_capture_activation_rx: None,
            health_tx,
            health_rx: Some(health_rx),
        }
    }

    /// Get a clone of the health event sender for passing to subsystems.
    pub fn health_sender(&self) -> health::HealthSender {
        self.health_tx.clone()
    }

    /// Take the health event receiver (can only be called once).
    ///
    /// The consumer (e.g., lamco-rdp-server) calls this to receive health
    /// events from all portal subsystems.
    pub fn take_health_receiver(&mut self) -> Option<health::HealthReceiver> {
        self.health_rx.take()
    }

    /// Set the shared Wayland state for output hotplug monitoring.
    pub fn set_shared_wayland_state(
        &mut self,
        state: Arc<std::sync::Mutex<wayland::SharedWaylandState>>,
    ) {
        self.shared_wayland_state = Some(state);
    }

    /// Set the InputCapture barrier-surface command channel.
    ///
    /// The sender must come from [`wayland::WaylandConnection::create_input_capture_channel`],
    /// called before `spawn_event_loop*` -- the receiver is wired up at
    /// spawn time.
    pub fn set_input_capture_channel(&mut self, tx: mpsc::Sender<wayland::InputCaptureCommand>) {
        self.input_capture_tx = Some(tx);
    }

    /// Set the InputCapture activation-lifecycle event receiver.
    ///
    /// The sender must come from
    /// [`wayland::WaylandConnection::set_input_capture_activation_sender`],
    /// called before `spawn_event_loop*`.
    pub fn set_input_capture_activation_receiver(
        &mut self,
        rx: tokio::sync::mpsc::UnboundedReceiver<wayland::InputCaptureActivationEvent>,
    ) {
        self.input_capture_activation_rx = Some(rx);
    }

    /// Get a reference to the session manager.
    pub fn session_manager(&self) -> Arc<Mutex<SessionManager>> {
        Arc::clone(&self.session_manager)
    }

    /// Get a reference to the PipeWire manager.
    pub fn pipewire_manager(&self) -> Arc<pipewire::PipeWireManager> {
        Arc::clone(&self.pipewire_manager)
    }

    /// Run the D-Bus service.
    ///
    /// Registers the portal interfaces, sets up client disconnect monitoring,
    /// clipboard signal bridging, and runs until the service is stopped.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        let service = PortalService::start().await?;
        let result = self.run_on(&service.connection).await;
        service.shutdown().await;
        result
    }

    /// Install capture interfaces for the lifetime of one compositor connection.
    /// Dropping this future stops the associated monitor tasks.
    #[expect(
        clippy::too_many_lines,
        reason = "registration and scoped capture monitors"
    )]
    pub async fn run_on(&mut self, connection: &zbus::Connection) -> anyhow::Result<()> {
        use dbus::{
            ClipboardInterface, ClipboardSignal, InputCaptureInterface, RemoteDesktopInterface,
            ScreenCastInterface, ScreenshotInterface,
        };
        let mut tasks = tokio::task::JoinSet::new();
        // Create clipboard interface with shared transfer and ownership state
        let clipboard_iface = ClipboardInterface::new(
            Arc::clone(&self.session_manager),
            self.clipboard_backend.clone(),
        );
        let pending_transfers = clipboard_iface.pending_transfers();
        let owner_session = clipboard_iface.owner_session();

        let path = PORTAL_PATH;
        let server = connection.object_server();
        let capture = self.available_protocols.ext_image_copy_capture
            || self.available_protocols.wlr_screencopy;
        let input = self.available_protocols.zwp_virtual_keyboard
            || self.available_protocols.wlr_virtual_pointer;
        if capture {
            server
                .at(
                    path,
                    ScreenCastInterface::new(
                        Arc::clone(&self.session_manager),
                        Arc::clone(&self.capture_backend),
                        Arc::clone(&self.pipewire_manager),
                        Arc::clone(&self.input_backend),
                    )
                    .with_capture_sender(self.capture_tx.clone()),
                )
                .await?;
            server
                .at(
                    path,
                    ScreenshotInterface::new(
                        Arc::clone(&self.capture_backend),
                        self.capture_tx.clone(),
                    ),
                )
                .await?;
        }
        if input && capture {
            server
                .at(
                    path,
                    RemoteDesktopInterface::new(
                        Arc::clone(&self.session_manager),
                        Arc::clone(&self.input_backend),
                        Arc::clone(&self.capture_backend),
                        Arc::clone(&self.pipewire_manager),
                        self.available_protocols.clone(),
                    ),
                )
                .await?;
            if self.clipboard_backend.is_some() {
                server.at(path, clipboard_iface).await?;
            }
            if self.available_protocols.wp_pointer_constraints
                && self.available_protocols.wp_relative_pointer
            {
                server
                    .at(
                        path,
                        InputCaptureInterface::new(
                            Arc::clone(&self.session_manager),
                            Arc::clone(&self.input_backend),
                            Arc::clone(&self.capture_backend),
                            Arc::clone(&self.pipewire_manager),
                            self.available_protocols.clone(),
                            self.shared_wayland_state.clone(),
                            self.input_capture_tx.clone(),
                        ),
                    )
                    .await?;
            }
        }
        tracing::info!("Capture interfaces registered");

        // Set up clipboard signal bridge:
        // Wayland on_selection_changed -> D-Bus SelectionOwnerChanged
        // Wayland on_transfer_requested -> D-Bus SelectionTransfer (owner only)
        if let Some(ref clipboard_backend) = self.clipboard_backend {
            let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel::<ClipboardSignal>();
            let session_manager = Arc::clone(&self.session_manager);
            let dbus_conn = connection.clone();
            let bridge_backend = Arc::clone(clipboard_backend);

            {
                let change_tx = signal_tx.clone();
                let transfer_tx = signal_tx;
                let mut backend = clipboard_backend.lock().await;
                backend.on_selection_changed(Box::new(move |mime_types| {
                    let _ = change_tx.send(ClipboardSignal::SelectionOwnerChanged { mime_types });
                }));
                backend.on_transfer_requested(Box::new(move |serial, mime_type| {
                    let _ =
                        transfer_tx.send(ClipboardSignal::SelectionTransfer { mime_type, serial });
                }));
            }

            let pending_transfers_clone = pending_transfers;
            let owner_session_clone = owner_session;
            tasks.spawn(async move {
                Self::clipboard_signal_bridge(
                    dbus_conn,
                    session_manager,
                    signal_rx,
                    pending_transfers_clone,
                    owner_session_clone,
                    bridge_backend,
                )
                .await;
            });
        }

        // Spawn client disconnect monitor
        let session_manager = Arc::clone(&self.session_manager);
        let input_backend = Arc::clone(&self.input_backend);
        let capture_backend = Arc::clone(&self.capture_backend);
        let pipewire_manager = Arc::clone(&self.pipewire_manager);
        let input_capture_tx = self.input_capture_tx.clone();
        let dbus_conn = connection.clone();
        tasks.spawn(async move {
            Self::monitor_client_disconnects(
                dbus_conn,
                session_manager,
                input_backend,
                capture_backend,
                pipewire_manager,
                input_capture_tx,
            )
            .await;
        });

        // Spawn InputCapture activation bridge: Wayland barrier lock/unlock/
        // motion → D-Bus Activated/Deactivated signals + EIS delivery
        if let Some(activation_rx) = self.input_capture_activation_rx.take() {
            let session_manager = Arc::clone(&self.session_manager);
            let input_backend = Arc::clone(&self.input_backend);
            let dbus_conn = connection.clone();
            tasks.spawn(async move {
                Self::input_capture_activation_bridge(
                    dbus_conn,
                    session_manager,
                    input_backend,
                    activation_rx,
                )
                .await;
            });
        }

        // Spawn periodic session cleanup task
        let session_manager = Arc::clone(&self.session_manager);
        tasks.spawn(async move {
            Self::periodic_session_cleanup(session_manager).await;
        });

        // Spawn output hotplug monitor (propagates wl_output changes to capture
        // backends and emits InputCapture.ZonesChanged on zone-set changes)
        if let Some(shared_wayland) = &self.shared_wayland_state {
            let shared_wayland = Arc::clone(shared_wayland);
            let capture_backend = Arc::clone(&self.capture_backend);
            let session_manager = Arc::clone(&self.session_manager);
            let dbus_conn = connection.clone();
            tasks.spawn(async move {
                Self::monitor_output_changes(
                    shared_wayland,
                    capture_backend,
                    session_manager,
                    dbus_conn,
                )
                .await;
            });
        }

        // A lost bus ends this service and lets main release capture resources.
        connection.closed().await;

        Ok(())
    }

    /// Monitor D-Bus client disconnects and clean up their sessions.
    async fn monitor_client_disconnects(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
        capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
        pipewire_manager: Arc<pipewire::PipeWireManager>,
        input_capture_tx: Option<mpsc::Sender<wayland::InputCaptureCommand>>,
    ) {
        use futures::StreamExt;

        let dbus_proxy = match zbus::fdo::DBusProxy::new(&connection).await {
            Ok(proxy) => proxy,
            Err(e) => {
                tracing::error!(
                    "Failed to create D-Bus proxy for disconnect monitoring: {}",
                    e
                );
                return;
            }
        };

        let mut name_owner_changed = match dbus_proxy.receive_name_owner_changed().await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::error!("Failed to subscribe to NameOwnerChanged: {}", e);
                return;
            }
        };

        tracing::info!("Client disconnect monitor started");

        while let Some(signal) = name_owner_changed.next().await {
            if let Ok(args) = signal.args() {
                // A client disconnected when new_owner is empty
                if args.new_owner.is_none() {
                    let disconnected_name = args.name.as_str();
                    tracing::debug!(
                        name = %disconnected_name,
                        "D-Bus client disconnected"
                    );

                    let mut manager = session_manager.lock().await;
                    let closed_sessions = manager.close_sender_sessions(disconnected_name);
                    drop(manager);

                    // Clean up resources for closed sessions
                    for session in &closed_sessions {
                        let session_id = session.id.to_string();

                        // Destroy input contexts
                        let mut input = input_backend.lock().await;
                        let _ = input.destroy_context(&session_id);
                        drop(input);

                        // Destroy capture streams
                        if !session.streams.is_empty() {
                            let stream_ids = session.stream_ids();
                            let mut capture = capture_backend.lock().await;
                            let _ = capture.destroy_capture_session(&stream_ids);
                            drop(capture);

                            // Destroy PipeWire streams
                            for node_id in stream_ids {
                                let _ = pipewire_manager.destroy_stream(node_id).await;
                            }
                        }

                        // Destroy any InputCapture barrier surfaces
                        if session.is_input_capture_session {
                            if let Some(tx) = &input_capture_tx {
                                let _ = tx.send(wayland::InputCaptureCommand::DestroySession {
                                    session_id: session_id.clone(),
                                });
                            }
                        }

                        // Release clipboard ownership and fail any pending transfers.
                        if session.clipboard_enabled {
                            if let Ok(iface) = connection
                                .object_server()
                                .interface::<_, dbus::ClipboardInterface>(PORTAL_PATH)
                                .await
                            {
                                iface.get().await.cleanup_session(&session_id).await;
                            }
                        }

                        // Remove the session's own D-Bus object. `Session.Close()`
                        // does this itself (`server.remove` in
                        // `SessionInterface::close`), but an ungraceful
                        // disconnect never calls `Close()`, so without this the
                        // object stays registered on the bus after the owning
                        // client, and its entry in `SessionManager`, are both
                        // already gone -- a stale object a second client could
                        // still address by path, even though every method on it
                        // would now fail its own session-manager lookup.
                        let _ = connection
                            .object_server()
                            .remove::<crate::dbus::SessionInterface, _>(&session.id)
                            .await;
                    }
                }
            }
        }
    }

    /// Bridge clipboard signals from Wayland to D-Bus.
    ///
    /// Receives `ClipboardSignal` messages from the Wayland event loop
    /// and emits `SelectionOwnerChanged` to all clipboard-enabled sessions
    /// and `SelectionTransfer` only to the session that owns the selection.
    async fn clipboard_signal_bridge(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        mut signal_rx: tokio::sync::mpsc::UnboundedReceiver<dbus::ClipboardSignal>,
        pending_transfers: Arc<std::sync::Mutex<HashMap<u32, dbus::PendingTransfer>>>,
        owner_session: Arc<std::sync::Mutex<Option<String>>>,
        clipboard_backend: Arc<Mutex<Box<dyn ClipboardBackend>>>,
    ) {
        use dbus::ClipboardSignal;
        use zbus::zvariant::{OwnedValue, Value};

        tracing::info!("Clipboard signal bridge started");

        while let Some(signal) = signal_rx.recv().await {
            match signal {
                ClipboardSignal::SelectionOwnerChanged { mime_types } => {
                    dbus::handle_external_selection_change(
                        &owner_session,
                        &pending_transfers,
                        Some(&clipboard_backend),
                    )
                    .await;

                    let manager = session_manager.lock().await;
                    let handles = manager.clipboard_session_handles();
                    drop(manager);

                    if handles.is_empty() {
                        continue;
                    }

                    let mut options: HashMap<String, OwnedValue> = HashMap::new();
                    let mime_array: Vec<Value<'_>> =
                        mime_types.iter().map(|s| Value::from(s.as_str())).collect();
                    if let Ok(val) = OwnedValue::try_from(Value::Array(mime_array.into())) {
                        options.insert("mime_types".to_string(), val);
                    }
                    options.insert("session_is_owner".to_string(), OwnedValue::from(false));

                    let iface_ref = connection
                        .object_server()
                        .interface::<_, dbus::ClipboardInterface>(PORTAL_PATH)
                        .await;
                    if let Ok(iface) = iface_ref {
                        let ctx = iface.signal_emitter();
                        for handle in &handles {
                            if let Err(e) = dbus::ClipboardInterface::emit_selection_owner_changed(
                                ctx,
                                handle.clone(),
                                options.clone(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    session = %handle,
                                    error = %e,
                                    "Failed to emit SelectionOwnerChanged signal"
                                );
                            }
                        }
                    }

                    tracing::debug!(
                        session_count = handles.len(),
                        mime_types = ?mime_types,
                        "Emitted SelectionOwnerChanged to clipboard sessions"
                    );
                }
                ClipboardSignal::SelectionTransfer { mime_type, serial } => {
                    Self::forward_selection_transfer(
                        &connection,
                        &session_manager,
                        &pending_transfers,
                        &owner_session,
                        &clipboard_backend,
                        mime_type,
                        serial,
                    )
                    .await;
                }
            }
        }

        tracing::warn!("Clipboard signal bridge stopped");
    }

    async fn forward_selection_transfer(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        pending_transfers: &Arc<std::sync::Mutex<HashMap<u32, dbus::PendingTransfer>>>,
        owner_session: &Arc<std::sync::Mutex<Option<String>>>,
        clipboard_backend: &Arc<Mutex<Box<dyn ClipboardBackend>>>,
        mime_type: String,
        serial: u32,
    ) {
        let owner =
            dbus::register_pending_transfer(owner_session, pending_transfers, serial, &mime_type);
        let Some(owner_path) = owner else {
            let mut backend = clipboard_backend.lock().await;
            let _ = backend.complete_transfer(serial, None);
            return;
        };

        let Ok(owner_handle) = zbus::zvariant::ObjectPath::try_from(owner_path.as_str()) else {
            dbus::cleanup_clipboard_session(
                &owner_path,
                owner_session,
                pending_transfers,
                Some(clipboard_backend),
            )
            .await;
            return;
        };

        let is_active = {
            let manager = session_manager.lock().await;
            manager
                .get_session(&owner_handle)
                .is_some_and(|s| s.clipboard_enabled && s.state != SessionState::Closed)
        };
        if !is_active {
            dbus::cleanup_clipboard_session(
                &owner_path,
                owner_session,
                pending_transfers,
                Some(clipboard_backend),
            )
            .await;
            return;
        }

        let iface_ref = connection
            .object_server()
            .interface::<_, dbus::ClipboardInterface>(PORTAL_PATH)
            .await;

        if let Ok(iface) = iface_ref {
            let ctx = iface.signal_emitter();
            if let Err(e) = dbus::ClipboardInterface::emit_selection_transfer(
                ctx,
                owner_handle.clone(),
                &mime_type,
                serial,
            )
            .await
            {
                tracing::warn!(
                    session = %owner_handle,
                    serial,
                    error = %e,
                    "Failed to emit SelectionTransfer signal"
                );
                let mut backend = clipboard_backend.lock().await;
                let _ = backend.complete_transfer(serial, None);
            }
        } else {
            let mut backend = clipboard_backend.lock().await;
            let _ = backend.complete_transfer(serial, None);
        }

        tracing::debug!(
            serial = serial,
            mime_type = %mime_type,
            session = %owner_handle,
            "Emitted SelectionTransfer to owning clipboard session"
        );
    }

    /// Monitor Wayland output changes and propagate to capture backends.
    ///
    /// Periodically checks the shared Wayland state for output changes,
    /// updates the capture backend's source list when outputs are added or
    /// removed, and emits `InputCapture.ZonesChanged` to every InputCapture
    /// session when the zone set changes.
    async fn monitor_output_changes(
        shared_wayland: Arc<std::sync::Mutex<wayland::SharedWaylandState>>,
        capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
        session_manager: Arc<Mutex<SessionManager>>,
        connection: zbus::Connection,
    ) {
        use std::time::Duration;
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        let mut last_sources = Vec::new();
        let changed = {
            let Ok(state) = shared_wayland.lock() else {
                return;
            };
            Arc::clone(&state.changed)
        };
        let mut last_zone_set: Option<u32> = None;

        loop {
            tokio::select! { _ = interval.tick() => {}, () = changed.notified() => {} }

            let (current_sources, current_zone_set, failed_nodes) = {
                let Ok(mut state) = shared_wayland.lock() else {
                    continue;
                };
                (
                    state.sources.clone(),
                    state.zone_set,
                    std::mem::take(&mut state.failed_nodes),
                )
            };

            if current_sources != last_sources {
                last_sources.clone_from(&current_sources);
                capture_backend.lock().await.update_sources(current_sources);
            }
            if !failed_nodes.is_empty() {
                session_manager
                    .lock()
                    .await
                    .stop_failed_capture_nodes(&failed_nodes);
            }

            if last_zone_set != Some(current_zone_set) {
                last_zone_set = Some(current_zone_set);

                let manager = session_manager.lock().await;
                let handles = manager.input_capture_session_handles();
                drop(manager);

                if !handles.is_empty() {
                    let iface_ref = connection
                        .object_server()
                        .interface::<_, dbus::InputCaptureInterface>(
                            "/org/freedesktop/portal/desktop",
                        )
                        .await;

                    if let Ok(iface) = iface_ref {
                        let ctx = iface.signal_emitter();
                        for handle in &handles {
                            if let Err(e) = dbus::emit_zones_changed(ctx, handle.clone()).await {
                                tracing::warn!(
                                    session = %handle,
                                    error = %e,
                                    "Failed to emit ZonesChanged signal"
                                );
                            }
                        }
                        tracing::debug!(
                            zone_set = current_zone_set,
                            session_count = handles.len(),
                            "Emitted ZonesChanged"
                        );
                    }
                }
            }
        }
    }

    /// Bridge InputCapture activation-lifecycle events from Wayland to D-Bus/EIS.
    ///
    /// Receives `InputCaptureActivationEvent` messages from the Wayland
    /// event loop (via barrier lock/unlock and relative-motion `Dispatch`
    /// handlers) and drives the corresponding `Activated`/`Deactivated`
    /// D-Bus signals plus EIS receiver-context delivery to the connected
    /// client, structured like [`Self::clipboard_signal_bridge`].
    async fn input_capture_activation_bridge(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
        mut activation_rx: tokio::sync::mpsc::UnboundedReceiver<
            wayland::InputCaptureActivationEvent,
        >,
    ) {
        tracing::info!("InputCapture activation bridge started");

        while let Some(event) = activation_rx.recv().await {
            Self::dispatch_input_capture_activation_event(
                &connection,
                &session_manager,
                &input_backend,
                event,
            )
            .await;
        }
    }

    /// Handle one activation-lifecycle event from the Wayland thread's
    /// barrier lock/relative-motion/text-input handling. Split out of
    /// [`Self::input_capture_activation_bridge`]'s loop so each stays under
    /// the line-count lint on its own.
    async fn dispatch_input_capture_activation_event(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        event: wayland::InputCaptureActivationEvent,
    ) {
        use wayland::InputCaptureActivationEvent;

        match event {
            InputCaptureActivationEvent::Activated {
                session_id,
                barrier_id,
                cursor_position,
            } => {
                Self::handle_input_capture_activated(
                    connection,
                    session_manager,
                    input_backend,
                    session_id,
                    barrier_id,
                    cursor_position,
                )
                .await;
            }
            InputCaptureActivationEvent::Motion {
                session_id,
                dx,
                dy,
                time_usec,
            } => {
                let mut backend = input_backend.lock().await;
                let result =
                    backend.forward_captured_pointer_motion(&session_id, dx, dy, time_usec);
                Self::log_forward_error(&session_id, "pointer motion", result);
            }
            InputCaptureActivationEvent::Key {
                session_id,
                keycode,
                pressed,
                time_usec,
            } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_key(&session_id, keycode, pressed, time_usec);
                Self::log_forward_error(&session_id, "key event", result);
            }
            InputCaptureActivationEvent::Modifiers {
                session_id,
                depressed,
                latched,
                locked,
                group,
            } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_modifiers(
                    &session_id,
                    depressed,
                    latched,
                    locked,
                    group,
                );
                Self::log_forward_error(&session_id, "modifiers", result);
            }
            InputCaptureActivationEvent::Deactivated {
                session_id,
                barrier_id,
                cursor_position,
            } => {
                Self::handle_input_capture_deactivated(
                    connection,
                    session_manager,
                    input_backend,
                    session_id,
                    barrier_id,
                    cursor_position,
                )
                .await;
            }
            InputCaptureActivationEvent::Text { session_id, text } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_text(&session_id, &text);
                Self::log_forward_error(&session_id, "composed text", result);
            }
        }
    }

    /// Log a warning if forwarding a captured InputCapture event failed.
    /// Shared by every simple forward-and-log arm in
    /// [`Self::dispatch_input_capture_activation_event`] to keep that
    /// function's line count down.
    fn log_forward_error(session_id: &str, what: &str, result: Result<()>) {
        if let Err(e) = result {
            tracing::warn!(
                session_id = %session_id,
                error = %e,
                what,
                "Failed to forward captured input event"
            );
        }
    }

    /// Handle an `Activated` event: begin the session's activation, tell
    /// the EIS backend to start emulating, and emit the D-Bus signal.
    ///
    /// A barrier firing on a session with no live EIS receiver (the app
    /// never called `ConnectToEIS`, or the backend can't do capture) is a
    /// soft failure -- rolls the activation back and never claims capture
    /// started.
    async fn handle_input_capture_activated(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        session_id: String,
        barrier_id: u32,
        cursor_position: Option<(f64, f64)>,
    ) {
        let Ok(handle) = zbus::zvariant::ObjectPath::try_from(session_id.as_str()) else {
            tracing::warn!(
                session_id = %session_id,
                "InputCapture activation for an invalid session handle"
            );
            return;
        };

        let mut manager = session_manager.lock().await;
        let Some(session) = manager.get_session_mut(&handle) else {
            drop(manager);
            tracing::warn!(
                session_id = %session_id,
                "InputCapture activation for an unknown session"
            );
            return;
        };
        let activation_id = session.begin_input_capture_activation();
        drop(manager);

        let mut backend = input_backend.lock().await;
        let start_result = backend.start_input_capture(&session_id);
        drop(backend);

        if let Err(e) = start_result {
            tracing::warn!(
                session_id = %session_id,
                barrier_id,
                error = %e,
                "Failed to start EIS input capture -- rolling back activation"
            );
            let mut manager = session_manager.lock().await;
            if let Some(session) = manager.get_session_mut(&handle) {
                let _ = session.end_input_capture_activation();
            }
            return;
        }

        let iface_ref = connection
            .object_server()
            .interface::<_, dbus::InputCaptureInterface>("/org/freedesktop/portal/desktop")
            .await;
        if let Ok(iface) = iface_ref {
            let ctx = iface.signal_emitter();
            if let Err(e) = dbus::InputCaptureInterface::emit_activated(
                ctx,
                handle,
                dbus::activated_options(activation_id, barrier_id, cursor_position),
            )
            .await
            {
                tracing::warn!(session_id = %session_id, error = %e, "Failed to emit Activated signal");
            }
        }
        tracing::info!(
            session_id = %session_id,
            barrier_id,
            activation_id,
            "InputCapture activated"
        );
    }

    /// Handle a `Deactivated` event: end the session's activation (if one
    /// is still open -- `None` means `Disable()`/`Release()` already ended
    /// it synchronously, so this skips emitting a duplicate signal), tell
    /// the EIS backend to stop emulating, and emit the D-Bus signal.
    async fn handle_input_capture_deactivated(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        session_id: String,
        barrier_id: u32,
        cursor_position: Option<(f64, f64)>,
    ) {
        let Ok(handle) = zbus::zvariant::ObjectPath::try_from(session_id.as_str()) else {
            tracing::warn!(
                session_id = %session_id,
                "InputCapture deactivation for an invalid session handle"
            );
            return;
        };

        let mut manager = session_manager.lock().await;
        let Some(session) = manager.get_session_mut(&handle) else {
            drop(manager);
            return;
        };
        let activation_id = session.end_input_capture_activation();
        drop(manager);

        let Some(activation_id) = activation_id else {
            return;
        };

        let mut backend = input_backend.lock().await;
        if let Err(e) = backend.stop_input_capture(&session_id) {
            tracing::warn!(session_id = %session_id, error = %e, "Failed to stop EIS input capture");
        }
        drop(backend);

        let iface_ref = connection
            .object_server()
            .interface::<_, dbus::InputCaptureInterface>("/org/freedesktop/portal/desktop")
            .await;
        if let Ok(iface) = iface_ref {
            let ctx = iface.signal_emitter();
            if let Err(e) = dbus::InputCaptureInterface::emit_deactivated(
                ctx,
                handle,
                dbus::deactivated_options(activation_id, cursor_position),
            )
            .await
            {
                tracing::warn!(session_id = %session_id, error = %e, "Failed to emit Deactivated signal");
            }
        }
        tracing::info!(
            session_id = %session_id,
            barrier_id,
            activation_id,
            "InputCapture deactivated"
        );
    }

    /// Watch the configuration layers and active theme CSS without polling.
    ///
    /// Each relevant event re-arms the watch set before refreshing, so a theme
    /// switch or a newly created directory is followed without losing writes.
    async fn monitor_settings_changes(connection: zbus::Connection) {
        let mut dirty = false;
        loop {
            let watcher = match settings_watch::SettingsWatcher::arm() {
                Ok(watcher) => watcher,
                Err(error) => {
                    tracing::warn!(%error, "appearance watcher unavailable");
                    return;
                }
            };
            if dirty && !Self::publish_settings_changes(&connection).await {
                return;
            }
            if !watcher.changed().await {
                return;
            }
            dirty = true;
        }
    }

    /// Refresh cached appearance and emit `SettingChanged`; false once the
    /// Settings interface is gone.
    async fn publish_settings_changes(connection: &zbus::Connection) -> bool {
        let Ok(iface) = connection
            .object_server()
            .interface::<_, dbus::SettingsInterface>("/org/freedesktop/portal/desktop")
            .await
        else {
            return false;
        };
        let changes = iface.get_mut().await.refresh_from_env();
        for (namespace, key, value) in changes {
            if let Err(error) = dbus::SettingsInterface::setting_changed(
                iface.signal_emitter(),
                &namespace,
                &key,
                value,
            )
            .await
            {
                tracing::warn!(%error, "could not emit appearance update");
            }
        }
        true
    }

    /// Periodically clean up stale sessions.
    async fn periodic_session_cleanup(session_manager: Arc<Mutex<SessionManager>>) {
        use std::time::Duration;
        let mut interval = tokio::time::interval(Duration::from_secs(60));

        loop {
            interval.tick().await;

            let mut manager = session_manager.lock().await;
            let stale = manager.cleanup_stale_sessions(Duration::from_secs(300));
            drop(manager);

            if !stale.is_empty() {
                tracing::info!(count = stale.len(), "Cleaned up stale sessions");
            }
        }
    }

    async fn monitor_global_shortcut_activations(connection: zbus::Connection) {
        use knave_desktop_api::{DesktopEvent, DesktopSubscription};
        use std::time::Duration;

        let mut delay = Duration::from_secs(1);
        loop {
            let attempt = tokio::task::spawn_blocking(|| {
                let subscription = DesktopSubscription::connect()?;
                let cancel = subscription.cancel_handle()?;
                Ok::<_, knave_desktop_api::ClientError>((subscription, cancel))
            });
            tokio::select! {
                () = connection.closed() => return,
                result = attempt => if let Ok(Ok((mut subscription, cancel))) = result {
                    let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
                    let reader = tokio::task::spawn_blocking(move || {
                        while let Ok(event) = subscription.next_event() {
                            if sender.blocking_send(event).is_err() { break; }
                        }
                    });
                    loop {
                        let event = tokio::select! {
                            () = connection.closed() => break,
                            event = receiver.recv() => event,
                        };
                        let Some(event) = event else { break };
                        delay = Duration::from_secs(1);
                        let result = match event {
                            DesktopEvent::GlobalShortcutActivated { session_handle, shortcut_id, .. } =>
                                GlobalShortcutsInterface::emit_activated(&connection, &session_handle, &shortcut_id).await,
                            DesktopEvent::GlobalShortcutDeactivated { session_handle, shortcut_id, .. } =>
                                GlobalShortcutsInterface::emit_deactivated(&connection, &session_handle, &shortcut_id).await,
                            _ => continue,
                        };
                        if let Err(error) = result {
                            tracing::debug!(%error, "could not emit global shortcut state");
                        }
                    }
                    drop(receiver);
                    let _ = cancel.cancel();
                    let _ = reader.await;
                },
            }
            tokio::select! {
                () = connection.closed() => return,
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(15));
        }
    }
}

const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// D-Bus interfaces that remain available between capture connections.
pub struct PortalService {
    connection: zbus::Connection,
    shortcuts: GlobalShortcutsInterface,
    background: tokio::task::JoinHandle<()>,
    events: tokio::task::JoinHandle<()>,
    disconnects: tokio::task::JoinHandle<()>,
    settings: tokio::task::JoinHandle<()>,
}

impl PortalService {
    /// Export the desktop services before probing Wayland or PipeWire.
    pub async fn start() -> anyhow::Result<Self> {
        env::warn_on_legacy_settings();
        let background = dbus::BackgroundInterface::new();
        let shortcuts = GlobalShortcutsInterface::new();
        let connection = zbus::connection::Builder::session()?
            .name("org.freedesktop.impl.portal.desktop.knave")?
            .serve_at(PORTAL_PATH, dbus::SettingsInterface::new())?
            .serve_at(PORTAL_PATH, dbus::EmailInterface)?
            .serve_at(PORTAL_PATH, background.clone())?
            .serve_at(PORTAL_PATH, shortcuts.clone())?
            .build()
            .await?;
        let bus = connection.clone();
        let background = tokio::spawn(async move { background.monitor(bus).await });
        let events = tokio::spawn(PortalBackend::monitor_global_shortcut_activations(
            connection.clone(),
        ));
        let disconnects = tokio::spawn(shortcuts.clone().monitor_disconnects(connection.clone()));
        let settings = tokio::spawn(PortalBackend::monitor_settings_changes(connection.clone()));
        Ok(Self {
            connection,
            shortcuts,
            background,
            events,
            disconnects,
            settings,
        })
    }

    /// Shared bus for the current service owner.
    pub fn connection(&self) -> &zbus::Connection {
        &self.connection
    }

    /// Retire the previous capture generation before attaching new providers.
    pub async fn detach(&self, backend: &PortalBackend) {
        let server = self.connection.object_server();
        let _ = server
            .remove::<dbus::InputCaptureInterface, _>(PORTAL_PATH)
            .await;
        let _ = server
            .remove::<dbus::ClipboardInterface, _>(PORTAL_PATH)
            .await;
        let _ = server
            .remove::<dbus::RemoteDesktopInterface, _>(PORTAL_PATH)
            .await;
        let _ = server
            .remove::<dbus::ScreenshotInterface, _>(PORTAL_PATH)
            .await;
        let _ = server
            .remove::<dbus::ScreenCastInterface, _>(PORTAL_PATH)
            .await;
        let mut manager = backend.session_manager.lock().await;
        let handles: Vec<_> = manager.sessions().map(|s| s.id.clone()).collect();
        for handle in &handles {
            manager.close_session(handle);
        }
        drop(manager);
        for handle in handles {
            let _ = self
                .connection
                .emit_signal(
                    None::<&str>,
                    &handle,
                    "org.freedesktop.impl.portal.Session",
                    "Closed",
                    &(),
                )
                .await;
            let _ = server.remove::<dbus::SessionInterface, _>(&handle).await;
        }
    }

    /// Release registrations and interrupt idle desktop readers.
    pub async fn shutdown(mut self) {
        self.disconnects.abort();
        let _ = (&mut self.disconnects).await;
        self.shortcuts.clear().await;
        self.settings.abort();
        let _ = self.connection.close().await;
        let _ = tokio::join!(self.background, self.events, self.settings);
    }
}

/// Serve appearance independently of capture, input and PipeWire availability.
pub async fn run_settings_service() -> anyhow::Result<()> {
    env::warn_on_legacy_settings();
    let connection = zbus::connection::Builder::session()?
        .name("org.freedesktop.impl.portal.desktop.knave")?
        .serve_at(
            "/org/freedesktop/portal/desktop",
            dbus::SettingsInterface::new(),
        )?
        .build()
        .await?;
    tokio::select! {
        () = PortalBackend::monitor_settings_changes(connection.clone()) => {},
        () = connection.closed() => {},
        _ = tokio::signal::ctrl_c() => {},
        () = async {
            if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                signal.recv().await;
            } else { std::future::pending::<()>().await; }
        } => {},
    }
    Ok(())
}
